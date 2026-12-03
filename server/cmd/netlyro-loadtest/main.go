// netlyro-loadtest — нагрузочная проверка сервера NetLyro и TURN с замером ресурсов процесса.
//
// Сценарий signal: ожидание → 5 пользователей в сети (у одного два устройства) → сигнализация
// установки соединений + панель администратора → перезапуск сервера и восстановление соединений.
// Сценарий turn: аудиозвонки через TURN, ступени скорости и передача 1 ГБ через TURN.
// Сценарий scale: сервер у предела соединений — сотни пользователей с разных адресов 127.x.y.z,
// подписки на статус, сигнализация в обычном и пиковом режиме с замером задержки, отказ сверх
// предела, перезапуск и восстановление всех соединений.
//
// Ресурсы снимаются раз в секунду из /proc/<pid> (процессор, память, запись на диск), поэтому
// инструмент запускается на той же машине, что и измеряемый процесс, и с правами на чтение /proc.
package main

import (
	"bufio"
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/cookiejar"
	"net/url"
	"os"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gorilla/websocket"
	"github.com/pion/logging"
	"github.com/pion/turn/v5"
)

var (
	serverURL  = flag.String("server", "https://127.0.0.1:8443", "адрес сервера")
	scenario   = flag.String("scenario", "signal", "signal, turn или scale")
	pidCmd     = flag.String("pid-cmd", "", "команда, печатающая PID измеряемого процесса")
	label      = flag.String("label", "", "подпись прогона в отчёте")
	users      = flag.Int("users", 5, "сколько пользователей")
	phaseSec   = flag.Int("phase", 30, "длительность фазы, секунд")
	adminLogin = flag.String("admin", "", "логин администратора (нагрузка на панель)")
	adminPass  = flag.String("admin-pass", "", "пароль администратора")
	restartCmd = flag.String("restart-cmd", "", "команда перезапуска сервера (фаза перезапуска)")
	calls      = flag.Int("calls", 2, "одновременных звонков через TURN")
	fileMB     = flag.Int("file-mb", 1024, "размер «файла» через TURN, МБ")
	fileMbit   = flag.Int("file-mbit", 40, "скорость передачи файла через TURN, Мбит/с")
	steps      = flag.String("steps", "10,25,50", "ступени скорости через TURN, Мбит/с")
	outFile    = flag.String("out", "", "файл для результатов в JSON")
	maxConns   = flag.Int("max-conns", 500, "scale: предел соединений сервера (проверяется отказ сверх него)")
	watchN     = flag.Int("watch", 20, "scale: на скольких собеседников подписан каждый")
	perIP      = flag.Int("per-ip", 4, "scale: пользователей с одного адреса 127.x.y.z")
)

var httpc = &http.Client{Timeout: 30 * time.Second, Transport: &http.Transport{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}}}

func main() {
	flag.Parse()
	rep := &report{Label: *label, Scenario: *scenario, Started: time.Now()}
	var err error
	switch *scenario {
	case "signal":
		err = runSignal(rep)
	case "turn":
		err = runTURN(rep)
	case "scale":
		err = runScale(rep)
	default:
		err = fmt.Errorf("неизвестный сценарий %q", *scenario)
	}
	rep.print()
	if *outFile != "" {
		b, _ := json.MarshalIndent(rep, "", "  ")
		_ = os.WriteFile(*outFile, b, 0o644)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "ОШИБКА:", err)
		os.Exit(1)
	}
}

// ---------- замер ресурсов процесса ----------

type phaseResult struct {
	Name       string            `json:"name"`
	Seconds    float64           `json:"seconds"`
	CPUAvg     float64           `json:"cpu_avg_pct"`
	CPUMax     float64           `json:"cpu_max_pct"`
	RSSAvgMB   float64           `json:"rss_avg_mb"`
	RSSMaxMB   float64           `json:"rss_max_mb"`
	DiskWriteK float64           `json:"disk_write_kb"`
	Extra      map[string]string `json:"extra,omitempty"`
}

type report struct {
	Label    string        `json:"label"`
	Scenario string        `json:"scenario"`
	Started  time.Time     `json:"started"`
	Phases   []phaseResult `json:"phases"`
}

func (r *report) print() {
	fmt.Printf("\n=== %s (%s) ===\n", r.Label, r.Scenario)
	fmt.Printf("%-34s %7s %9s %9s %9s %9s %10s  %s\n", "Фаза", "сек", "CPU ср,%", "CPU макс", "RSS ср", "RSS макс", "Диск, КБ", "Прочее")
	for _, p := range r.Phases {
		var extra []string
		keys := make([]string, 0, len(p.Extra))
		for k := range p.Extra {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			extra = append(extra, k+"="+p.Extra[k])
		}
		fmt.Printf("%-34s %7.0f %9.1f %9.1f %8.1fМ %8.1fМ %10.0f  %s\n", p.Name, p.Seconds, p.CPUAvg, p.CPUMax, p.RSSAvgMB, p.RSSMaxMB, p.DiskWriteK, strings.Join(extra, " "))
	}
}

func currentPID() int {
	if *pidCmd == "" {
		return 0
	}
	out, err := exec.Command("sh", "-c", *pidCmd).Output()
	if err != nil {
		return 0
	}
	n, _ := strconv.Atoi(strings.TrimSpace(string(out)))
	return n
}

type procSample struct {
	ticks  uint64
	rssKB  uint64
	writeB uint64
	ok     bool
}

func readProc(pid int) procSample {
	var s procSample
	if pid <= 0 {
		return s
	}
	b, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return s
	}
	// поля после имени процесса в скобках; utime и stime — 14-е и 15-е
	str := string(b)
	i := strings.LastIndexByte(str, ')')
	f := strings.Fields(str[i+2:])
	if len(f) > 13 {
		ut, _ := strconv.ParseUint(f[11], 10, 64)
		st, _ := strconv.ParseUint(f[12], 10, 64)
		s.ticks = ut + st
	}
	if st, err := os.ReadFile(fmt.Sprintf("/proc/%d/status", pid)); err == nil {
		sc := bufio.NewScanner(bytes.NewReader(st))
		for sc.Scan() {
			if strings.HasPrefix(sc.Text(), "VmRSS:") {
				s.rssKB, _ = strconv.ParseUint(strings.Fields(sc.Text())[1], 10, 64)
			}
		}
	}
	if io, err := os.ReadFile(fmt.Sprintf("/proc/%d/io", pid)); err == nil {
		for _, line := range strings.Split(string(io), "\n") {
			if strings.HasPrefix(line, "write_bytes:") {
				s.writeB, _ = strconv.ParseUint(strings.TrimSpace(line[len("write_bytes:"):]), 10, 64)
			}
		}
	}
	s.ok = true
	return s
}

// measure выполняет work и раз в секунду снимает ресурсы процесса.
func measure(rep *report, name string, work func(extra map[string]string) error) error {
	const clkTck = 100.0 // USER_HZ в Linux
	extra := map[string]string{}
	stop := make(chan struct{})
	var mu sync.Mutex
	var cpus, rss []float64
	var diskStart, diskLast uint64
	go func() {
		pid := currentPID()
		prev := readProc(pid)
		diskStart = prev.writeB
		diskLast = prev.writeB
		t := time.NewTicker(time.Second)
		defer t.Stop()
		for {
			select {
			case <-stop:
				return
			case <-t.C:
				cur := readProc(pid)
				if !cur.ok { // процесс перезапустился — новый PID
					pid = currentPID()
					prev = readProc(pid)
					continue
				}
				mu.Lock()
				if cur.ticks >= prev.ticks {
					cpus = append(cpus, float64(cur.ticks-prev.ticks)/clkTck*100)
				}
				rss = append(rss, float64(cur.rssKB)/1024)
				if cur.writeB >= diskLast {
					diskLast = cur.writeB
				}
				mu.Unlock()
				prev = cur
			}
		}
	}()
	start := time.Now()
	err := work(extra)
	close(stop)
	time.Sleep(50 * time.Millisecond)
	mu.Lock()
	defer mu.Unlock()
	p := phaseResult{Name: name, Seconds: time.Since(start).Seconds(), Extra: extra, DiskWriteK: float64(diskLast-diskStart) / 1024}
	p.CPUAvg, p.CPUMax = avgMax(cpus)
	p.RSSAvgMB, p.RSSMaxMB = avgMax(rss)
	rep.Phases = append(rep.Phases, p)
	fmt.Printf("фаза «%s» завершена: CPU ср %.1f%%, RSS макс %.1f МБ\n", name, p.CPUAvg, p.RSSMaxMB)
	return err
}

func avgMax(v []float64) (float64, float64) {
	if len(v) == 0 {
		return 0, 0
	}
	var sum, max float64
	for _, x := range v {
		sum += x
		if x > max {
			max = x
		}
	}
	return sum / float64(len(v)), max
}

// ---------- клиент сервера ----------

type device struct {
	id, curve, ed, token string
	priv                 ed25519.PrivateKey
}

func newDevice() *device {
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	c := make([]byte, 32)
	_, _ = rand.Read(c)
	b := make([]byte, 16)
	_, _ = rand.Read(b)
	return &device{id: base64.RawURLEncoding.EncodeToString(b), curve: base64.StdEncoding.EncodeToString(c),
		ed: base64.StdEncoding.EncodeToString(pub), priv: priv}
}

func (d *device) in(name string) map[string]any {
	return map[string]any{"id": d.id, "name": name, "platform": "linux", "curve": d.curve, "ed": d.ed}
}

type user struct {
	login, pass, pid string
	src              string // адрес источника (сценарий scale)
	acct             ed25519.PrivateKey
	acctPub          string
	devs             []*device
	ver              int64
}

func newUser(login string) *user {
	pub, priv, _ := ed25519.GenerateKey(rand.Reader)
	return &user{login: login, pass: "нагрузка-" + login, acct: priv, acctPub: base64.StdEncoding.EncodeToString(pub)}
}

func (u *user) list(ver int64, devs ...*device) (string, string) {
	type ld struct {
		ID    string `json:"id"`
		Curve string `json:"curve"`
		Ed    string `json:"ed"`
	}
	l := struct {
		V       int    `json:"v"`
		User    string `json:"user"`
		Version int64  `json:"version"`
		Devices []ld   `json:"devices"`
	}{V: 1, User: u.login, Version: ver}
	for _, d := range devs {
		l.Devices = append(l.Devices, ld{d.id, d.curve, d.ed})
	}
	raw, _ := json.Marshal(l)
	return base64.StdEncoding.EncodeToString(raw), base64.StdEncoding.EncodeToString(ed25519.Sign(u.acct, raw))
}

func post(path string, body any) (map[string]any, error) { return postFrom("", path, body) }

// srcClients — клиенты HTTP с адресом источника: сервер ограничивает регистрацию и подключения с одного IP,
// поэтому сотни «пользователей» сценария scale приходят с разных адресов 127.x.y.z.
var srcClients sync.Map

func httpFrom(src string) *http.Client {
	if src == "" {
		return httpc
	}
	if c, ok := srcClients.Load(src); ok {
		return c.(*http.Client)
	}
	nd := &net.Dialer{LocalAddr: &net.TCPAddr{IP: net.ParseIP(src)}, Timeout: 10 * time.Second}
	c := &http.Client{Timeout: 120 * time.Second, Transport: &http.Transport{
		TLSClientConfig: &tls.Config{InsecureSkipVerify: true}, DialContext: nd.DialContext}}
	srcClients.Store(src, c)
	return c
}

func postFrom(src, path string, body any) (map[string]any, error) {
	b, _ := json.Marshal(body)
	resp, err := httpFrom(src).Post(*serverURL+path, "application/json", bytes.NewReader(b))
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	var m map[string]any
	_ = json.NewDecoder(resp.Body).Decode(&m)
	if resp.StatusCode != 200 {
		return m, fmt.Errorf("%s: %d %v", path, resp.StatusCode, m)
	}
	return m, nil
}

func (u *user) register() error {
	d := newDevice()
	l, sig := u.list(1, d)
	m, err := postFrom(u.src, "/api/v1/register", map[string]any{"login": u.login, "password": u.pass, "account_key": u.acctPub,
		"device": d.in("нагрузка"), "list": l, "sig": sig})
	if err != nil {
		return err
	}
	d.token = m["token"].(string)
	u.pid = m["user"].(map[string]any)["id"].(string)
	u.devs, u.ver = []*device{d}, 1
	return nil
}

// conn — соединение WebSocket с переподключением (как у настоящего клиента).
type conn struct {
	mu        sync.Mutex
	ws        *websocket.Conn
	src       string
	dev       *device
	watch     []string
	n         atomic.Int64
	waiters   sync.Map // id → chan map[string]any
	events    chan map[string]any
	closed    atomic.Bool
	reconnect atomic.Int64
	online    atomic.Bool
	signals   atomic.Int64
	retrying  atomic.Bool
}

func wsURL() string {
	u, _ := url.Parse(*serverURL)
	return "wss://" + u.Host + "/api/v1/ws"
}

func dial() (*websocket.Conn, error) { return dialFrom("") }

// dialFrom открывает WebSocket; при отказе сервера (предел соединений) ошибка содержит код ответа HTTP.
func dialFrom(src string) (*websocket.Conn, error) {
	d := websocket.Dialer{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}, HandshakeTimeout: 10 * time.Second}
	if src != "" {
		nd := &net.Dialer{LocalAddr: &net.TCPAddr{IP: net.ParseIP(src)}, Timeout: 10 * time.Second}
		d.NetDialContext = nd.DialContext
	}
	c, resp, err := d.Dial(wsURL(), nil)
	if err != nil && resp != nil {
		return nil, fmt.Errorf("%w (HTTP %d)", err, resp.StatusCode)
	}
	return c, err
}

func openConn(dev *device, watch []string) (*conn, error) { return openConnFrom("", dev, watch) }

func openConnFrom(src string, dev *device, watch []string) (*conn, error) {
	c := &conn{src: src, dev: dev, watch: watch, events: make(chan map[string]any, 1024)}
	if err := c.connect(); err != nil {
		return nil, err
	}
	return c, nil
}

func (c *conn) connect() error {
	ws, err := dialFrom(c.src)
	if err != nil {
		return err
	}
	c.mu.Lock()
	c.ws = ws
	c.mu.Unlock()
	go c.readLoop(ws)
	if r := c.req(map[string]any{"t": "auth", "token": c.dev.token, "proto": 1}); r["t"] != "ok" {
		// сервер ещё запускается или отказал: это соединение больше не нужно, переподключение — заново
		c.mu.Lock()
		if c.ws == ws {
			c.ws = nil
		}
		c.mu.Unlock()
		ws.Close()
		return fmt.Errorf("вход: %v", r)
	}
	if len(c.watch) > 0 {
		c.req(map[string]any{"t": "presence.sub", "users": c.watch})
	}
	c.online.Store(true)
	return nil
}

func (c *conn) readLoop(ws *websocket.Conn) {
	for {
		_, data, err := ws.ReadMessage()
		if err != nil {
			c.mu.Lock()
			current := c.ws == ws
			c.mu.Unlock()
			if current {
				c.online.Store(false)
				if !c.closed.Load() && c.retrying.CompareAndSwap(false, true) {
					go c.reconnectLoop()
				}
			}
			return
		}
		var m map[string]any
		if json.Unmarshal(data, &m) != nil {
			continue
		}
		if id, ok := m["id"].(float64); ok {
			if ch, ok := c.waiters.LoadAndDelete(int64(id)); ok {
				ch.(chan map[string]any) <- m
				continue
			}
		}
		if m["t"] == "signal" {
			c.signals.Add(1)
			latencies.note(m["data"])
		}
		select {
		case c.events <- m:
		default:
		}
	}
}

func (c *conn) reconnectLoop() {
	defer c.retrying.Store(false)
	delay := time.Second
	for !c.closed.Load() {
		time.Sleep(delay)
		if err := c.connect(); err == nil {
			c.reconnect.Add(1)
			return
		}
		if delay < 10*time.Second {
			delay *= 2
		}
	}
}

func (c *conn) req(m map[string]any) map[string]any {
	id := c.n.Add(1)
	m["id"] = id
	ch := make(chan map[string]any, 1)
	c.waiters.Store(id, ch)
	b, _ := json.Marshal(m)
	c.mu.Lock()
	ws := c.ws
	err := errors.New("нет соединения")
	if ws != nil {
		err = ws.WriteMessage(websocket.TextMessage, b)
	}
	c.mu.Unlock()
	if err != nil {
		c.waiters.Delete(id)
		return map[string]any{"t": "err", "code": "write"}
	}
	select {
	case r := <-ch:
		return r
	case <-time.After(10 * time.Second):
		c.waiters.Delete(id)
		return map[string]any{"t": "err", "code": "timeout"}
	}
}

func (c *conn) waitEvent(typ string, timeout time.Duration) (map[string]any, error) {
	deadline := time.After(timeout)
	for {
		select {
		case m := <-c.events:
			if m["t"] == typ {
				return m, nil
			}
		case <-deadline:
			return nil, fmt.Errorf("не дождались %s", typ)
		}
	}
}

func (c *conn) close() {
	c.closed.Store(true)
	c.mu.Lock()
	if c.ws != nil {
		c.ws.Close()
	}
	c.mu.Unlock()
}

// linkSecond добавляет пользователю второе устройство через первое (как при сканировании QR).
func linkSecond(u *user, first *conn) (*device, error) {
	d := newDevice()
	m, err := post("/api/v1/link/start", map[string]any{"login": u.login, "password": u.pass, "device": d.in("второе")})
	if err != nil {
		return nil, err
	}
	linkID, secret := m["link_id"].(string), m["secret"].(string)
	if _, err := first.waitEvent("link.request", 10*time.Second); err != nil {
		return nil, err
	}
	nw, err := dial()
	if err != nil {
		return nil, err
	}
	defer nw.Close()
	_ = nw.WriteJSON(map[string]any{"t": "link.auth", "id": 1, "link_id": linkID, "secret": secret})
	var resp map[string]any
	if err := nw.ReadJSON(&resp); err != nil || resp["t"] != "ok" {
		return nil, fmt.Errorf("link.auth: %v %v", resp, err)
	}
	l, sig := u.list(u.ver+1, append(u.devs, d)...)
	if r := first.req(map[string]any{"t": "link.approve", "link_id": linkID, "list": l, "sig": sig}); r["t"] != "ok" {
		return nil, fmt.Errorf("approve: %v", r)
	}
	for {
		var ev map[string]any
		_ = nw.SetReadDeadline(time.Now().Add(10 * time.Second))
		if err := nw.ReadJSON(&ev); err != nil {
			return nil, err
		}
		if ev["t"] == "link.approved" {
			d.token = ev["token"].(string)
			u.devs, u.ver = append(u.devs, d), u.ver+1
			return d, nil
		}
	}
}

// ---------- сценарий signal ----------

func runSignal(rep *report) error {
	phase := time.Duration(*phaseSec) * time.Second
	if err := measure(rep, "ожидание (никто не подключён)", func(map[string]string) error { time.Sleep(phase); return nil }); err != nil {
		return err
	}
	var us []*user
	var conns []*conn
	defer func() {
		for _, c := range conns {
			c.close()
		}
	}()
	tag := strconv.FormatInt(time.Now().Unix()%100000, 36)
	for i := 0; i < *users; i++ {
		u := newUser(fmt.Sprintf("lt%s%d", tag, i))
		if err := u.register(); err != nil {
			return err
		}
		us = append(us, u)
	}
	var pids []string
	for _, u := range us {
		pids = append(pids, u.pid)
	}
	err := measure(rep, fmt.Sprintf("%d польз. в сети, у одного 2 устройства", *users), func(extra map[string]string) error {
		for _, u := range us {
			c, err := openConn(u.devs[0], pids)
			if err != nil {
				return err
			}
			conns = append(conns, c)
		}
		d2, err := linkSecond(us[0], conns[0])
		if err != nil {
			return fmt.Errorf("второе устройство: %w", err)
		}
		c2, err := openConn(d2, pids)
		if err != nil {
			return err
		}
		conns = append(conns, c2)
		extra["соединений"] = strconv.Itoa(len(conns))
		time.Sleep(phase)
		return nil
	})
	if err != nil {
		return err
	}

	// сигнализация: каждая пара раз в 5 с «устанавливает соединение» — запрос ключей и 6 пакетов
	// (offer, answer, 4 кандидата ICE) по ~1,5 КБ; параллельно панель открывается раз в 2 с
	err = measure(rep, "сигнализация + панель администратора", func(extra map[string]string) error {
		stop := make(chan struct{})
		var wg sync.WaitGroup
		var sent, failed atomic.Int64
		payload := base64.StdEncoding.EncodeToString(make([]byte, 1100))
		for i := range us {
			for j := range us {
				if i >= j {
					continue
				}
				wg.Add(1)
				go func(a *conn, bDev string, offset int) {
					defer wg.Done()
					time.Sleep(time.Duration(offset*137) * time.Millisecond)
					t := time.NewTicker(5 * time.Second)
					defer t.Stop()
					for {
						a.req(map[string]any{"t": "keys.claim", "devices": []string{bDev}})
						for k := 0; k < 6; k++ {
							if r := a.req(map[string]any{"t": "signal", "to": bDev, "data": payload}); r["t"] == "ok" {
								sent.Add(1)
							} else {
								failed.Add(1)
							}
						}
						select {
						case <-stop:
							return
						case <-t.C:
						}
					}
				}(conns[i], us[j].devs[0].id, i*len(us)+j)
			}
		}
		var adminHits, adminFail atomic.Int64
		if *adminLogin != "" {
			wg.Add(1)
			go func() {
				defer wg.Done()
				jar, _ := cookiejar.New(nil)
				ac := &http.Client{Jar: jar, Transport: httpc.Transport, Timeout: 10 * time.Second}
				resp, err := ac.PostForm(*serverURL+"/admin/login", url.Values{"login": {*adminLogin}, "password": {*adminPass}})
				if err == nil {
					resp.Body.Close()
				}
				t := time.NewTicker(2 * time.Second)
				defer t.Stop()
				pages := []string{"/admin/", "/admin/users", "/admin/connections"}
				for i := 0; ; i++ {
					r, err := ac.Get(*serverURL + pages[i%len(pages)])
					if err == nil {
						io.Copy(io.Discard, r.Body)
						r.Body.Close()
						if r.StatusCode == 200 {
							adminHits.Add(1)
						} else {
							adminFail.Add(1)
						}
					} else {
						adminFail.Add(1)
					}
					select {
					case <-stop:
						return
					case <-t.C:
					}
				}
			}()
		}
		time.Sleep(2 * phase)
		close(stop)
		wg.Wait()
		var received int64
		for _, c := range conns {
			received += c.signals.Load()
		}
		extra["отправлено"] = strconv.FormatInt(sent.Load(), 10)
		extra["доставлено"] = strconv.FormatInt(received, 10)
		extra["ошибок"] = strconv.FormatInt(failed.Load(), 10)
		extra["панель_ок"] = strconv.FormatInt(adminHits.Load(), 10)
		extra["панель_ошибок"] = strconv.FormatInt(adminFail.Load(), 10)
		if failed.Load() > 0 {
			return fmt.Errorf("ошибок сигнализации: %d", failed.Load())
		}
		if *adminLogin != "" && (adminHits.Load() == 0 || adminFail.Load() > 0) {
			return fmt.Errorf("панель: успешно %d, ошибок %d", adminHits.Load(), adminFail.Load())
		}
		return nil
	})
	if err != nil {
		return err
	}

	if *restartCmd != "" {
		err = measure(rep, "перезапуск сервера и восстановление", func(extra map[string]string) error {
			start := time.Now()
			if out, err := exec.Command("sh", "-c", *restartCmd).CombinedOutput(); err != nil {
				return fmt.Errorf("перезапуск: %v %s", err, out)
			}
			// ждём, пока все соединения переподключатся
			deadline := time.Now().Add(60 * time.Second)
			for time.Now().Before(deadline) {
				all := true
				for _, c := range conns {
					if c.reconnect.Load() == 0 || !c.online.Load() {
						all = false
					}
				}
				if all {
					extra["все_переподключились_за_с"] = fmt.Sprintf("%.1f", time.Since(start).Seconds())
					time.Sleep(phase / 2)
					// после перезапуска сигнализация снова работает
					if r := conns[0].req(map[string]any{"t": "signal", "to": us[1].devs[0].id, "data": "cGluZw"}); r["t"] != "ok" {
						return fmt.Errorf("сигнализация после перезапуска: %v", r)
					}
					return nil
				}
				time.Sleep(200 * time.Millisecond)
			}
			return errors.New("не все клиенты переподключились за 60 с")
		})
	}
	return err
}

// ---------- сценарий turn ----------

type turnInfo struct {
	addr, user, pass string
}

func getTURN() (*turnInfo, error) {
	u := newUser(fmt.Sprintf("turn%d", time.Now().UnixNano()%1000000))
	if err := u.register(); err != nil {
		return nil, err
	}
	c, err := openConn(u.devs[0], nil)
	if err != nil {
		return nil, err
	}
	defer c.close()
	r := c.req(map[string]any{"t": "turn.creds"})
	servers, _ := r["ice_servers"].([]any)
	for _, s := range servers {
		m := s.(map[string]any)
		if m["username"] == nil {
			continue
		}
		urls := m["urls"].([]any)
		u0 := urls[0].(string) // turn:host:port?transport=udp
		hp := strings.TrimPrefix(strings.SplitN(u0, "?", 2)[0], "turn:")
		return &turnInfo{addr: hp, user: m["username"].(string), pass: m["credential"].(string)}, nil
	}
	return nil, fmt.Errorf("сервер не выдал TURN: %v", r)
}

type relay struct {
	client *turn.Client
	conn   net.PacketConn
	pc     net.PacketConn
}

func newRelay(ti *turnInfo) (*relay, error) {
	pc, err := net.ListenPacket("udp4", "0.0.0.0:0")
	if err != nil {
		return nil, err
	}
	if u, ok := pc.(*net.UDPConn); ok {
		_ = u.SetReadBuffer(8 << 20)
		_ = u.SetWriteBuffer(8 << 20)
	}
	lf := logging.NewDefaultLoggerFactory()
	lf.DefaultLogLevel = logging.LogLevelError
	cl, err := turn.NewClient(&turn.ClientConfig{STUNServerAddr: ti.addr, TURNServerAddr: ti.addr, Conn: pc,
		Username: ti.user, Password: ti.pass, LoggerFactory: lf})
	if err != nil {
		pc.Close()
		return nil, err
	}
	if err := cl.Listen(); err != nil {
		cl.Close()
		pc.Close()
		return nil, err
	}
	rc, err := cl.Allocate()
	if err != nil {
		cl.Close()
		pc.Close()
		return nil, fmt.Errorf("выделение TURN: %w", err)
	}
	return &relay{client: cl, conn: rc, pc: pc}, nil
}

func (r *relay) close() {
	r.conn.Close()
	r.client.Close()
	r.pc.Close()
}

// pair — два клиента, каждый со своим выделением; пакеты идут A → TURN → TURN → B
// (худший случай: оба собеседника за TURN, сервер обрабатывает каждый пакет дважды).
func pair(ti *turnInfo) (*relay, *relay, error) {
	a, err := newRelay(ti)
	if err != nil {
		return nil, nil, err
	}
	b, err := newRelay(ti)
	if err != nil {
		a.close()
		return nil, nil, err
	}
	// разрешения: каждый пишет другому, чтобы TURN пропускал пакеты в обе стороны
	for i := 0; i < 3; i++ {
		_, _ = a.conn.WriteTo([]byte("hi"), b.conn.LocalAddr())
		_, _ = b.conn.WriteTo([]byte("hi"), a.conn.LocalAddr())
		time.Sleep(100 * time.Millisecond)
	}
	return a, b, nil
}

type flowStats struct {
	sent, recv, bytes atomic.Int64
	maxSeq            atomic.Int64
}

// receive считает пакеты с номерами (первые 8 байт), пока не закроют соединение.
func receive(c net.PacketConn, st *flowStats) {
	buf := make([]byte, 2048)
	for {
		n, _, err := c.ReadFrom(buf)
		if err != nil {
			return
		}
		if n < 8 {
			continue
		}
		st.recv.Add(1)
		st.bytes.Add(int64(n))
		seq := int64(binary.BigEndian.Uint64(buf[:8]))
		for {
			m := st.maxSeq.Load()
			if seq <= m || st.maxSeq.CompareAndSwap(m, seq) {
				break
			}
		}
	}
}

// send шлёт пакеты размера size с заданной скоростью (бит/с), пока не отправит total байт или не истечёт dur.
func send(c net.PacketConn, to net.Addr, size int, bps float64, total int64, dur time.Duration, st *flowStats) {
	pkt := make([]byte, size)
	start := time.Now()
	var sentBytes int64
	var seq uint64
	for {
		el := time.Since(start)
		if (dur > 0 && el >= dur) || (total > 0 && sentBytes >= total) {
			return
		}
		target := int64(bps / 8 * el.Seconds())
		for sentBytes < target && (total == 0 || sentBytes < total) {
			seq++
			binary.BigEndian.PutUint64(pkt, seq)
			if _, err := c.WriteTo(pkt, to); err != nil {
				time.Sleep(time.Millisecond)
				continue
			}
			sentBytes += int64(size)
			st.sent.Add(1)
		}
		time.Sleep(time.Millisecond)
	}
}

func lossPct(st *flowStats) float64 {
	s := st.sent.Load()
	if s == 0 {
		return 0
	}
	return float64(s-st.recv.Load()) / float64(s) * 100
}

func runTURN(rep *report) error {
	ti, err := getTURN()
	if err != nil {
		return err
	}
	fmt.Println("TURN:", ti.addr)
	phase := time.Duration(*phaseSec) * time.Second
	if err := measure(rep, "TURN: ожидание", func(map[string]string) error { time.Sleep(phase / 2); return nil }); err != nil {
		return err
	}

	// звонки: Opus 20 мс — 50 пакетов/с в каждую сторону, ~160 байт с заголовками SRTP
	err = measure(rep, fmt.Sprintf("TURN: %d аудиозвонка", *calls), func(extra map[string]string) error {
		var stats []*flowStats
		var relays []*relay
		var wg sync.WaitGroup
		for i := 0; i < *calls; i++ {
			a, b, err := pair(ti)
			if err != nil {
				return err
			}
			relays = append(relays, a, b)
			ab, ba := &flowStats{}, &flowStats{}
			stats = append(stats, ab, ba)
			go receive(b.conn, ab)
			go receive(a.conn, ba)
			wg.Add(2)
			go func() { defer wg.Done(); send(a.conn, b.conn.LocalAddr(), 160, 50*160*8, 0, phase, ab) }()
			go func() { defer wg.Done(); send(b.conn, a.conn.LocalAddr(), 160, 50*160*8, 0, phase, ba) }()
		}
		wg.Wait()
		time.Sleep(500 * time.Millisecond)
		var sent, recv int64
		for _, s := range stats {
			sent += s.sent.Load()
			recv += s.recv.Load()
		}
		for _, r := range relays {
			r.close()
		}
		time.Sleep(2 * time.Second) // TURN освобождает выделения
		extra["пакетов"] = strconv.FormatInt(sent, 10)
		extra["потери_%"] = fmt.Sprintf("%.2f", float64(sent-recv)/float64(max64(sent, 1))*100)
		return nil
	})
	if err != nil {
		return err
	}

	// ступени скорости — где начинаются потери при урезанном процессоре
	for _, sstr := range strings.Split(*steps, ",") {
		mbit, err := strconv.Atoi(strings.TrimSpace(sstr))
		if err != nil || mbit <= 0 {
			continue
		}
		err = measure(rep, fmt.Sprintf("TURN: поток %d Мбит/с", mbit), func(extra map[string]string) error {
			a, b, err := pair(ti)
			if err != nil {
				return err
			}
			defer time.Sleep(2 * time.Second) // TURN освобождает выделения (выполнится последним)
			defer a.close()
			defer b.close()
			st := &flowStats{}
			go receive(b.conn, st)
			start := time.Now()
			send(a.conn, b.conn.LocalAddr(), 1200, float64(mbit)*1e6, 0, phase/2, st)
			time.Sleep(500 * time.Millisecond)
			extra["получено_Мбит/с"] = fmt.Sprintf("%.1f", float64(st.bytes.Load())*8/time.Since(start).Seconds()/1e6)
			extra["потери_%"] = fmt.Sprintf("%.2f", lossPct(st))
			return nil
		})
		if err != nil {
			return err
		}
	}

	// «файл» 1 ГБ через TURN: память процесса не должна расти, на диск ничего не пишется
	return measure(rep, fmt.Sprintf("TURN: %d МБ со скоростью %d Мбит/с", *fileMB, *fileMbit), func(extra map[string]string) error {
		a, b, err := pair(ti)
		if err != nil {
			return err
		}
		defer a.close()
		defer b.close()
		st := &flowStats{}
		go receive(b.conn, st)
		start := time.Now()
		send(a.conn, b.conn.LocalAddr(), 1200, float64(*fileMbit)*1e6, int64(*fileMB)<<20, 0, st)
		time.Sleep(time.Second)
		el := time.Since(start).Seconds()
		extra["передано_МБ"] = fmt.Sprintf("%.0f", float64(st.bytes.Load())/(1<<20))
		extra["скорость_Мбит/с"] = fmt.Sprintf("%.1f", float64(st.bytes.Load())*8/el/1e6)
		extra["потери_%"] = fmt.Sprintf("%.2f", lossPct(st))
		return nil
	})
}

func max64(a, b int64) int64 {
	if a > b {
		return a
	}
	return b
}
