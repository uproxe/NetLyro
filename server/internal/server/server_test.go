package server

import (
	"bytes"
	"crypto/ed25519"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha1"
	"crypto/tls"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	stdlog "log"
	"log/slog"
	"net"
	"net/http"
	"net/http/cookiejar"
	"net/http/httptest"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// ---------- вспомогательное ----------

type syncBuf struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuf) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuf) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

type env struct {
	t   testing.TB
	s   *Server
	ts  *httptest.Server
	log *syncBuf
	// httpLog — журнал самого net/http: туда попадает «http: panic serving …», если обработчик упал
	// (net/http перехватывает панику, и без этого журнала её не было бы видно).
	httpLog *syncBuf
}

func newEnv(t testing.TB, regMode string) *env {
	t.Helper()
	dir := t.TempDir()
	cfg := DefaultConfig(dir)
	cfg.PublicHost = "127.0.0.1"
	cfg.TURN.Secret = "test-turn-secret-0123456789"
	cfg.WSPingSeconds = 30
	if err := cfg.Save(); err != nil {
		t.Fatal(err)
	}
	logs := &syncBuf{}
	s, err := New(cfg, slog.New(slog.NewTextHandler(logs, &slog.HandlerOptions{Level: slog.LevelDebug})))
	if err != nil {
		t.Fatal(err)
	}
	// в тестах много регистраций с одного адреса — общие пределы снимаем (кроме отдельно проверяемых)
	s.limRegister = NewLimiter(10000, time.Second, 10000)
	s.limAuth = NewLimiter(10000, time.Second, 10000)
	s.limAPI = NewLimiter(10000, time.Second, 10000)
	if err := s.store.SetSetting(SetRegMode, regMode); err != nil {
		t.Fatal(err)
	}
	httpLog := &syncBuf{}
	ts := httptest.NewUnstartedServer(s.Handler())
	ts.Config.ErrorLog = stdlog.New(httpLog, "", 0)
	ts.StartTLS()
	t.Cleanup(func() {
		s.hub.closeAll()
		ts.Close()
		s.Close()
		if strings.Contains(httpLog.String(), "panic") {
			t.Errorf("паника в обработчике: %s", httpLog.String())
		}
	})
	return &env{t: t, s: s, ts: ts, log: logs, httpLog: httpLog}
}

func (e *env) post(path string, body any) (int, map[string]any) {
	e.t.Helper()
	b, _ := json.Marshal(body)
	resp, err := e.ts.Client().Post(e.ts.URL+path, "application/json", bytes.NewReader(b))
	if err != nil {
		e.t.Fatal(err)
	}
	defer resp.Body.Close()
	var m map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&m)
	return resp.StatusCode, m
}

type tDev struct {
	id, curve, ed, token string
	priv                 ed25519.PrivateKey
}

func newDev() *tDev {
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	c := make([]byte, 32)
	_, _ = rand.Read(c)
	return &tDev{id: RandomID(16), curve: base64.StdEncoding.EncodeToString(c), ed: base64.StdEncoding.EncodeToString(pub), priv: priv}
}

func (d *tDev) in(name string) DeviceIn {
	return DeviceIn{ID: d.id, Name: name, Platform: "linux", Curve: d.curve, Ed: d.ed}
}

type tUser struct {
	login, pass, pid string
	acct             ed25519.PrivateKey
	acctPub          string
	devs             []*tDev
	ver              int64
}

func newUser(login string) *tUser {
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	return &tUser{login: login, pass: "пароль-" + login + "-123", acct: priv, acctPub: base64.StdEncoding.EncodeToString(pub)}
}

// list подписывает список устройств ключом аккаунта.
func (u *tUser) list(ver int64, devs ...*tDev) (string, string) {
	dl := DeviceList{V: 1, User: u.login, Version: ver}
	for _, d := range devs {
		dl.Devices = append(dl.Devices, ListedDevice{ID: d.id, Curve: d.curve, Ed: d.ed})
	}
	raw, _ := json.Marshal(dl)
	return base64.StdEncoding.EncodeToString(raw), base64.StdEncoding.EncodeToString(ed25519.Sign(u.acct, raw))
}

func (e *env) register(u *tUser, invite string) (int, map[string]any) {
	d := newDev()
	l, sig := u.list(1, d)
	st, m := e.post("/api/v1/register", map[string]any{"login": u.login, "password": u.pass, "invite": invite,
		"account_key": u.acctPub, "device": d.in("ноутбук"), "list": l, "sig": sig})
	if st == 200 {
		d.token = m["token"].(string)
		u.devs, u.ver = []*tDev{d}, 1
		u.pid = m["user"].(map[string]any)["id"].(string)
	}
	return st, m
}

func (e *env) mustRegister(u *tUser) {
	e.t.Helper()
	if st, m := e.register(u, ""); st != 200 {
		e.t.Fatalf("регистрация %s: %d %v", u.login, st, m)
	}
}

type tWS struct {
	t    testing.TB
	c    *websocket.Conn
	msgs chan map[string]any
	n    atomic.Int64
}

func (e *env) dial(header http.Header) (*tWS, *http.Response, error) {
	d := websocket.Dialer{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}, HandshakeTimeout: 5 * time.Second}
	c, resp, err := d.Dial("wss://"+strings.TrimPrefix(e.ts.URL, "https://")+"/api/v1/ws", header)
	if err != nil {
		return nil, resp, err
	}
	w := &tWS{t: e.t, c: c, msgs: make(chan map[string]any, 256)}
	go func() {
		defer close(w.msgs)
		for {
			_, data, err := c.ReadMessage()
			if err != nil {
				return
			}
			var m map[string]any
			if json.Unmarshal(data, &m) == nil {
				w.msgs <- m
			}
		}
	}()
	e.t.Cleanup(func() { c.Close() })
	return w, resp, nil
}

func (e *env) connect(d *tDev) *tWS {
	e.t.Helper()
	w, _, err := e.dial(nil)
	if err != nil {
		e.t.Fatal(err)
	}
	if r := w.req(map[string]any{"t": "auth", "token": d.token, "proto": 1}); r["t"] != "ok" {
		e.t.Fatalf("вход по токену: %v", r)
	}
	return w
}

func (w *tWS) send(m map[string]any) {
	b, _ := json.Marshal(m)
	if err := w.c.WriteMessage(websocket.TextMessage, b); err != nil {
		w.t.Fatal(err)
	}
}

// waitFor ждёт сообщение, подходящее под условие (остальные пропускает).
func (w *tWS) waitFor(desc string, ok func(map[string]any) bool) map[string]any {
	w.t.Helper()
	timeout := time.After(5 * time.Second)
	for {
		select {
		case m, open := <-w.msgs:
			if !open {
				w.t.Fatalf("соединение закрыто, ждали %s", desc)
			}
			if ok(m) {
				return m
			}
		case <-timeout:
			w.t.Fatalf("не дождались %s", desc)
		}
	}
}

func (w *tWS) wait(typ string) map[string]any {
	w.t.Helper()
	return w.waitFor(typ, func(m map[string]any) bool { return m["t"] == typ })
}

// req отправляет запрос и ждёт ответ ok/err с тем же id.
func (w *tWS) req(m map[string]any) map[string]any {
	w.t.Helper()
	id := w.n.Add(1)
	m["id"] = id
	w.send(m)
	return w.waitFor(fmt.Sprintf("ответ на %v", m["t"]), func(r map[string]any) bool {
		v, ok := r["id"].(float64)
		return ok && int64(v) == id && (r["t"] == "ok" || r["t"] == "err")
	})
}

// closed ждёт закрытия соединения.
func (w *tWS) closed() {
	w.t.Helper()
	timeout := time.After(5 * time.Second)
	for {
		select {
		case _, open := <-w.msgs:
			if !open {
				return
			}
		case <-timeout:
			w.t.Fatal("соединение не закрылось")
		}
	}
}

func (e *env) login(u *tUser, d *tDev, ts int64) (int, map[string]any) {
	sig := base64.StdEncoding.EncodeToString(ed25519.Sign(d.priv, LoginMessage(u.login, d.id, ts)))
	return e.post("/api/v1/login", map[string]any{"login": u.login, "password": u.pass, "device_id": d.id, "ts": ts, "sig": sig})
}

// linkDevice добавляет пользователю новое устройство через доверенное (w — соединение доверенного устройства).
func (e *env) linkDevice(u *tUser, w *tWS) *tDev {
	e.t.Helper()
	d := newDev()
	st, m := e.post("/api/v1/link/start", map[string]any{"login": u.login, "password": u.pass, "device": d.in("телефон")})
	if st != 200 {
		e.t.Fatalf("link/start: %d %v", st, m)
	}
	linkID, secret := m["link_id"].(string), m["secret"].(string)
	req := w.wait("link.request")
	if req["link_id"] != linkID {
		e.t.Fatalf("не тот запрос: %v", req)
	}
	nw, _, err := e.dial(nil)
	if err != nil {
		e.t.Fatal(err)
	}
	if r := nw.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": secret}); r["t"] != "ok" {
		e.t.Fatalf("link.auth: %v", r)
	}
	// обмен сообщениями сопряжения через сервер
	if r := nw.req(map[string]any{"t": "link.relay", "data": "aGVsbG8"}); r["t"] != "ok" {
		e.t.Fatalf("relay от нового: %v", r)
	}
	if got := w.wait("link.relay"); got["data"] != "aGVsbG8" {
		e.t.Fatalf("relay: %v", got)
	}
	if r := w.req(map[string]any{"t": "link.relay", "link_id": linkID, "data": "b2s"}); r["t"] != "ok" {
		e.t.Fatalf("relay от доверенного: %v", r)
	}
	if got := nw.wait("link.relay"); got["data"] != "b2s" {
		e.t.Fatalf("relay: %v", got)
	}
	devs := append(append([]*tDev{}, u.devs...), d)
	l, sig := u.list(u.ver+1, devs...)
	if r := w.req(map[string]any{"t": "link.approve", "link_id": linkID, "list": l, "sig": sig}); r["t"] != "ok" {
		e.t.Fatalf("approve: %v", r)
	}
	ap := nw.wait("link.approved")
	d.token = ap["token"].(string)
	u.devs, u.ver = devs, u.ver+1
	return d
}

// ---------- регистрация и приглашения ----------

func TestInfo(t *testing.T) {
	e := newEnv(t, RegOpen)
	resp, err := e.ts.Client().Get(e.ts.URL + "/api/v1/info")
	if err != nil {
		t.Fatal(err)
	}
	var m map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&m)
	resp.Body.Close()
	if m["registration"] != "open" || m["proto"].(float64) != ProtoVersion {
		t.Fatalf("info: %v", m)
	}
}

func TestRegisterOpen(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("alice")
	e.mustRegister(u)
	if len(u.pid) != 8 {
		t.Fatalf("публичный идентификатор: %q", u.pid)
	}
	w := e.connect(u.devs[0])
	if r := w.req(map[string]any{"t": "ping"}); r["t"] != "ok" {
		t.Fatal(r)
	}
	// тот же логин ещё раз
	if st, m := e.register(newUser("alice"), ""); st != 409 || m["error"] != "login_taken" {
		t.Fatalf("повторный логин: %d %v", st, m)
	}
	// неверный логин и короткий пароль
	if st, _ := e.register(newUser("1bad"), ""); st != 400 {
		t.Fatalf("логин с цифры: %d", st)
	}
	bad := newUser("bob")
	bad.pass = "123"
	if st, _ := e.register(bad, ""); st != 400 {
		t.Fatalf("короткий пароль: %d", st)
	}
}

func TestRegisterBadList(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("carol")
	d := newDev()
	other := newUser("mallory")
	l, sig := other.list(1, d) // подпись чужим ключом
	st, m := e.post("/api/v1/register", map[string]any{"login": u.login, "password": u.pass, "account_key": u.acctPub,
		"device": d.in("пк"), "list": l, "sig": sig})
	if st != 400 {
		t.Fatalf("чужая подпись списка принята: %d %v", st, m)
	}
	// «нулевой» ключ Curve25519
	d.curve = base64.StdEncoding.EncodeToString(make([]byte, 32))
	l, sig = u.list(1, d)
	st, _ = e.post("/api/v1/register", map[string]any{"login": u.login, "password": u.pass, "account_key": u.acctPub,
		"device": d.in("пк"), "list": l, "sig": sig})
	if st != 400 {
		t.Fatalf("нулевой ключ Curve25519 принят: %d", st)
	}
}

func TestRegisterInvite(t *testing.T) {
	e := newEnv(t, RegInvite)
	if st, m := e.register(newUser("dave"), ""); st != 403 || m["error"] != "invite_required" {
		t.Fatalf("без приглашения: %d %v", st, m)
	}
	link, err := e.s.CreateInvite(time.Hour, "тест")
	if err != nil {
		t.Fatal(err)
	}
	u, _ := url.Parse(link)
	token := u.Query().Get("t")
	if u.Scheme != "netlyro" || token == "" || u.Query().Get("s") == "" {
		t.Fatalf("ссылка: %s", link)
	}
	if _, m := e.post("/api/v1/invite/check", map[string]any{"token": token}); m["valid"] != true {
		t.Fatalf("проверка приглашения: %v", m)
	}
	if st, m := e.register(newUser("dave"), token); st != 200 {
		t.Fatalf("по приглашению: %d %v", st, m)
	}
	// повторное использование
	if st, m := e.register(newUser("erin"), token); st != 403 || m["error"] != "invite_invalid" {
		t.Fatalf("повторное приглашение: %d %v", st, m)
	}
	if _, m := e.post("/api/v1/invite/check", map[string]any{"token": token}); m["valid"] != false {
		t.Fatalf("использованное приглашение всё ещё действительно: %v", m)
	}
	// отозванное
	link2, _ := e.s.CreateInvite(time.Hour, "")
	u2, _ := url.Parse(link2)
	invs, _ := e.s.store.ListInvites()
	for _, inv := range invs {
		if inv.UsedAt == 0 {
			if err := e.s.store.RevokeInvite(inv.ID); err != nil {
				t.Fatal(err)
			}
		}
	}
	if st, _ := e.register(newUser("frank"), u2.Query().Get("t")); st != 403 {
		t.Fatalf("отозванное приглашение: %d", st)
	}
	// истёкшее
	tok, th := NewToken()
	_ = e.s.store.CreateInvite(th, time.Now().Add(-time.Minute), "")
	if st, _ := e.register(newUser("grace"), tok); st != 403 {
		t.Fatalf("истёкшее приглашение: %d", st)
	}
	// неизвестное
	if st, _ := e.register(newUser("heidi"), "нет-такого"); st != 403 {
		t.Fatalf("неизвестное приглашение: %d", st)
	}
}

// Одна ссылка, два одновременных запроса — успешен ровно один.
func TestInviteRace(t *testing.T) {
	e := newEnv(t, RegInvite)
	link, _ := e.s.CreateInvite(time.Hour, "")
	u, _ := url.Parse(link)
	token := u.Query().Get("t")
	var ok atomic.Int32
	var wg sync.WaitGroup
	for i := 0; i < 5; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			if st, _ := e.register(newUser(fmt.Sprintf("racer%d", i)), token); st == 200 {
				ok.Add(1)
			}
		}(i)
	}
	wg.Wait()
	if ok.Load() != 1 {
		t.Fatalf("по одной ссылке создано аккаунтов: %d", ok.Load())
	}
}

func TestUserLimit(t *testing.T) {
	e := newEnv(t, RegOpen)
	_ = e.s.store.SetSetting(SetMaxUsers, "2")
	e.mustRegister(newUser("user1"))
	e.mustRegister(newUser("user2"))
	if st, m := e.register(newUser("user3"), ""); st != 403 || m["error"] != ErrCodeLimit {
		t.Fatalf("сверх предела: %d %v", st, m)
	}
}

func TestRegisterRateLimit(t *testing.T) {
	e := newEnv(t, RegOpen)
	e.s.limRegister = NewLimiter(10, time.Hour, 3)
	got429 := false
	for i := 0; i < 5; i++ {
		if st, _ := e.register(newUser(fmt.Sprintf("spam%d", i)), ""); st == 429 {
			got429 = true
		}
	}
	if !got429 {
		t.Fatal("частые регистрации с одного адреса не ограничены")
	}
}

// ---------- вход ----------

func TestLoginWrongPasswordAndLockout(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("ivan")
	e.mustRegister(u)
	good := u.pass
	u.pass = "неверный-пароль"
	for i := 0; i < 5; i++ {
		if st, m := e.login(u, u.devs[0], time.Now().Unix()); st != 401 || m["error"] != "bad_credentials" {
			t.Fatalf("неверный пароль: %d %v", st, m)
		}
	}
	u.pass = good
	if st, _ := e.login(u, u.devs[0], time.Now().Unix()); st != 429 {
		t.Fatalf("после 5 неудач вход не заблокирован: %d", st)
	}
	// несуществующий логин отвечает так же, как неверный пароль
	nobody := newUser("nobody")
	if st, m := e.login(nobody, newDev(), time.Now().Unix()); st != 401 || m["error"] != "bad_credentials" {
		t.Fatalf("несуществующий логин: %d %v", st, m)
	}
}

func TestLoginDeviceSignature(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("judy")
	e.mustRegister(u)
	d := u.devs[0]
	now := time.Now().Unix()
	st, m := e.login(u, d, now)
	if st != 200 || m["token"] == "" {
		t.Fatalf("вход: %d %v", st, m)
	}
	// повтор того же запроса
	sig := base64.StdEncoding.EncodeToString(ed25519.Sign(d.priv, LoginMessage(u.login, d.id, now)))
	st, m = e.post("/api/v1/login", map[string]any{"login": u.login, "password": u.pass, "device_id": d.id, "ts": now, "sig": sig})
	if st != 403 || m["error"] != "replay" {
		t.Fatalf("повтор входа: %d %v", st, m)
	}
	// чужая подпись
	other := newDev()
	sig = base64.StdEncoding.EncodeToString(ed25519.Sign(other.priv, LoginMessage(u.login, d.id, now+1)))
	st, m = e.post("/api/v1/login", map[string]any{"login": u.login, "password": u.pass, "device_id": d.id, "ts": now + 1, "sig": sig})
	if st != 403 || m["error"] != "bad_signature" {
		t.Fatalf("чужая подпись: %d %v", st, m)
	}
	// неизвестное устройство
	if st, m := e.login(u, newDev(), now+2); st != 403 || m["error"] != "unknown_device" {
		t.Fatalf("неизвестное устройство: %d %v", st, m)
	}
	// старое время
	if st, m := e.login(u, d, now-3600); st != 400 || m["error"] != "clock" {
		t.Fatalf("старая метка времени: %d %v", st, m)
	}
}

// ---------- WebSocket: статус, сигнализация, ключи ----------

func TestWSRequiresAuth(t *testing.T) {
	e := newEnv(t, RegOpen)
	w, _, err := e.dial(nil)
	if err != nil {
		t.Fatal(err)
	}
	if r := w.req(map[string]any{"t": "auth", "token": "неверный"}); r["code"] != ErrCodeUnauthorized {
		t.Fatalf("неверный токен: %v", r)
	}
	w.closed()
	// чужой Origin (браузер на другом сайте)
	if _, resp, err := e.dial(http.Header{"Origin": {"https://evil.example"}}); err == nil || resp == nil || resp.StatusCode != 403 {
		t.Fatalf("чужой Origin не отклонён: %v", err)
	}
}

func TestPresenceAndSignal(t *testing.T) {
	e := newEnv(t, RegOpen)
	a, b := newUser("anna"), newUser("boris")
	e.mustRegister(a)
	e.mustRegister(b)
	wb := e.connect(b.devs[0])
	r := wb.req(map[string]any{"t": "presence.sub", "users": []string{FormatPublicID(a.pid)}})
	if r["t"] != "ok" {
		t.Fatal(r)
	}
	if on := r["online"].(map[string]any)[a.pid].([]any); len(on) != 0 {
		t.Fatalf("anna ещё не в сети: %v", on)
	}
	wa := e.connect(a.devs[0])
	p := wb.waitFor("anna в сети", func(m map[string]any) bool { return m["t"] == "presence" && m["user"] == a.pid })
	if devs := p["devices"].([]any); len(devs) != 1 || devs[0] != a.devs[0].id {
		t.Fatalf("presence: %v", p)
	}
	// поиск пользователя: ключ аккаунта и подписанный список
	info := wa.req(map[string]any{"t": "user.get", "login": "BORIS"})
	ui := info["user"].(map[string]any)
	if ui["account_key"] != b.acctPub || ui["list"] == nil || ui["id"] != b.pid {
		t.Fatalf("user.get: %v", info)
	}
	// сигнализация конкретному устройству
	if r := wa.req(map[string]any{"t": "signal", "to": b.devs[0].id, "data": "c2RwLW9mZmVy"}); r["t"] != "ok" {
		t.Fatal(r)
	}
	sig := wb.wait("signal")
	if sig["from"] != a.pid || sig["from_device"] != a.devs[0].id || sig["data"] != "c2RwLW9mZmVy" {
		t.Fatalf("signal: %v", sig)
	}
	// устройство не в сети — сервер не хранит, а отвечает «не в сети»
	if r := wa.req(map[string]any{"t": "signal", "to": "нет-такого-устройства", "data": "eA"}); r["code"] != ErrCodeOffline {
		t.Fatalf("сигнал офлайн-устройству: %v", r)
	}
	// слишком большой пакет
	big := strings.Repeat("A", maxSignalData+1)
	if r := wa.req(map[string]any{"t": "signal", "to": b.devs[0].id, "data": big}); r["code"] != ErrCodeBadRequest {
		t.Fatalf("большой пакет: %v", r)
	}
	// anna уходит
	wa.c.Close()
	wb.waitFor("anna не в сети", func(m map[string]any) bool {
		return m["t"] == "presence" && m["user"] == a.pid && len(m["devices"].([]any)) == 0
	})
	// TURN
	tc := wb.req(map[string]any{"t": "turn.creds"})
	servers := tc["ice_servers"].([]any)
	turnSrv := servers[1].(map[string]any)
	user, pass := turnSrv["username"].(string), turnSrv["credential"].(string)
	mac := hmac.New(sha1.New, []byte("test-turn-secret-0123456789"))
	mac.Write([]byte(user))
	if base64.StdEncoding.EncodeToString(mac.Sum(nil)) != pass || !strings.Contains(user, ":") {
		t.Fatalf("учётные данные TURN: %v", tc)
	}
}

func TestKeys(t *testing.T) {
	e := newEnv(t, RegOpen)
	a, b := newUser("kate"), newUser("leo")
	e.mustRegister(a)
	e.mustRegister(b)
	wa := e.connect(a.devs[0])
	var otks []map[string]any
	for i := 0; i < 3; i++ {
		otks = append(otks, map[string]any{"id": fmt.Sprintf("k%d", i), "key": newDev().curve})
	}
	r := wa.req(map[string]any{"t": "keys.upload", "otks": otks, "fallback": map[string]any{"id": "fb", "key": newDev().curve}})
	if r["t"] != "ok" || r["count"].(float64) != 3 {
		t.Fatalf("загрузка ключей: %v", r)
	}
	bad := wa.req(map[string]any{"t": "keys.upload", "otks": []map[string]any{{"id": "z", "key": base64.StdEncoding.EncodeToString(make([]byte, 32))}}})
	if bad["code"] != ErrCodeBadRequest {
		t.Fatalf("нулевой одноразовый ключ принят: %v", bad)
	}
	wb := e.connect(b.devs[0])
	seen := map[string]bool{}
	for i := 0; i < 4; i++ {
		r := wb.req(map[string]any{"t": "keys.claim", "devices": []string{a.devs[0].id}})
		k := r["keys"].(map[string]any)[a.devs[0].id].(map[string]any)
		id := k["id"].(string)
		if i < 3 {
			if seen[id] || k["fallback"] == true {
				t.Fatalf("одноразовый ключ выдан дважды или раньше времени резервный: %v", k)
			}
			seen[id] = true
		} else if id != "fb" || k["fallback"] != true {
			t.Fatalf("после одноразовых должен идти резервный: %v", k)
		}
	}
}

// ---------- устройства ----------

func TestDeviceLinkFlow(t *testing.T) {
	e := newEnv(t, RegOpen)
	u, watcher := newUser("mike"), newUser("nina")
	e.mustRegister(u)
	e.mustRegister(watcher)
	ww := e.connect(watcher.devs[0])
	ww.req(map[string]any{"t": "presence.sub", "users": []string{u.pid}})
	w1 := e.connect(u.devs[0])
	d2 := e.linkDevice(u, w1)
	ww.waitFor("devices.changed", func(m map[string]any) bool { return m["t"] == "devices.changed" && m["user"] == u.pid })
	w2 := e.connect(d2)
	list := w2.req(map[string]any{"t": "devices.list"})
	if n := len(list["devices"].([]any)); n != 2 {
		t.Fatalf("устройств после добавления: %d", n)
	}
	// новое устройство может входить по паролю и подписи
	if st, m := e.login(u, d2, time.Now().Unix()); st != 200 {
		t.Fatalf("вход нового устройства: %d %v", st, m)
	}
}

// Новое устройство на время сопряжения отключается (приложение свернули, пропала сеть): запрос не
// отменяется, сообщения доверенного устройства и одобрение приходят, когда оно подключится снова;
// доверенное устройство после переподключения получает пропущенное по link.sync.
func TestDeviceLinkReconnect(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("vera")
	e.mustRegister(u)
	w := e.connect(u.devs[0])
	d := newDev()
	_, m := e.post("/api/v1/link/start", map[string]any{"login": u.login, "password": u.pass, "device": d.in("телефон")})
	linkID, secret := m["link_id"].(string), m["secret"].(string)
	w.wait("link.request")
	auth := func(seen int) *tWS {
		t.Helper()
		nw, _, err := e.dial(nil)
		if err != nil {
			t.Fatal(err)
		}
		if r := nw.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": secret, "seen": seen}); r["t"] != "ok" {
			t.Fatalf("link.auth (seen %d): %v", seen, r)
		}
		return nw
	}
	nw := auth(0)
	_ = nw.c.Close()
	time.Sleep(300 * time.Millisecond) // сервер замечает обрыв
	// Доверенное устройство отвечает, пока нового нет на связи: сообщение ждёт его; повтор не дублируется.
	for range 2 {
		if r := w.req(map[string]any{"t": "link.relay", "link_id": linkID, "data": "aW5pdA"}); r["t"] != "ok" {
			t.Fatalf("сообщение без нового устройства: %v", r)
		}
	}
	nw = auth(0)
	if got := nw.wait("link.relay"); got["data"] != "aW5pdA" || got["seq"] != float64(1) {
		t.Fatalf("досланное сообщение: %v", got)
	}
	// Ещё одно подключение (seen=1): полученное не повторяется, прежнее соединение закрывается.
	nw2 := auth(1)
	nw.closed()
	if r := nw2.req(map[string]any{"t": "link.relay", "data": "Y29uZmlybQ"}); r["t"] != "ok" {
		t.Fatalf("сообщение от нового: %v", r)
	}
	if got := w.wait("link.relay"); got["data"] != "Y29uZmlybQ" || got["seq"] != float64(1) {
		t.Fatalf("сообщение нового устройства: %v", got)
	}
	// Доверенное устройство переподключилось: запрос снова приходит, пропущенное — по link.sync.
	w2 := e.connect(u.devs[0])
	if got := w2.wait("link.request"); got["link_id"] != linkID {
		t.Fatalf("запрос после переподключения: %v", got)
	}
	if r := w2.req(map[string]any{"t": "link.sync", "link_id": linkID, "seen": 0}); r["t"] != "ok" || r["count"] != float64(1) {
		t.Fatalf("link.sync: %v", r)
	}
	if got := w2.wait("link.relay"); got["data"] != "Y29uZmlybQ" {
		t.Fatalf("досланное доверенному: %v", got)
	}
	// Другое устройство аккаунта не может вмешаться в чужое сопряжение.
	d2 := e.linkDevice(u, w2)
	w3 := e.connect(d2)
	if r := w3.req(map[string]any{"t": "link.relay", "link_id": linkID, "data": "eA"}); r["code"] != ErrCodeConflict {
		t.Fatalf("сопряжение перехвачено другим устройством: %v", r)
	}
	// Одобрение, пока нового устройства нет на связи, — оно получит его при подключении.
	_ = nw2.c.Close()
	time.Sleep(300 * time.Millisecond)
	devs := append(append([]*tDev{}, u.devs...), d)
	l, sig := u.list(u.ver+1, devs...)
	if r := w2.req(map[string]any{"t": "link.approve", "link_id": linkID, "list": l, "sig": sig}); r["t"] != "ok" {
		t.Fatalf("одобрение без нового устройства: %v", r)
	}
	nw3 := auth(1)
	ap := nw3.wait("link.approved")
	nw3.closed()
	d.token = ap["token"].(string)
	u.devs, u.ver = devs, u.ver+1
	e.connect(d)
	// Запрос завершён: подключиться к нему снова нельзя.
	nw4, _, _ := e.dial(nil)
	if r := nw4.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": secret}); r["code"] != ErrCodeUnauthorized {
		t.Fatalf("завершённый запрос доступен: %v", r)
	}
}

// Новое устройство отменило привязку: запрос удаляется сразу, доверенные устройства узнают об этом.
func TestDeviceLinkCancelByNew(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("gleb")
	e.mustRegister(u)
	w := e.connect(u.devs[0])
	d := newDev()
	_, m := e.post("/api/v1/link/start", map[string]any{"login": u.login, "password": u.pass, "device": d.in("телефон")})
	linkID, secret := m["link_id"].(string), m["secret"].(string)
	w.wait("link.request")
	nw, _, _ := e.dial(nil)
	if r := nw.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": secret}); r["t"] != "ok" {
		t.Fatal(r)
	}
	if r := nw.req(map[string]any{"t": "link.cancel"}); r["t"] != "ok" {
		t.Fatalf("link.cancel: %v", r)
	}
	if got := w.wait("link.cancelled"); got["link_id"] != linkID {
		t.Fatalf("отмена: %v", got)
	}
	nw.closed()
	if r := w.req(map[string]any{"t": "link.relay", "link_id": linkID, "data": "eA"}); r["code"] != ErrCodeNotFound {
		t.Fatalf("отменённый запрос жив: %v", r)
	}
}

func TestDeviceLinkRejectAndBadApprove(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("oleg")
	e.mustRegister(u)
	w1 := e.connect(u.devs[0])
	d := newDev()
	_, m := e.post("/api/v1/link/start", map[string]any{"login": u.login, "password": u.pass, "device": d.in("чужой")})
	linkID, secret := m["link_id"].(string), m["secret"].(string)
	w1.wait("link.request")
	nw, _, _ := e.dial(nil)
	if r := nw.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": "неверный"}); r["code"] != ErrCodeUnauthorized {
		t.Fatalf("неверный секрет запроса: %v", r)
	}
	nw, _, _ = e.dial(nil)
	if r := nw.req(map[string]any{"t": "link.auth", "link_id": linkID, "secret": secret}); r["t"] != "ok" {
		t.Fatal(r)
	}
	// новое устройство не может ничего, кроме сопряжения
	if r := nw.req(map[string]any{"t": "devices.list"}); r["code"] != ErrCodeForbidden {
		t.Fatalf("неподтверждённому устройству доступен список: %v", r)
	}
	// подтверждение списком, подписанным чужим ключом
	mal := newUser(u.login)
	l, sig := mal.list(2, append(u.devs, d)...)
	if r := w1.req(map[string]any{"t": "link.approve", "link_id": linkID, "list": l, "sig": sig}); r["code"] != ErrCodeBadRequest {
		t.Fatalf("список с чужой подписью принят: %v", r)
	}
	// версия не больше текущей
	l, sig = u.list(1, append(u.devs, d)...)
	if r := w1.req(map[string]any{"t": "link.approve", "link_id": linkID, "list": l, "sig": sig}); r["code"] != ErrCodeConflict {
		t.Fatalf("список со старой версией принят: %v", r)
	}
	if r := w1.req(map[string]any{"t": "link.reject", "link_id": linkID}); r["t"] != "ok" {
		t.Fatal(r)
	}
	nw.wait("link.rejected")
	nw.closed()
	if e.s.store.DeviceExists(d.id) {
		t.Fatal("отклонённое устройство добавлено")
	}
}

func TestRevokeDevice(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("pavel")
	e.mustRegister(u)
	w1 := e.connect(u.devs[0])
	d2 := e.linkDevice(u, w1)
	w2 := e.connect(d2)
	oldList, oldSig := u.list(u.ver, u.devs...) // текущий список с d2 (для попытки «воскрешения»)
	l, sig := u.list(u.ver+1, u.devs[0])
	r := w1.req(map[string]any{"t": "devices.set_list", "list": l, "sig": sig})
	if r["t"] != "ok" || len(r["removed"].([]any)) != 1 {
		t.Fatalf("отзыв: %v", r)
	}
	w2.waitFor("закрытие отозванного", func(m map[string]any) bool { return m["t"] == "closed" && m["reason"] == "revoked" })
	w2.closed()
	if e.s.store.DeviceExists(d2.id) {
		t.Fatal("отозванное устройство осталось")
	}
	// токен отозванного устройства больше не работает
	w, _, _ := e.dial(nil)
	if r := w.req(map[string]any{"t": "auth", "token": d2.token}); r["code"] != ErrCodeUnauthorized {
		t.Fatalf("токен отозванного устройства работает: %v", r)
	}
	// старый список с отозванным устройством принять нельзя
	if r := w1.req(map[string]any{"t": "devices.set_list", "list": oldList, "sig": oldSig}); r["code"] != ErrCodeConflict {
		t.Fatalf("старый список принят: %v", r)
	}
}

func TestAccountRotate(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("rita")
	e.mustRegister(u)
	w := e.connect(u.devs[0])
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	u.acct, u.acctPub = priv, base64.StdEncoding.EncodeToString(pub)
	l, sig := u.list(2, u.devs...)
	if r := w.req(map[string]any{"t": "account.rotate", "account_key": u.acctPub, "list": l, "sig": sig}); r["t"] != "ok" {
		t.Fatalf("смена ключа: %v", r)
	}
	got, _ := e.s.store.UserByLogin(u.login)
	if got.AccountKey != u.acctPub {
		t.Fatal("ключ аккаунта не сменился")
	}
}

func TestEndOtherSessions(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("sasha")
	e.mustRegister(u)
	w1 := e.connect(u.devs[0])
	d2 := e.linkDevice(u, w1)
	w2 := e.connect(d2)
	if r := w1.req(map[string]any{"t": "sessions.end_others"}); r["t"] != "ok" {
		t.Fatal(r)
	}
	w2.closed()
	if r := w1.req(map[string]any{"t": "ping"}); r["t"] != "ok" {
		t.Fatal("текущий сеанс завершился")
	}
	w, _, _ := e.dial(nil)
	if r := w.req(map[string]any{"t": "auth", "token": d2.token}); r["code"] != ErrCodeUnauthorized {
		t.Fatalf("сеанс второго устройства жив: %v", r)
	}
}

// ---------- состояние аккаунта ----------

func TestAccountState(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("tanya")
	e.mustRegister(u)
	w1 := e.connect(u.devs[0])
	d2 := e.linkDevice(u, w1)
	w2 := e.connect(d2)
	blob := base64.StdEncoding.EncodeToString([]byte("зашифровано"))
	r := w1.req(map[string]any{"t": "state.put", "base_version": 0, "blob": blob})
	if r["t"] != "ok" || r["version"].(float64) != 1 {
		t.Fatal(r)
	}
	w2.wait("state.changed")
	if r := w2.req(map[string]any{"t": "state.put", "base_version": 0, "blob": blob}); r["code"] != ErrCodeConflict || r["version"].(float64) != 1 {
		t.Fatalf("конфликт версий не обнаружен: %v", r)
	}
	if g := w2.req(map[string]any{"t": "state.get"}); g["blob"] != blob {
		t.Fatalf("state.get: %v", g)
	}
	big := base64.StdEncoding.EncodeToString(make([]byte, MaxAccountStateBytes+1))
	if r := w1.req(map[string]any{"t": "state.put", "base_version": 1, "blob": big}); r["code"] != ErrCodeBadRequest {
		t.Fatalf("слишком большое состояние принято: %v", r)
	}
}

// ---------- администратор: блокировка, сброс ----------

func TestBlockUser(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("ulya")
	e.mustRegister(u)
	w := e.connect(u.devs[0])
	usr, _ := e.s.store.UserByLogin(u.login)
	_ = e.s.store.SetBlocked(usr.ID, true)
	e.s.hub.kickUser(usr.ID, "blocked", "")
	w.closed()
	if st, m := e.login(u, u.devs[0], time.Now().Unix()); st != 403 || m["error"] != "blocked" {
		t.Fatalf("вход заблокированного: %d %v", st, m)
	}
}

func TestResetAndRecover(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("vera")
	e.mustRegister(u)
	usr, _ := e.s.store.UserByLogin(u.login)
	h, _ := HashPassword("временный-пароль")
	if err := e.s.store.ResetAccount(usr.ID, h); err != nil {
		t.Fatal(err)
	}
	u.pass = "временный-пароль"
	if st, m := e.login(u, u.devs[0], time.Now().Unix()); st != 409 || m["error"] != "recover_required" {
		t.Fatalf("вход после сброса: %d %v", st, m)
	}
	// новое первое устройство с новым ключом аккаунта
	nu := newUser(u.login)
	nu.pass = u.pass
	d := newDev()
	l, sig := nu.list(1, d)
	st, m := e.post("/api/v1/recover", map[string]any{"login": u.login, "password": u.pass, "account_key": nu.acctPub,
		"device": d.in("новый телефон"), "list": l, "sig": sig})
	if st != 200 || m["must_change_password"] != true {
		t.Fatalf("восстановление: %d %v", st, m)
	}
	d.token = m["token"].(string)
	w := e.connect(d)
	if r := w.req(map[string]any{"t": "devices.list"}); r["code"] != ErrCodePasswordChange {
		t.Fatalf("до смены временного пароля доступно всё: %v", r)
	}
	if r := w.req(map[string]any{"t": "password.change", "old": "временный-пароль", "new": "новый-постоянный-пароль"}); r["t"] != "ok" {
		t.Fatal(r)
	}
	if r := w.req(map[string]any{"t": "devices.list"}); r["t"] != "ok" {
		t.Fatalf("после смены пароля: %v", r)
	}
	// второй раз восстановить нельзя
	st, _ = e.post("/api/v1/recover", map[string]any{"login": u.login, "password": "новый-постоянный-пароль", "account_key": nu.acctPub,
		"device": newDev().in("x"), "list": l, "sig": sig})
	if st != 403 {
		t.Fatalf("повторное восстановление: %d", st)
	}
}

// ---------- панель ----------

// adminClient ведёт себя как браузер: помнит Referrer-Policy страницы и отправляет формы с тем Origin, который
// по правилам Fetch прислал бы браузер (при «no-referrer» — «null»). Без этого тесты проходили, а вход в панель
// из настоящего браузера отвергался.
type adminClient struct {
	e      *env
	c      *http.Client
	policy string
}

func (e *env) adminClient() *adminClient {
	jar, _ := cookiejar.New(nil)
	return &adminClient{e: e, c: &http.Client{Transport: e.ts.Client().Transport, Jar: jar,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}
}

func (a *adminClient) get(path string) (int, string) {
	resp, err := a.c.Get(a.e.ts.URL + path)
	if err != nil {
		a.e.t.Fatal(err)
	}
	defer resp.Body.Close()
	if strings.Contains(resp.Header.Get("Content-Type"), "text/html") {
		a.policy = resp.Header.Get("Referrer-Policy")
	}
	b, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, string(b)
}

func (a *adminClient) post(path string, form url.Values) (int, string) {
	if a.policy == "" || (path == "/admin/login" && form.Get("csrf") == "") {
		// форма всегда отправляется со страницы панели; у формы входа — свой токен
		_, body := a.get("/admin/login")
		if path == "/admin/login" && form.Get("csrf") == "" {
			form.Set("csrf", csrfFrom(a.e.t, body))
		}
	}
	origin := a.e.ts.URL
	if a.policy == "no-referrer" {
		origin = "null"
	}
	req, _ := http.NewRequest(http.MethodPost, a.e.ts.URL+path, strings.NewReader(form.Encode()))
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	req.Header.Set("Origin", origin)
	resp, err := a.c.Do(req)
	if err != nil {
		a.e.t.Fatal(err)
	}
	defer resp.Body.Close()
	b, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, string(b)
}

func csrfFrom(t testing.TB, html string) string {
	i := strings.Index(html, `name="csrf" value="`)
	if i < 0 {
		t.Fatal("на странице нет CSRF-токена")
	}
	rest := html[i+len(`name="csrf" value="`):]
	return rest[:strings.Index(rest, `"`)]
}

// Вход в панель не зависит от того, сообщает ли браузер, откуда отправлена форма: защищает токен формы.
func TestAdminLoginFormToken(t *testing.T) {
	e := newEnv(t, RegInvite)
	h, _ := HashPassword("пароль-администратора")
	_ = e.s.store.CreateAdmin("admin", h)
	good := url.Values{"login": {"admin"}, "password": {"пароль-администратора"}}
	fetchSite := ""
	send := func(a *adminClient, origin string, form url.Values) int {
		req, _ := http.NewRequest(http.MethodPost, e.ts.URL+"/admin/login", strings.NewReader(form.Encode()))
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		if origin != "" {
			req.Header.Set("Origin", origin)
		}
		if fetchSite != "" {
			req.Header.Set("Sec-Fetch-Site", fetchSite)
		}
		resp, err := a.c.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		resp.Body.Close()
		return resp.StatusCode
	}
	withToken := func(a *adminClient) url.Values {
		_, body := a.get("/admin/login")
		f := url.Values{"csrf": {csrfFrom(t, body)}}
		for k, v := range good {
			f[k] = v
		}
		return f
	}
	// браузер скрыл источник («Origin: null») или не прислал его — вход по токену работает
	for _, origin := range []string{"null", ""} {
		a := e.adminClient()
		if st := send(a, origin, withToken(a)); st != http.StatusSeeOther {
			t.Fatalf("вход с Origin %q: %d", origin, st)
		}
	}
	// без токена (подделка с чужого сайта: cookie страницы входа туда не попадает) — отказ, попытка не считается
	a := e.adminClient()
	if st := send(a, "null", good); st != http.StatusBadRequest {
		t.Fatalf("вход без токена: %d", st)
	}
	f := withToken(a)
	f.Set("csrf", strings.Repeat("x", 32))
	if st := send(a, "", f); st != http.StatusBadRequest {
		t.Fatalf("чужой токен: %d", st)
	}
	// явно чужой сайт — отказ даже с токеном
	if st := send(a, "https://evil.example", withToken(a)); st != http.StatusBadRequest {
		t.Fatalf("чужой Origin: %d", st)
	}
	// сразу после отказов правильный вход проходит — они не считались неудачными попытками
	if st := send(a, e.ts.URL, withToken(a)); st != http.StatusSeeOther {
		t.Fatalf("вход после отказов: %d", st)
	}
	// как браузер с жёсткой приватностью (так было у NetLoom): Origin null, но Sec-Fetch-Site: same-origin
	fetchSite = "same-origin"
	c := e.adminClient()
	if st := send(c, "null", withToken(c)); st != http.StatusSeeOther {
		t.Fatalf("Origin null, Sec-Fetch-Site same-origin: %d", st)
	}
	// браузер сообщил, что запрос с другого сайта, — отказ даже с токеном
	fetchSite = "cross-site"
	b := e.adminClient()
	if st := send(b, "null", withToken(b)); st != http.StatusBadRequest {
		t.Fatalf("Sec-Fetch-Site cross-site: %d", st)
	}
}

func TestAdminPanel(t *testing.T) {
	e := newEnv(t, RegInvite)
	h, _ := HashPassword("пароль-администратора")
	_ = e.s.store.CreateAdmin("admin", h)
	a := e.adminClient()
	if st, _ := a.get("/admin/"); st != http.StatusSeeOther {
		t.Fatalf("панель без входа: %d", st)
	}
	if st, _ := a.post("/admin/login", url.Values{"login": {"admin"}, "password": {"неверный"}}); st != 401 {
		t.Fatalf("неверный пароль панели: %d", st)
	}
	if st, _ := a.post("/admin/login", url.Values{"login": {"admin"}, "password": {"пароль-администратора"}}); st != http.StatusSeeOther {
		t.Fatalf("вход в панель: %d", st)
	}
	st, body := a.get("/admin/")
	if st != 200 || !strings.Contains(body, "Состояние сервера") {
		t.Fatalf("главная панели: %d", st)
	}
	csrf := csrfFrom(t, body)
	// без CSRF-токена
	if st, _ := a.post("/admin/invites", url.Values{"hours": {"2"}}); st != 403 {
		t.Fatalf("форма без CSRF принята: %d", st)
	}
	// заметка с HTML экранируется
	st, body = a.post("/admin/invites", url.Values{"csrf": {csrf}, "hours": {"2"}, "note": {`<script>alert(1)</script>`}})
	if st != 200 || !strings.Contains(body, "netlyro://join?") || !strings.Contains(body, "data:image/png;base64,") {
		t.Fatalf("создание приглашения: %d", st)
	}
	if strings.Contains(body, "<script>alert(1)</script>") || !strings.Contains(body, "&lt;script&gt;") {
		t.Fatal("заметка не экранирована")
	}
	for _, p := range []string{"/admin/users", "/admin/connections", "/admin/settings", "/admin/invites"} {
		if st, _ := a.get(p); st != 200 {
			t.Fatalf("%s: %d", p, st)
		}
	}
	// смена режима регистрации
	if st, _ := a.post("/admin/settings", url.Values{"csrf": {csrf}, "reg_mode": {"open"}, "max_users": {"10"}, "invite_ttl": {"24"}, "name": {"Тест"}}); st != http.StatusSeeOther {
		t.Fatalf("сохранение настроек: %d", st)
	}
	if e.s.RegMode() != RegOpen || e.s.MaxUsers() != 10 {
		t.Fatal("настройки не сохранились")
	}
	// заголовки безопасности
	resp, _ := a.c.Get(e.ts.URL + "/admin/")
	resp.Body.Close()
	if !strings.Contains(resp.Header.Get("Content-Security-Policy"), "default-src 'none'") || resp.Header.Get("X-Frame-Options") != "DENY" {
		t.Fatalf("нет заголовков безопасности: %v", resp.Header)
	}
}

func TestAdminTOTPAndLockout(t *testing.T) {
	e := newEnv(t, RegInvite)
	h, _ := HashPassword("пароль-администратора")
	_ = e.s.store.CreateAdmin("root", h)
	adm, _ := e.s.store.AdminByLogin("root")
	secret := NewTOTPSecret()
	_ = e.s.store.SetAdminTOTP(adm.ID, secret)
	a := e.adminClient()
	if st, _ := a.post("/admin/login", url.Values{"login": {"root"}, "password": {"пароль-администратора"}}); st != 401 {
		t.Fatalf("вход без кода 2FA: %d", st)
	}
	code := TOTPCodeAt(secret, time.Now())
	if st, _ := a.post("/admin/login", url.Values{"login": {"root"}, "password": {"пароль-администратора"}, "code": {code}}); st != http.StatusSeeOther {
		t.Fatalf("вход с кодом 2FA: %d", st)
	}
	b := e.adminClient()
	for i := 0; i < 5; i++ {
		b.post("/admin/login", url.Values{"login": {"root"}, "password": {"неверно"}})
	}
	if st, _ := b.post("/admin/login", url.Values{"login": {"root"}, "password": {"пароль-администратора"}, "code": {TOTPCodeAt(secret, time.Now())}}); st != 429 {
		t.Fatalf("перебор паролей панели не блокируется: %d", st)
	}
}

// ---------- журналы, TURN, прочее ----------

func TestLogsHaveNoSecrets(t *testing.T) {
	e := newEnv(t, RegInvite)
	link, _ := e.s.CreateInvite(time.Hour, "")
	u0, _ := url.Parse(link)
	invite := u0.Query().Get("t")
	u := newUser("wanda")
	if st, m := e.register(u, invite); st != 200 {
		t.Fatalf("%d %v", st, m)
	}
	e.login(u, u.devs[0], time.Now().Unix())
	w := e.connect(u.devs[0])
	w.req(map[string]any{"t": "turn.creds"})
	h, _ := HashPassword("пароль-администратора")
	_ = e.s.store.CreateAdmin("admin", h)
	e.adminClient().post("/admin/login", url.Values{"login": {"admin"}, "password": {"пароль-администратора"}})
	logs := e.log.String()
	for name, secret := range map[string]string{"пароль": u.pass, "токен": u.devs[0].token, "приглашение": invite,
		"пароль администратора": "пароль-администратора", "секрет TURN": "test-turn-secret-0123456789"} {
		if strings.Contains(logs, secret) {
			t.Errorf("в журнале найден %s", name)
		}
	}
}

func TestPeerAllowed(t *testing.T) {
	for ip, want := range map[string]bool{"8.8.8.8": true, "10.1.2.3": false, "127.0.0.1": false, "192.168.1.5": false,
		"169.254.169.254": false, "100.64.0.1": false, "::ffff:10.0.0.1": false, "::1": false, "2a00:1450::1": true} {
		if got := peerAllowed(net.ParseIP(ip), false); got != want {
			t.Errorf("%s: %v, ожидалось %v", ip, got, want)
		}
	}
}

func TestTOTPVector(t *testing.T) {
	// RFC 6238, секрет «12345678901234567890», время 59 с → 94287082 (последние 6 цифр)
	secret := b32.EncodeToString([]byte("12345678901234567890"))
	if got := TOTPCodeAt(secret, time.Unix(59, 0)); got != "287082" {
		t.Fatalf("TOTP: %s", got)
	}
	if !CheckTOTP(secret, "287082", time.Unix(59, 0)) || CheckTOTP(secret, "000000", time.Unix(59, 0)) {
		t.Fatal("проверка TOTP")
	}
}

func TestPasswordHash(t *testing.T) {
	h, err := HashPassword("секрет")
	if err != nil || !strings.HasPrefix(h, "$argon2id$v=19$m=19456,t=2,p=1$") {
		t.Fatalf("хеш: %s %v", h, err)
	}
	if !CheckPassword("секрет", h) || CheckPassword("Секрет", h) || CheckPassword("секрет", "мусор") {
		t.Fatal("проверка пароля")
	}
}

func TestBackupWithoutSessions(t *testing.T) {
	e := newEnv(t, RegOpen)
	u := newUser("xenia")
	e.mustRegister(u)
	dest := filepath.Join(t.TempDir(), "backup.db")
	if err := e.s.store.Backup(dest); err != nil {
		t.Fatal(err)
	}
	b, err := OpenStore(filepath.Dir(dest))
	if err != nil {
		t.Fatal(err)
	}
	b.Close()
	if err := os.Rename(dest, filepath.Join(filepath.Dir(dest), "netlyro.db")); err != nil {
		t.Fatal(err)
	}
	b, err = OpenStore(filepath.Dir(dest))
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	if b.CountUsers() != 1 {
		t.Fatal("в копии нет пользователя")
	}
	if _, _, err := b.SessionDevice(TokenHash(u.devs[0].token)); err == nil {
		t.Fatal("в резервной копии остались сеансы")
	}
}

func TestConfigValidate(t *testing.T) {
	c := DefaultConfig(t.TempDir())
	if c.Validate() == nil {
		t.Fatal("пустой адрес принят")
	}
	c.PublicHost = "203.0.113.5"
	c.TLS.Mode = TLSModeACME
	if c.Validate() == nil {
		t.Fatal("Let's Encrypt для IP принят")
	}
	c.TLS.Mode = TLSModeSelf
	c.TURN.Secret = "short"
	if c.Validate() == nil {
		t.Fatal("короткий секрет TURN принят")
	}
	c.TURN.Secret = RandomID(32)
	if err := c.Validate(); err != nil {
		t.Fatal(err)
	}
}

func TestSetupPortAnswer(t *testing.T) {
	// ответ «номер порта» без двоеточия; занятый порт — переспросить
	busy, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer busy.Close()
	_, busyPort, _ := net.SplitHostPort(busy.Addr().String())
	free, _ := net.Listen("tcp", "127.0.0.1:0")
	_, freePort, _ := net.SplitHostPort(free.Addr().String())
	free.Close()
	if NormalizeListen(" 9443 ") != ":9443" || NormalizeListen("127.0.0.1:9443") != "127.0.0.1:9443" {
		t.Fatal("NormalizeListen")
	}
	if err := checkListen("127.0.0.1:" + busyPort); err == nil || !strings.Contains(err.Error(), "занят") {
		t.Fatalf("занятый порт: %v", err)
	}
	if err := checkListen("70000"); err == nil {
		t.Fatal("порт 70000 принят")
	}
	if err := checkListen("127.0.0.1:" + freePort); err != nil {
		t.Fatalf("свободный порт: %v", err)
	}
	c := Config{PublicHost: "127.0.0.1", Listen: freePort}
	c.TLS.Mode = TLSModeSelf
	c.TURN.Mode = TURNOff
	if err := c.Validate(); err != nil || c.Listen != ":"+freePort {
		t.Fatalf("listen из одного номера: %q %v", c.Listen, err)
	}
}

func TestSetupNonInteractive(t *testing.T) {
	dir := t.TempDir()
	var out bytes.Buffer
	err := RunSetup(dir, strings.NewReader(""), &out, SetupOptions{Host: "127.0.0.1", Listen: "127.0.0.1:0", TLSMode: TLSModeSelf,
		RegMode: RegInvite, AdminLogin: "admin", AdminPassword: "очень-длинный-пароль", TURNMode: TURNExternal, NonInteractive: true})
	if err != nil {
		t.Fatalf("%v\n%s", err, out.String())
	}
	cfg, err := LoadConfig(dir)
	if err != nil || cfg.TURN.Mode != TURNExternal || len(cfg.TURN.Secret) < 16 {
		t.Fatalf("настройки после мастера: %+v %v", cfg, err)
	}
	if _, err := os.Stat(filepath.Join(dir, "turnserver.conf.example")); err != nil {
		t.Fatal("нет примера настроек Coturn")
	}
	if !strings.Contains(out.String(), "Отпечаток сертификата") {
		t.Fatal("мастер не показал отпечаток")
	}
	if err := RunSetup(dir, strings.NewReader(""), &out, SetupOptions{NonInteractive: true}); err == nil {
		t.Fatal("повторная настройка без --force прошла")
	}
}
