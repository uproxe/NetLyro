package server

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"net/http"
	"net/url"
	"strings"
	"time"

	"github.com/gorilla/websocket"
)

// Пределы протокола.
const (
	maxFrame      = 256 << 10 // наибольшее сообщение WebSocket
	maxSignalData = 96 << 10  // данные сигнализации в base64 (≈ 64 КБ)
	maxLinkData   = 32 << 10
	authTimeout   = 15 * time.Second
	writeTimeout  = 15 * time.Second
)

var upgrader = websocket.Upgrader{
	ReadBufferSize:  4096,
	WriteBufferSize: 4096,
	// Приложения не присылают заголовок Origin. Если он есть (браузер) — только тот же адрес:
	// так чужая веб-страница не сможет открыть соединение от имени пользователя.
	CheckOrigin: func(r *http.Request) bool {
		o := r.Header.Get("Origin")
		if o == "" {
			return true
		}
		u, err := url.Parse(o)
		return err == nil && strings.EqualFold(u.Host, r.Host)
	},
}

// inMsg — сообщение от клиента. Одна плоская структура на все типы: проще и быстрее разбирать.
type inMsg struct {
	T           string          `json:"t"`
	ID          json.RawMessage `json:"id,omitempty"`
	Token       string          `json:"token,omitempty"`
	Proto       int             `json:"proto,omitempty"`
	LinkID      string          `json:"link_id,omitempty"`
	Secret      string          `json:"secret,omitempty"`
	Seen        int             `json:"seen,omitempty"`
	To          string          `json:"to,omitempty"`
	Data        string          `json:"data,omitempty"`
	User        string          `json:"user,omitempty"`
	Login       string          `json:"login,omitempty"`
	Users       []string        `json:"users,omitempty"`
	Devices     []string        `json:"devices,omitempty"`
	OTKs        []OneTimeKey    `json:"otks,omitempty"`
	Fallback    *OneTimeKey     `json:"fallback,omitempty"`
	List        string          `json:"list,omitempty"`
	Sig         string          `json:"sig,omitempty"`
	AccountKey  string          `json:"account_key,omitempty"`
	BaseVersion int64           `json:"base_version,omitempty"`
	Blob        string          `json:"blob,omitempty"`
	Old         string          `json:"old,omitempty"`
	New         string          `json:"new,omitempty"`
}

// Коды ошибок протокола (клиент показывает понятный текст по коду).
const (
	ErrCodeBadRequest     = "bad_request"
	ErrCodeUnauthorized   = "unauthorized"
	ErrCodeForbidden      = "forbidden"
	ErrCodeNotFound       = "not_found"
	ErrCodeOffline        = "offline"
	ErrCodeRateLimited    = "rate_limited"
	ErrCodeConflict       = "conflict"
	ErrCodeLimit          = "limit"
	ErrCodePasswordChange = "password_change_required"
	ErrCodeProto          = "unsupported_protocol"
	ErrCodeInternal       = "internal"
)

func (c *Client) reply(id json.RawMessage, fields map[string]any) {
	if fields == nil {
		fields = map[string]any{}
	}
	fields["t"] = "ok"
	if len(id) > 0 {
		fields["id"] = id
	}
	c.sendJSON(fields)
}

func (c *Client) fail(id json.RawMessage, code, msg string) {
	m := map[string]any{"t": "err", "code": code, "msg": msg}
	if len(id) > 0 {
		m["id"] = id
	}
	c.sendJSON(m)
}

// handleWS — точка входа WebSocket: /api/v1/ws.
func (s *Server) handleWS(w http.ResponseWriter, r *http.Request) {
	ip := clientIP(r)
	if !s.limAPI.Allow("ws:" + ip) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много подключений, попробуйте позже")
		return
	}
	if !s.hub.acquire(ip) {
		writeErr(w, http.StatusServiceUnavailable, ErrCodeLimit, "слишком много подключений")
		return
	}
	conn, err := upgrader.Upgrade(w, r, nil)
	if err != nil {
		s.hub.release(ip)
		return
	}
	c := &Client{
		srv:     s,
		conn:    conn,
		send:    make(chan []byte, sendBuffer),
		done:    make(chan struct{}),
		ip:      ip,
		since:   time.Now(),
		rate:    NewLimiter(30, time.Second, 60),
		sigRate: NewLimiter(50, time.Second, 100),
	}
	conn.SetReadLimit(maxFrame)
	go c.writePump()
	c.readLoop()
	c.close()
	s.hub.unregister(c)
	s.hub.release(ip)
}

func (c *Client) writePump() {
	ping := time.Duration(c.srv.Config().WSPingSeconds) * time.Second
	t := time.NewTicker(ping)
	defer t.Stop()
	for {
		select {
		case <-c.done:
			return
		case b := <-c.send:
			_ = c.conn.SetWriteDeadline(time.Now().Add(writeTimeout))
			if err := c.conn.WriteMessage(websocket.TextMessage, b); err != nil {
				c.close()
				return
			}
		case <-t.C:
			if err := c.conn.WriteControl(websocket.PingMessage, nil, time.Now().Add(writeTimeout)); err != nil {
				c.close()
				return
			}
		}
	}
}

func (c *Client) readLoop() {
	s := c.srv
	ping := time.Duration(s.Config().WSPingSeconds) * time.Second
	idle := 2*ping + time.Minute // клиент молчит дольше — соединение считается оборванным
	_ = c.conn.SetReadDeadline(time.Now().Add(authTimeout))
	c.conn.SetPongHandler(func(string) error { return c.conn.SetReadDeadline(time.Now().Add(idle)) })
	c.conn.SetPingHandler(func(data string) error {
		_ = c.conn.SetReadDeadline(time.Now().Add(idle))
		return c.conn.WriteControl(websocket.PongMessage, []byte(data), time.Now().Add(writeTimeout))
	})
	first := true
	for {
		typ, data, err := c.conn.ReadMessage()
		if err != nil {
			return
		}
		if typ != websocket.TextMessage {
			continue
		}
		var m inMsg
		if err := json.Unmarshal(data, &m); err != nil || m.T == "" {
			c.fail(nil, ErrCodeBadRequest, "неверное сообщение")
			continue
		}
		if first {
			first = false
			if !c.authenticate(&m) {
				time.Sleep(200 * time.Millisecond) // дать ошибке уйти
				return
			}
			_ = c.conn.SetReadDeadline(time.Now().Add(idle))
			continue
		}
		_ = c.conn.SetReadDeadline(time.Now().Add(idle))
		if !c.rate.Allow("") {
			c.fail(m.ID, ErrCodeRateLimited, "слишком много запросов")
			continue
		}
		c.dispatch(&m)
	}
}

// authenticate — первое сообщение: вход устройства по токену или новое устройство по запросу.
func (c *Client) authenticate(m *inMsg) bool {
	s := c.srv
	if m.Proto != 0 && m.Proto != ProtoVersion {
		c.fail(m.ID, ErrCodeProto, "версия приложения не подходит к серверу — обновите приложение или сервер")
		return false
	}
	switch m.T {
	case "auth":
		if m.Token == "" || len(m.Token) > 100 {
			c.fail(m.ID, ErrCodeUnauthorized, "нужен вход")
			return false
		}
		th := TokenHash(m.Token)
		dev, u, err := s.store.SessionDevice(th)
		if err != nil {
			c.fail(m.ID, ErrCodeUnauthorized, "сеанс завершён, войдите снова")
			return false
		}
		if u.Blocked {
			c.fail(m.ID, ErrCodeForbidden, "аккаунт заблокирован администратором")
			return false
		}
		c.userID, c.login, c.publicID = u.ID, u.Login, u.PublicID
		c.deviceID, c.devName, c.platform, c.tokenHash = dev.ID, dev.Name, dev.Platform, th
		c.mustChange = u.PassMustChange
		s.store.TouchDevice(dev.ID)
		s.hub.register(c)
		c.reply(m.ID, map[string]any{
			"user":                 map[string]any{"id": u.PublicID, "login": u.Login},
			"device_id":            dev.ID,
			"must_change_password": u.PassMustChange,
			"proto":                ProtoVersion,
			"server_time":          time.Now().Unix(),
			"otk_count":            s.store.CountOneTimeKeys(dev.ID),
		})
		for _, l := range s.hub.pendingLinksFor(u.ID) {
			c.sendJSON(linkRequestMsg(l))
		}
		return true
	case "link.auth":
		// seen — сколько сообщений доверенного устройства новое уже получило (при переподключении).
		l, old, backlog, done := s.hub.attachLink(c, m.LinkID, m.Secret, m.Seen)
		if l == nil {
			c.fail(m.ID, ErrCodeUnauthorized, "запрос на добавление устройства не найден или истёк")
			return false
		}
		if old != nil && old != c {
			old.kick("replaced")
		}
		c.reply(m.ID, map[string]any{"link_id": l.ID})
		for _, b := range backlog {
			c.sendJSON(b)
		}
		if done {
			c.kick("link_done")
		}
		return true
	}
	c.fail(m.ID, ErrCodeUnauthorized, "нужен вход")
	return false
}

func (c *Client) dispatch(m *inMsg) {
	c.mu.Lock()
	link, mustChange := c.link, c.mustChange
	c.mu.Unlock()
	if !c.authed() { // новое устройство в режиме сопряжения
		switch m.T {
		case "ping":
			c.reply(m.ID, nil)
		case "link.relay":
			c.linkRelayFromNew(m, link)
		case "link.cancel":
			c.linkCancel(m, link)
		default:
			c.fail(m.ID, ErrCodeForbidden, "устройство ещё не подтверждено")
		}
		return
	}
	if mustChange && m.T != "password.change" && m.T != "ping" {
		c.fail(m.ID, ErrCodePasswordChange, "смените временный пароль")
		return
	}
	switch m.T {
	case "ping":
		c.reply(m.ID, nil)
	case "keys.upload":
		c.keysUpload(m)
	case "keys.count":
		c.reply(m.ID, map[string]any{"count": c.srv.store.CountOneTimeKeys(c.deviceID)})
	case "keys.claim":
		c.keysClaim(m)
	case "user.get":
		c.userGet(m)
	case "presence.sub":
		c.presenceSub(m)
	case "signal":
		c.signal(m)
	case "turn.creds":
		c.reply(m.ID, c.srv.turnCredentials(c.userID))
	case "devices.list":
		c.devicesList(m)
	case "devices.set_list":
		c.devicesSetList(m)
	case "account.rotate":
		c.accountRotate(m)
	case "state.get":
		c.stateGet(m)
	case "state.put":
		c.statePut(m)
	case "sessions.end_others":
		c.endOtherSessions(m)
	case "password.change":
		c.passwordChange(m)
	case "link.relay":
		c.linkRelayFromTrusted(m)
	case "link.sync":
		c.linkSync(m)
	case "link.approve":
		c.linkApprove(m)
	case "link.reject":
		c.linkReject(m)
	default:
		c.fail(m.ID, ErrCodeBadRequest, "неизвестный запрос")
	}
}

// ---------- ключи ----------

func (c *Client) keysUpload(m *inMsg) {
	if len(m.OTKs) > MaxOneTimeKeys {
		c.fail(m.ID, ErrCodeBadRequest, "слишком много ключей")
		return
	}
	for _, k := range m.OTKs {
		if !validKeyID(k.ID) || checkCurveKey(k.Key) != nil {
			c.fail(m.ID, ErrCodeBadRequest, "неверный одноразовый ключ")
			return
		}
	}
	if m.Fallback != nil && (!validKeyID(m.Fallback.ID) || checkCurveKey(m.Fallback.Key) != nil) {
		c.fail(m.ID, ErrCodeBadRequest, "неверный резервный ключ")
		return
	}
	n, err := c.srv.store.AddOneTimeKeys(c.deviceID, m.OTKs, m.Fallback)
	if err != nil {
		c.srv.log.Error("сохранение ключей", "err", err)
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	c.reply(m.ID, map[string]any{"count": n})
}

func validKeyID(id string) bool {
	if id == "" || len(id) > 64 {
		return false
	}
	for _, r := range id {
		if !((r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '-' || r == '_' || r == '+' || r == '/' || r == '=') {
			return false
		}
	}
	return true
}

func (c *Client) keysClaim(m *inMsg) {
	if len(m.Devices) == 0 || len(m.Devices) > MaxDevicesPerUser {
		c.fail(m.ID, ErrCodeBadRequest, "укажите устройства")
		return
	}
	if !c.srv.limAPI.Allow("claim:" + c.deviceID) {
		c.fail(m.ID, ErrCodeRateLimited, "слишком много запросов ключей")
		return
	}
	keys := map[string]any{}
	for _, id := range m.Devices {
		k, err := c.srv.store.ClaimKey(id)
		if err != nil {
			continue // у устройства нет ключей — клиент увидит, что его нет в ответе
		}
		keys[id] = k
	}
	c.reply(m.ID, map[string]any{"keys": keys})
}

// ---------- пользователи и статус ----------

func (c *Client) findUser(m *inMsg) (*User, error) {
	st := c.srv.store
	if m.User != "" {
		return st.UserByPublicID(NormalizePublicID(m.User))
	}
	if m.Login != "" {
		return st.UserByLogin(NormalizeLogin(m.Login))
	}
	return nil, ErrNotFound
}

// userInfo — открытые данные пользователя: ключ аккаунта, подписанный список устройств,
// имена устройств, кто сейчас в сети.
func (s *Server) userInfo(u *User) map[string]any {
	info := map[string]any{"id": u.PublicID, "login": u.Login, "account_key": u.AccountKey, "online": s.hub.onlineDevices(u.ID)}
	if dl, err := s.store.DeviceList(u.ID); err == nil {
		info["list"] = base64.StdEncoding.EncodeToString(dl.List)
		info["sig"] = dl.Sig
		info["list_version"] = dl.Version
	}
	devs, _ := s.store.DevicesOf(u.ID)
	out := make([]map[string]any, 0, len(devs))
	for _, d := range devs {
		out = append(out, map[string]any{"id": d.ID, "name": d.Name, "platform": d.Platform})
	}
	info["devices"] = out
	return info
}

func (c *Client) userGet(m *inMsg) {
	if !c.srv.limAPI.Allow("lookup:" + c.deviceID) {
		c.fail(m.ID, ErrCodeRateLimited, "слишком много запросов")
		return
	}
	u, err := c.findUser(m)
	if err != nil || u.Blocked {
		c.fail(m.ID, ErrCodeNotFound, "пользователь не найден")
		return
	}
	c.reply(m.ID, map[string]any{"user": c.srv.userInfo(u)})
}

func (c *Client) presenceSub(m *inMsg) {
	if len(m.Users) > maxWatch {
		c.fail(m.ID, ErrCodeLimit, "слишком много контактов в подписке")
		return
	}
	watch := map[int64]string{}
	online := map[string]any{}
	for _, raw := range m.Users {
		u, err := c.srv.store.UserByPublicID(NormalizePublicID(raw))
		if err != nil {
			continue
		}
		watch[u.ID] = u.PublicID
		online[u.PublicID] = c.srv.hub.onlineDevices(u.ID)
	}
	c.srv.hub.watch(c, watch)
	c.reply(m.ID, map[string]any{"online": online})
}

// ---------- сигнализация ----------

// signal пересылает зашифрованный Olm пакет конкретному подключённому устройству.
// Сервер ничего не сохраняет и не может прочитать содержимое.
func (c *Client) signal(m *inMsg) {
	if !c.sigRate.Allow("") {
		c.fail(m.ID, ErrCodeRateLimited, "слишком много сообщений сигнализации")
		return
	}
	if m.To == "" || m.Data == "" || len(m.Data) > maxSignalData {
		c.fail(m.ID, ErrCodeBadRequest, "неверная сигнализация")
		return
	}
	target := c.srv.hub.device(m.To)
	if target == nil {
		c.fail(m.ID, ErrCodeOffline, "устройство не в сети")
		return
	}
	target.sendJSON(map[string]any{"t": "signal", "from": c.publicID, "from_device": c.deviceID, "data": m.Data})
	c.srv.signals.Add(1)
	c.reply(m.ID, nil)
}

// ---------- устройства ----------

func (c *Client) devicesList(m *inMsg) {
	s := c.srv
	devs, err := s.store.DevicesOf(c.userID)
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	online := map[string]bool{}
	for _, id := range s.hub.onlineDevices(c.userID) {
		online[id] = true
	}
	out := make([]map[string]any, 0, len(devs))
	for _, d := range devs {
		out = append(out, map[string]any{"id": d.ID, "name": d.Name, "platform": d.Platform, "curve": d.Curve, "ed": d.Ed,
			"created_at": d.CreatedAt, "last_seen": d.LastSeen, "online": online[d.ID], "current": d.ID == c.deviceID})
	}
	resp := map[string]any{"devices": out}
	if dl, err := s.store.DeviceList(c.userID); err == nil {
		resp["list"] = base64.StdEncoding.EncodeToString(dl.List)
		resp["sig"] = dl.Sig
		resp["list_version"] = dl.Version
	}
	c.reply(m.ID, resp)
}

// devicesSetList — новый подписанный список без отозванных устройств.
func (c *Client) devicesSetList(m *inMsg) {
	s := c.srv
	u, err := s.store.UserByID(c.userID)
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	dl, raw, err := ParseDeviceList(m.List, m.Sig, u.AccountKey, u.Login)
	if err != nil {
		c.fail(m.ID, ErrCodeBadRequest, err.Error())
		return
	}
	removed, err := s.store.ApplyDeviceList(u.ID, dl, raw, m.Sig, nil, "")
	if err != nil {
		c.failStore(m.ID, err)
		return
	}
	c.reply(m.ID, map[string]any{"removed": removed, "list_version": dl.Version})
	s.afterDevicesChanged(u, removed)
}

// afterDevicesChanged разрывает соединения удалённых устройств и сообщает об изменении.
func (s *Server) afterDevicesChanged(u *User, removed []string) {
	for _, id := range removed {
		s.hub.kickDevice(id, "revoked")
	}
	s.hub.notifyDevicesChanged(u.ID, u.PublicID)
	s.hub.notifyPresence(u.ID)
}

// accountRotate — новый ключ аккаунта (например, после кражи разблокированного устройства).
// Набор устройств не меняется: только переподписывается новым ключом.
func (c *Client) accountRotate(m *inMsg) {
	s := c.srv
	if err := ValidAccountKey(m.AccountKey); err != nil {
		c.fail(m.ID, ErrCodeBadRequest, "неверный ключ аккаунта")
		return
	}
	u, err := s.store.UserByID(c.userID)
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	dl, raw, err := ParseDeviceList(m.List, m.Sig, m.AccountKey, u.Login)
	if err != nil {
		c.fail(m.ID, ErrCodeBadRequest, err.Error())
		return
	}
	devs, _ := s.store.DevicesOf(u.ID)
	if len(devs) != len(dl.Devices) {
		c.fail(m.ID, ErrCodeBadRequest, "при смене ключа список устройств должен остаться прежним")
		return
	}
	if _, err := s.store.ApplyDeviceList(u.ID, dl, raw, m.Sig, nil, m.AccountKey); err != nil {
		c.failStore(m.ID, err)
		return
	}
	c.reply(m.ID, map[string]any{"list_version": dl.Version})
	s.afterDevicesChanged(u, nil)
}

func (c *Client) failStore(id json.RawMessage, err error) {
	switch {
	case errors.Is(err, ErrListVersion), errors.Is(err, ErrVersionConflict):
		c.fail(id, ErrCodeConflict, err.Error())
	case errors.Is(err, ErrListDevices), errors.Is(err, ErrDeviceIDTaken):
		c.fail(id, ErrCodeBadRequest, err.Error())
	case errors.Is(err, ErrDeviceLimit), errors.Is(err, ErrUserLimit):
		c.fail(id, ErrCodeLimit, err.Error())
	case errors.Is(err, ErrNotFound):
		c.fail(id, ErrCodeNotFound, err.Error())
	default:
		c.srv.log.Error("ошибка базы", "err", err)
		c.fail(id, ErrCodeInternal, "ошибка сервера")
	}
}

// ---------- зашифрованное состояние аккаунта ----------

func (c *Client) stateGet(m *inMsg) {
	v, blob, err := c.srv.store.AccountState(c.userID)
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	c.reply(m.ID, map[string]any{"version": v, "blob": base64.StdEncoding.EncodeToString(blob)})
}

func (c *Client) statePut(m *inMsg) {
	blob, err := decodeB64(m.Blob)
	if err != nil || len(blob) == 0 || len(blob) > MaxAccountStateBytes {
		c.fail(m.ID, ErrCodeBadRequest, "неверное состояние (не больше 64 КБ)")
		return
	}
	v, err := c.srv.store.PutAccountState(c.userID, m.BaseVersion, blob)
	if errors.Is(err, ErrVersionConflict) {
		c.sendJSON(map[string]any{"t": "err", "id": m.ID, "code": ErrCodeConflict, "msg": err.Error(), "version": v})
		return
	}
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	c.reply(m.ID, map[string]any{"version": v})
	c.srv.hub.sendToUser(c.userID, map[string]any{"t": "state.changed", "version": v}, c.deviceID)
}

// ---------- сеансы и пароль ----------

func (c *Client) endOtherSessions(m *inMsg) {
	if err := c.srv.store.DeleteSessionsOfUser(c.userID, c.tokenHash); err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	c.srv.hub.kickUser(c.userID, "session_ended", c.deviceID)
	c.reply(m.ID, nil)
}

func (c *Client) passwordChange(m *inMsg) {
	s := c.srv
	key := "pw:" + c.login
	if s.lockLogin.Locked(key) {
		c.fail(m.ID, ErrCodeRateLimited, "слишком много неудачных попыток, подождите 15 минут")
		return
	}
	if err := ValidatePassword(m.New); err != nil {
		c.fail(m.ID, ErrCodeBadRequest, err.Error())
		return
	}
	u, err := s.store.UserByID(c.userID)
	if err != nil || !CheckPassword(m.Old, u.PassHash) {
		s.lockLogin.Fail(key)
		c.fail(m.ID, ErrCodeForbidden, "неверный текущий пароль")
		return
	}
	h, err := HashPassword(m.New)
	if err == nil {
		err = s.store.SetPassword(u.ID, h, false)
	}
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	s.lockLogin.Success(key)
	for _, x := range s.hub.userClients(u.ID) {
		x.mu.Lock()
		x.mustChange = false
		x.mu.Unlock()
	}
	c.reply(m.ID, nil)
}

// ---------- добавление устройства ----------

// linkRelayFromNew — сообщение сопряжения от нового устройства доверенному. Если доверенное
// устройство не на связи, оно получит сообщение, когда вернётся (link.sync).
func (c *Client) linkRelayFromNew(m *inMsg, l *Link) {
	if l == nil || len(m.Data) == 0 || len(m.Data) > maxLinkData {
		c.fail(m.ID, ErrCodeBadRequest, "неверное сообщение")
		return
	}
	targets, msg, err := c.srv.hub.relayToTrusted(l, m.Data)
	if err != nil {
		c.failLink(m.ID, err)
		return
	}
	for _, t := range targets {
		t.sendJSON(msg)
	}
	c.reply(m.ID, nil)
}

// failLink — ошибка пересылки сопряжения: запроса уже нет или он занят другим устройством.
func (c *Client) failLink(id json.RawMessage, err error) {
	if errors.Is(err, errLinkGone) {
		c.fail(id, ErrCodeNotFound, err.Error())
		return
	}
	c.fail(id, ErrCodeConflict, err.Error())
}

// linkCancel — новое устройство отменило привязку: запрос удаляется сразу.
func (c *Client) linkCancel(m *inMsg, l *Link) {
	if l != nil {
		if _, ok := c.srv.hub.removeLink(l); ok {
			c.srv.hub.sendToUser(l.UserID, map[string]any{"t": "link.cancelled", "link_id": l.ID}, "")
		}
	}
	c.reply(m.ID, nil)
	c.kick("link_cancelled")
}

// linkRelayFromTrusted — сообщение сопряжения от доверенного устройства новому. Если новое
// устройство ненадолго отключилось, оно получит сообщение, когда подключится снова.
func (c *Client) linkRelayFromTrusted(m *inMsg) {
	l := c.srv.hub.getLink(m.LinkID, c.userID)
	if l == nil {
		c.fail(m.ID, ErrCodeNotFound, "запрос не найден или истёк")
		return
	}
	if len(m.Data) == 0 || len(m.Data) > maxLinkData {
		c.fail(m.ID, ErrCodeBadRequest, "неверное сообщение")
		return
	}
	conn, msg, err := c.srv.hub.relayToNew(l, c.deviceID, m.Data)
	if err != nil {
		c.failLink(m.ID, err)
		return
	}
	if conn != nil && msg != nil {
		conn.sendJSON(msg)
	}
	c.reply(m.ID, nil)
}

// linkSync — доверенное устройство переподключилось посреди сопряжения: дослать сообщения нового
// устройства после seen-го.
func (c *Client) linkSync(m *inMsg) {
	l := c.srv.hub.getLink(m.LinkID, c.userID)
	if l == nil {
		c.fail(m.ID, ErrCodeNotFound, "запрос не найден или истёк")
		return
	}
	backlog := c.srv.hub.linkBacklog(l, c.deviceID, m.Seen)
	c.reply(m.ID, map[string]any{"count": len(backlog)})
	for _, b := range backlog {
		c.sendJSON(b)
	}
}

// linkApprove — доверенное устройство подтверждает новое: присылает подписанный список,
// в котором оно уже есть. Новое устройство получает токен сеанса.
func (c *Client) linkApprove(m *inMsg) {
	s := c.srv
	l := s.hub.getLink(m.LinkID, c.userID)
	if l == nil {
		c.fail(m.ID, ErrCodeNotFound, "запрос не найден или истёк")
		return
	}
	u, err := s.store.UserByID(c.userID)
	if err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	dl, raw, err := ParseDeviceList(m.List, m.Sig, u.AccountKey, u.Login)
	if err != nil {
		c.fail(m.ID, ErrCodeBadRequest, err.Error())
		return
	}
	removed, err := s.store.ApplyDeviceList(u.ID, dl, raw, m.Sig, &l.Device, "")
	if err != nil {
		c.failStore(m.ID, err)
		return
	}
	token, th := NewToken()
	if err := s.store.CreateSession(th, l.Device.ID); err != nil {
		c.fail(m.ID, ErrCodeInternal, "ошибка сервера")
		return
	}
	// Новое устройство могло ненадолго отключиться: тогда одобрение ждёт его в запросе.
	approved := map[string]any{"t": "link.approved", "token": token, "device_id": l.Device.ID,
		"user": map[string]any{"id": u.PublicID, "login": u.Login}}
	if conn, ok := s.hub.approveLink(l, approved); ok && conn != nil {
		conn.sendJSON(approved)
		conn.kick("link_done")
	}
	c.reply(m.ID, map[string]any{"list_version": dl.Version})
	s.hub.sendToUser(u.ID, map[string]any{"t": "link.cancelled", "link_id": l.ID}, c.deviceID)
	s.afterDevicesChanged(u, removed)
}

func (c *Client) linkReject(m *inMsg) {
	l := c.srv.hub.getLink(m.LinkID, c.userID)
	if l == nil {
		c.fail(m.ID, ErrCodeNotFound, "запрос не найден или истёк")
		return
	}
	if conn, ok := c.srv.hub.removeLink(l); ok {
		if conn != nil {
			conn.sendJSON(map[string]any{"t": "link.rejected"})
			conn.kick("link_rejected")
		}
		c.srv.hub.sendToUser(c.userID, map[string]any{"t": "link.cancelled", "link_id": l.ID}, c.deviceID)
	}
	c.reply(m.ID, nil)
}
