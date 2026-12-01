package server

import (
	"context"
	"crypto/subtle"
	"encoding/json"
	"sort"
	"sync"
	"time"

	"github.com/gorilla/websocket"
)

// Пределы соединений.
const (
	maxConns        = 500 // всего соединений WebSocket
	maxConnsPerIP   = 30
	maxWatch        = 100 // на сколько пользователей можно подписаться на статус
	sendBuffer      = 64  // сообщений в очереди на отправку одному клиенту
	linkTTL         = 10 * time.Minute
	maxPendingLinks = 20
)

// Client — одно соединение WebSocket (одно устройство или новое устройство в режиме сопряжения).
type Client struct {
	srv       *Server
	conn      *websocket.Conn
	send      chan []byte
	done      chan struct{}
	closeOnce sync.Once
	ip        string
	since     time.Time
	rate      *Limiter // сообщения от клиента
	sigRate   *Limiter // сигнализация от клиента

	// после входа (не меняются после регистрации в хабе)
	userID    int64
	login     string
	publicID  string
	deviceID  string
	devName   string
	platform  string
	tokenHash []byte

	mu         sync.Mutex // поля ниже
	mustChange bool
	watching   map[int64]string // userID → publicID
	link       *Link            // режим нового устройства
}

func (c *Client) authed() bool { return c.deviceID != "" }

// sendJSON ставит сообщение в очередь. Если клиент не успевает читать — соединение закрывается.
func (c *Client) sendJSON(v any) {
	b, err := json.Marshal(v)
	if err != nil {
		return
	}
	c.sendRaw(b)
}

func (c *Client) sendRaw(b []byte) {
	select {
	case <-c.done:
	case c.send <- b:
	default:
		c.srv.log.Debug("медленный клиент, соединение закрыто", "устройство", c.deviceID)
		c.close()
	}
}

// close закрывает соединение один раз.
func (c *Client) close() {
	c.closeOnce.Do(func() {
		close(c.done)
		_ = c.conn.Close()
	})
}

// kick отправляет причину и закрывает соединение (после того как сообщение уйдёт).
func (c *Client) kick(reason string) {
	c.sendJSON(map[string]any{"t": "closed", "reason": reason})
	go func() {
		time.Sleep(300 * time.Millisecond)
		c.close()
	}()
}

// Link — запрос на добавление нового устройства. Живёт 10 минут только в памяти.
type Link struct {
	ID         string
	secretHash []byte
	UserID     int64
	Login      string
	Device     Device
	Created    time.Time
	conn       *Client // новое устройство
	peer       *Client // доверенное устройство, которое ведёт сопряжение
}

// Hub — подключённые устройства, подписки на статус и запросы на добавление устройств.
type Hub struct {
	srv      *Server
	mu       sync.Mutex
	devices  map[string]*Client
	users    map[int64]map[string]*Client
	pids     map[int64]string // userID → publicID для событий о пользователях без подключений
	watchers map[int64]map[*Client]struct{}
	links    map[string]*Link
	conns    int
	perIP    map[string]int
}

func newHub(s *Server) *Hub {
	return &Hub{
		srv:      s,
		devices:  map[string]*Client{},
		users:    map[int64]map[string]*Client{},
		pids:     map[int64]string{},
		watchers: map[int64]map[*Client]struct{}{},
		links:    map[string]*Link{},
		perIP:    map[string]int{},
	}
}

// acquire резервирует место для нового соединения.
func (h *Hub) acquire(ip string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.conns >= maxConns || h.perIP[ip] >= maxConnsPerIP {
		return false
	}
	h.conns++
	h.perIP[ip]++
	return true
}

func (h *Hub) release(ip string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.conns--
	if h.perIP[ip]--; h.perIP[ip] <= 0 {
		delete(h.perIP, ip)
	}
}

// register добавляет вошедшее устройство. Прежнее соединение того же устройства закрывается.
func (h *Hub) register(c *Client) {
	h.mu.Lock()
	old := h.devices[c.deviceID]
	h.devices[c.deviceID] = c
	m := h.users[c.userID]
	if m == nil {
		m = map[string]*Client{}
		h.users[c.userID] = m
	}
	m[c.deviceID] = c
	h.pids[c.userID] = c.publicID
	h.mu.Unlock()
	if old != nil && old != c {
		old.kick("replaced")
	}
	h.notifyPresence(c.userID)
}

// unregister убирает соединение и всё, что с ним связано.
func (h *Hub) unregister(c *Client) {
	h.mu.Lock()
	changed := false
	if c.authed() && h.devices[c.deviceID] == c {
		delete(h.devices, c.deviceID)
		if m := h.users[c.userID]; m != nil {
			delete(m, c.deviceID)
			if len(m) == 0 {
				delete(h.users, c.userID)
			}
		}
		changed = true
	}
	c.mu.Lock()
	for uid := range c.watching {
		if w := h.watchers[uid]; w != nil {
			delete(w, c)
			if len(w) == 0 {
				delete(h.watchers, uid)
			}
		}
	}
	c.watching = nil
	link := c.link
	c.mu.Unlock()
	var cancelled []*Link
	if link != nil && h.links[link.ID] == link { // новое устройство ушло — запрос отменяется
		delete(h.links, link.ID)
		cancelled = append(cancelled, link)
	}
	for _, l := range h.links { // ушло доверенное устройство, которое вело сопряжение
		if l.peer == c {
			l.peer = nil
		}
	}
	h.mu.Unlock()
	for _, l := range cancelled {
		h.sendToUser(l.UserID, map[string]any{"t": "link.cancelled", "link_id": l.ID}, "")
	}
	if changed {
		h.notifyPresence(c.userID)
	}
}

// onlineDevices — подключённые устройства пользователя (отсортированы).
func (h *Hub) onlineDevices(uid int64) []string {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.onlineLocked(uid)
}

func (h *Hub) onlineLocked(uid int64) []string {
	out := make([]string, 0, len(h.users[uid]))
	for id := range h.users[uid] {
		out = append(out, id)
	}
	sort.Strings(out)
	return out
}

// device возвращает соединение устройства или nil.
func (h *Hub) device(id string) *Client {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.devices[id]
}

// userClients — соединения пользователя.
func (h *Hub) userClients(uid int64) []*Client {
	h.mu.Lock()
	defer h.mu.Unlock()
	out := make([]*Client, 0, len(h.users[uid]))
	for _, c := range h.users[uid] {
		out = append(out, c)
	}
	return out
}

// sendToUser отправляет сообщение всем устройствам пользователя, кроме exceptDevice.
func (h *Hub) sendToUser(uid int64, v any, exceptDevice string) {
	b, err := json.Marshal(v)
	if err != nil {
		return
	}
	for _, c := range h.userClients(uid) {
		if c.deviceID != exceptDevice {
			c.sendRaw(b)
		}
	}
}

// watch заменяет подписки клиента на онлайн-статус.
func (h *Hub) watch(c *Client, users map[int64]string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	c.mu.Lock()
	defer c.mu.Unlock()
	for uid := range c.watching {
		if w := h.watchers[uid]; w != nil {
			delete(w, c)
			if len(w) == 0 {
				delete(h.watchers, uid)
			}
		}
	}
	c.watching = users
	for uid, pid := range users {
		w := h.watchers[uid]
		if w == nil {
			w = map[*Client]struct{}{}
			h.watchers[uid] = w
		}
		w[c] = struct{}{}
		if _, ok := h.pids[uid]; !ok {
			h.pids[uid] = pid
		}
	}
}

// notifyPresence рассылает подписчикам и своим устройствам текущий набор подключённых устройств.
func (h *Hub) notifyPresence(uid int64) {
	h.mu.Lock()
	devs := h.onlineLocked(uid)
	pid := h.pids[uid]
	targets := make([]*Client, 0, len(h.watchers[uid])+len(h.users[uid]))
	for c := range h.watchers[uid] {
		targets = append(targets, c)
	}
	for _, c := range h.users[uid] {
		targets = append(targets, c)
	}
	h.mu.Unlock()
	if pid == "" || len(targets) == 0 {
		return
	}
	b, _ := json.Marshal(map[string]any{"t": "presence", "user": pid, "devices": devs})
	sent := map[*Client]bool{}
	for _, c := range targets {
		if !sent[c] {
			sent[c] = true
			c.sendRaw(b)
		}
	}
}

// notifyDevicesChanged — у пользователя изменился список устройств или ключ аккаунта.
func (h *Hub) notifyDevicesChanged(uid int64, pid string) {
	h.mu.Lock()
	targets := make([]*Client, 0)
	for c := range h.watchers[uid] {
		targets = append(targets, c)
	}
	for _, c := range h.users[uid] {
		targets = append(targets, c)
	}
	h.mu.Unlock()
	b, _ := json.Marshal(map[string]any{"t": "devices.changed", "user": pid})
	sent := map[*Client]bool{}
	for _, c := range targets {
		if !sent[c] {
			sent[c] = true
			c.sendRaw(b)
		}
	}
}

// kickDevice закрывает соединение устройства с причиной.
func (h *Hub) kickDevice(id, reason string) {
	if c := h.device(id); c != nil {
		c.kick(reason)
	}
}

// kickUser закрывает все соединения пользователя, кроме exceptDevice.
func (h *Hub) kickUser(uid int64, reason, exceptDevice string) {
	for _, c := range h.userClients(uid) {
		if c.deviceID != exceptDevice {
			c.kick(reason)
		}
	}
}

// closeAll закрывает все соединения (остановка сервера).
func (h *Hub) closeAll() {
	h.mu.Lock()
	var all []*Client
	for _, c := range h.devices {
		all = append(all, c)
	}
	for _, l := range h.links {
		if l.conn != nil {
			all = append(all, l.conn)
		}
	}
	h.mu.Unlock()
	for _, c := range all {
		c.sendJSON(map[string]any{"t": "closed", "reason": "restart"})
		c.close()
	}
}

// ---------- добавление устройств ----------

// addLink создаёт запрос на добавление устройства и сообщает о нём устройствам пользователя.
func (h *Hub) addLink(l *Link) bool {
	h.mu.Lock()
	n := 0
	for _, x := range h.links {
		if x.UserID == l.UserID {
			n++
		}
	}
	if n >= 3 || len(h.links) >= maxPendingLinks {
		h.mu.Unlock()
		return false
	}
	h.links[l.ID] = l
	h.mu.Unlock()
	h.sendToUser(l.UserID, linkRequestMsg(l), "")
	return true
}

func linkRequestMsg(l *Link) map[string]any {
	return map[string]any{"t": "link.request", "link_id": l.ID, "device": map[string]any{
		"id": l.Device.ID, "name": l.Device.Name, "platform": l.Device.Platform, "curve": l.Device.Curve, "ed": l.Device.Ed,
	}, "expires_in": int(time.Until(l.Created.Add(linkTTL)).Seconds())}
}

// pendingLinksFor — действующие запросы пользователя (отправляются устройству при подключении).
func (h *Hub) pendingLinksFor(uid int64) []*Link {
	h.mu.Lock()
	defer h.mu.Unlock()
	var out []*Link
	for _, l := range h.links {
		if l.UserID == uid {
			out = append(out, l)
		}
	}
	return out
}

// pendingDeviceID — занят ли идентификатор устройства запросом на добавление.
func (h *Hub) pendingDeviceID(id string) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	for _, l := range h.links {
		if l.Device.ID == id {
			return true
		}
	}
	return false
}

// attachLink привязывает соединение нового устройства к запросу (проверка секрета).
func (h *Hub) attachLink(c *Client, id, secret string) *Link {
	h.mu.Lock()
	defer h.mu.Unlock()
	l := h.links[id]
	if l == nil || l.conn != nil || time.Since(l.Created) > linkTTL {
		return nil
	}
	if subtle.ConstantTimeCompare(TokenHash(secret), l.secretHash) != 1 {
		return nil
	}
	l.conn = c
	c.mu.Lock()
	c.link = l
	c.mu.Unlock()
	return l
}

// getLink возвращает запрос, если он принадлежит пользователю.
func (h *Hub) getLink(id string, uid int64) *Link {
	h.mu.Lock()
	defer h.mu.Unlock()
	l := h.links[id]
	if l == nil || l.UserID != uid {
		return nil
	}
	return l
}

// claimPeer закрепляет за запросом доверенное устройство (первое, кто начал сопряжение).
func (h *Hub) claimPeer(l *Link, c *Client) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	if l.peer == nil {
		l.peer = c
	}
	return l.peer == c
}

// linkTargets — кому пересылать сообщения нового устройства.
func (h *Hub) linkTargets(l *Link) []*Client {
	h.mu.Lock()
	peer := l.peer
	h.mu.Unlock()
	if peer != nil {
		return []*Client{peer}
	}
	return h.userClients(l.UserID)
}

// removeLink удаляет запрос; возвращает false, если его уже нет.
func (h *Hub) removeLink(l *Link) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.links[l.ID] != l {
		return false
	}
	delete(h.links, l.ID)
	return true
}

// linkJanitor удаляет просроченные запросы.
func (h *Hub) linkJanitor(ctx context.Context) {
	t := time.NewTicker(30 * time.Second)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-t.C:
			h.mu.Lock()
			var expired []*Link
			for id, l := range h.links {
				if time.Since(l.Created) > linkTTL {
					delete(h.links, id)
					expired = append(expired, l)
				}
			}
			h.mu.Unlock()
			for _, l := range expired {
				if l.conn != nil {
					l.conn.kick("link_expired")
				}
				h.sendToUser(l.UserID, map[string]any{"t": "link.cancelled", "link_id": l.ID}, "")
			}
		}
	}
}

// ---------- для панели ----------

// ConnInfo — подключение для страницы «Подключения».
type ConnInfo struct {
	Login    string
	PublicID string
	Device   string
	Platform string
	IP       string
	Since    time.Time
}

// Snapshot — текущие подключения и счётчики.
func (h *Hub) Snapshot() (conns []ConnInfo, users, devices, pending int) {
	h.mu.Lock()
	defer h.mu.Unlock()
	for _, c := range h.devices {
		conns = append(conns, ConnInfo{Login: c.login, PublicID: c.publicID, Device: c.devName, Platform: c.platform, IP: c.ip, Since: c.since})
	}
	sort.Slice(conns, func(i, j int) bool {
		if conns[i].Login != conns[j].Login {
			return conns[i].Login < conns[j].Login
		}
		return conns[i].Device < conns[j].Device
	})
	return conns, len(h.users), len(h.devices), len(h.links)
}

// ConnCount — всего открытых соединений WebSocket (включая ещё не вошедшие).
func (h *Hub) ConnCount() int {
	h.mu.Lock()
	defer h.mu.Unlock()
	return h.conns
}
