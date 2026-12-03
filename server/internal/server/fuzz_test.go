package server

import (
	"bytes"
	"crypto/ed25519"
	"crypto/tls"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// Фаззинг: всё, что приходит на сервер от клиента, — произвольные байты. Ни одно сообщение не должно
// ронять сервер (паника в обработчике видна в журнале net/http — см. newEnv) и мешать другим.
//
// Запуск: go test ./internal/server -run '^$' -fuzz FuzzWSMessages -fuzztime 3m

// FuzzDeviceList — подписанный список устройств: подпись верная, содержимое — любое.
func FuzzDeviceList(f *testing.F) {
	u := newUser("fuzz")
	d := newDev()
	raw, _ := json.Marshal(DeviceList{V: 1, User: "fuzz", Version: 1, Devices: []ListedDevice{{ID: d.id, Curve: d.curve, Ed: d.ed}}})
	f.Add(raw, "fuzz")
	f.Add([]byte(`{"v":1,"user":"fuzz","version":9223372036854775807,"devices":[{"id":"","curve":"","ed":""}]}`), "fuzz")
	f.Add([]byte(`{"v":1,"devices":null}`), "")
	f.Fuzz(func(t *testing.T, raw []byte, login string) {
		listB64 := base64.StdEncoding.EncodeToString(raw)
		sig := base64.StdEncoding.EncodeToString(ed25519.Sign(u.acct, raw))
		dl, got, err := ParseDeviceList(listB64, sig, u.acctPub, login)
		if err == nil && (dl == nil || !bytes.Equal(got, raw) || len(dl.Devices) == 0 || dl.User != login) {
			t.Fatalf("принят неверный список: %v", dl)
		}
		// чужая подпись не принимается никогда
		if _, _, err := ParseDeviceList(listB64, base64.StdEncoding.EncodeToString(make([]byte, 64)), u.acctPub, login); err == nil {
			t.Fatal("принят список без подписи")
		}
	})
}

// fuzzWS — общий для всех входов фаззинга сервер и пул действующих устройств (в каждом процессе
// фаззинга свой). Вход может отозвать устройство или сменить пароль — тогда регистрируется новое.
type fuzzWS struct {
	e    *env
	mu   sync.Mutex
	devs []*tDev
	n    int
}

func (fw *fuzzWS) device(t *testing.T) *tDev {
	fw.mu.Lock()
	defer fw.mu.Unlock()
	if len(fw.devs) == 0 {
		fw.n++
		u := newUser(fmt.Sprintf("fz%d", fw.n))
		ce := *fw.e // внутри цели фаззинга ошибки — через t, не через f
		ce.t = t
		if st, m := ce.register(u, ""); st != 200 {
			t.Fatalf("регистрация для фаззинга: %d %v", st, m)
		}
		fw.devs = append(fw.devs, u.devs[0])
	}
	return fw.devs[0]
}

func (fw *fuzzWS) drop(d *tDev) {
	fw.mu.Lock()
	defer fw.mu.Unlock()
	if len(fw.devs) > 0 && fw.devs[0] == d {
		fw.devs = fw.devs[1:]
	}
}

// FuzzWSMessages — последовательность сообщений WebSocket (через перевод строки) от вошедшего
// устройства (или без входа — если первый байт нечётный). После них сервер отвечает на ping на
// новом соединении, а в журнале net/http нет паники.
func FuzzWSMessages(f *testing.F) {
	e := newEnv(f, RegOpen)
	fw := &fuzzWS{e: e}
	other := newUser("fuzzpeer")
	e.mustRegister(other)
	seeds := []string{
		`{"t":"ping","id":1}`,
		`{"t":"presence.sub","id":2,"users":["` + other.pid + `"]}`,
		`{"t":"keys.claim","id":3,"devices":["` + other.devs[0].id + `"]}`,
		`{"t":"keys.upload","id":4,"otks":[{"id":"a","key":"AAAA"}],"fallback":{"id":"b","key":"BBBB"}}`,
		`{"t":"signal","id":5,"to":"` + other.devs[0].id + `","data":"aGVsbG8"}`,
		`{"t":"devices.list","id":6}`,
		`{"t":"user.lookup","id":7,"login":"fuzzpeer"}`,
		`{"t":"link.relay","id":8,"link_id":"x","data":"eA"}`,
		`{"t":"link.approve","id":9,"link_id":"x","list":"e30","sig":"AA"}`,
		`{"t":"devices.revoke","id":10,"device":"zz","list":"e30","sig":"AA"}`,
		`{"t":"account.state","id":11}`,
		`{"t":"auth","id":1,"token":"` + strings.Repeat("A", 43) + `","proto":1}`,
		`{"t":"link.auth","id":1,"link_id":"abc","secret":"def"}`,
		`{"t":"signal","id":12,"to":"","data":""}` + "\n" + `{"t":"x"}` + "\n" + `[]` + "\n" + `{"t":1}`,
	}
	for i, s := range seeds {
		f.Add(byte(i*2), s)
	}
	f.Add(byte(1), `{"t":"auth","id":1,"token":"","proto":99}`)
	var iter atomic.Int64
	f.Fuzz(func(t *testing.T, mode byte, input string) {
		lines := strings.Split(input, "\n")
		if len(input) > 64<<10 || len(lines) > 64 {
			return
		}
		w, err := e.dialRaw()
		if err != nil {
			t.Fatalf("подключение: %v", err)
		}
		defer w.Close()
		authed := false
		if mode%2 == 0 {
			d := fw.device(t)
			if r := wsReq(w, map[string]any{"t": "auth", "token": d.token, "proto": 1}); r["t"] != "ok" {
				fw.drop(d) // устройство отозвано или сеанс завершён предыдущим входом
				return
			}
			authed = true
		}
		typ := websocket.TextMessage
		if mode&4 != 0 {
			typ = websocket.BinaryMessage
		}
		for _, line := range lines {
			_ = w.SetWriteDeadline(time.Now().Add(2 * time.Second))
			if w.WriteMessage(typ, []byte(line)) != nil {
				break
			}
		}
		// вошедшее устройство после любых сообщений получает ответ на ping (или сервер закрыл соединение
		// — например, за переполнение очереди ответов); главное — сервер не упал
		if authed {
			_ = w.SetWriteDeadline(time.Now().Add(2 * time.Second))
			r := wsReqID(w, map[string]any{"t": "ping", "id": 424242})
			if r["t"] != "ok" && r["t"] != "closed" && r["code"] != ErrCodeRateLimited {
				t.Fatalf("на ping после %q: %v", input, r)
			}
		}
		if s := e.httpLog.String(); strings.Contains(s, "panic") {
			t.Fatalf("паника на входе %q: %s", input, s)
		}
		// время от времени — сервер принимает новые соединения и отвечает
		if iter.Add(1)%25 == 0 {
			w2, err := e.dialRaw()
			if err != nil {
				t.Fatalf("сервер не принимает соединения после входа %q: %v", input, err)
			}
			defer w2.Close()
			if r := wsReq(w2, map[string]any{"t": "ping", "id": 1}); r["t"] != "err" || r["code"] != ErrCodeUnauthorized {
				t.Fatalf("сервер не отвечает после входа %q: %v", input, r)
			}
		}
	})
}

// dialRaw — WebSocket без обёртки tWS (без t.Fatal внутри и без фоновой горутины чтения).
// Сервер освобождает место соединения не сразу (после неудачного входа — через 200 мс), а с одного адреса
// их не больше 30, поэтому при отказе — несколько повторов.
func (e *env) dialRaw() (*websocket.Conn, error) {
	d := websocket.Dialer{TLSClientConfig: &tls.Config{InsecureSkipVerify: true}, HandshakeTimeout: 5 * time.Second}
	var err error
	for range 50 {
		var c *websocket.Conn
		if c, _, err = d.Dial("wss://"+strings.TrimPrefix(e.ts.URL, "https://")+"/api/v1/ws", nil); err == nil {
			return c, nil
		}
		time.Sleep(50 * time.Millisecond)
	}
	return nil, err
}

// wsReqID — как wsReq, но ошибки без id (ответы на испорченные сообщения перед этим) пропускает.
func wsReqID(w *websocket.Conn, m map[string]any) map[string]any {
	b, _ := json.Marshal(m)
	if w.WriteMessage(websocket.TextMessage, b) != nil {
		return map[string]any{"t": "closed"}
	}
	_ = w.SetReadDeadline(time.Now().Add(3 * time.Second))
	for {
		_, data, err := w.ReadMessage()
		if err != nil {
			return map[string]any{"t": "closed"}
		}
		var r map[string]any
		if json.Unmarshal(data, &r) == nil {
			if v, ok := r["id"].(float64); ok && v == float64(m["id"].(int)) && (r["t"] == "ok" || r["t"] == "err") {
				return r
			}
		}
	}
}

// wsReq отправляет запрос и ждёт ответ с тем же id (или ошибку без id) до 3 с.
func wsReq(w *websocket.Conn, m map[string]any) map[string]any {
	id, _ := m["id"].(int)
	if _, ok := m["id"]; !ok {
		id = 1
		m["id"] = id
	}
	b, _ := json.Marshal(m)
	if w.WriteMessage(websocket.TextMessage, b) != nil {
		return map[string]any{"t": "closed"}
	}
	_ = w.SetReadDeadline(time.Now().Add(3 * time.Second))
	for {
		_, data, err := w.ReadMessage()
		if err != nil {
			return map[string]any{"t": "closed"}
		}
		var r map[string]any
		if json.Unmarshal(data, &r) != nil {
			continue
		}
		if v, ok := r["id"].(float64); ok && int(v) == id && (r["t"] == "ok" || r["t"] == "err") {
			return r
		}
		if _, ok := r["id"]; !ok && r["t"] == "err" {
			return r
		}
	}
}
