package server

import (
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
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
	// linkGrace — сколько запрос ждёт новое устройство, если оно отключилось (приложение свернули,
	// пропала сеть). Вернувшись, оно подключается к тому же запросу и получает то, что пришло без него.
	linkGrace = 5 * time.Minute
	// maxLinkMsgs — сообщений сопряжения в каждую сторону (по протоколу их два).
	maxLinkMsgs = 8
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
// Поля после Created меняются только под Hub.mu.
type Link struct {
	ID         string
	secretHash []byte
	UserID     int64
	Login      string
	Device     Device
	Created    time.Time
	conn       *Client   // новое устройство (nil — отключилось и, возможно, вернётся)
	lost       time.Time // когда новое устройство отключилось
	peerDev    string    // доверенное устройство, которое ведёт сопряжение
	// Сообщения сопряжения по порядку (номер — индекс + 1): потерянное при обрыве досылается.
	toNew     []string
	toTrusted []string
	// Одобрено, пока новое устройство было не на связи: получит, когда подключится.
	approved map[string]any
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
	// Новое устройство ушло: запрос ждёт его возвращения (linkGrace), доверенным ничего не сообщаем.
	if link != nil && h.links[link.ID] == link && link.conn == c {
		link.conn = nil
		link.lost = time.Now()
	}
	h.mu.Unlock()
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
		if l.UserID == uid && l.approved == nil {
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

// attachLink привязывает соединение нового устройства к запросу (проверка секрета). Если устройство
// переподключается, прежнее соединение возвращается для закрытия, а сообщения доверенного устройства
// после seen-го и одобрение (если оно было без него) — для отправки. done — запрос завершён одобрением.
func (h *Hub) attachLink(c *Client, id, secret string, seen int) (l *Link, old *Client, backlog []map[string]any, done bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	l = h.links[id]
	if l == nil || time.Since(l.Created) > linkTTL {
		return nil, nil, nil, false
	}
	if subtle.ConstantTimeCompare(TokenHash(secret), l.secretHash) != 1 {
		return nil, nil, nil, false
	}
	old = l.conn
	l.conn, l.lost = c, time.Time{}
	c.mu.Lock()
	c.link = l
	c.mu.Unlock()
	for i := max(seen, 0); i < len(l.toNew); i++ {
		backlog = append(backlog, relayToNewMsg(l, i))
	}
	if l.approved != nil {
		backlog = append(backlog, l.approved)
		delete(h.links, l.ID)
		done = true
	}
	return l, old, backlog, done
}

func relayToNewMsg(l *Link, i int) map[string]any {
	return map[string]any{"t": "link.relay", "data": l.toNew[i], "seq": i + 1}
}

func relayToTrustedMsg(l *Link, i int) map[string]any {
	return map[string]any{"t": "link.relay", "link_id": l.ID, "data": l.toTrusted[i], "seq": i + 1}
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

// Ошибки пересылки сопряжения.
var (
	errLinkPeer = errors.New("сопряжение уже ведёт другое устройство")
	errLinkMsgs = errors.New("слишком много сообщений сопряжения")
	errLinkDone = errors.New("запрос уже одобрен")
	errLinkGone = errors.New("запрос не найден или истёк")
)

// relayToNew запоминает сообщение доверенного устройства новому; msg — что отправить сейчас (nil, если
// новое устройство не на связи — получит при подключении — или это повтор того же сообщения).
func (h *Hub) relayToNew(l *Link, fromDev, data string) (conn *Client, msg map[string]any, err error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.links[l.ID] != l {
		return nil, nil, errLinkGone
	}
	if l.approved != nil {
		return nil, nil, errLinkDone
	}
	if l.peerDev == "" {
		l.peerDev = fromDev
	}
	if l.peerDev != fromDev {
		return nil, nil, errLinkPeer
	}
	if n := len(l.toNew); n > 0 && l.toNew[n-1] == data {
		return nil, nil, nil
	}
	if len(l.toNew) >= maxLinkMsgs {
		return nil, nil, errLinkMsgs
	}
	l.toNew = append(l.toNew, data)
	if l.conn == nil {
		return nil, nil, nil
	}
	return l.conn, relayToNewMsg(l, len(l.toNew)-1), nil
}

// relayToTrusted запоминает сообщение нового устройства; targets — кому отправить сейчас: доверенному
// устройству, которое ведёт сопряжение (если оно на связи), а до него — всем устройствам пользователя.
func (h *Hub) relayToTrusted(l *Link, data string) (targets []*Client, msg map[string]any, err error) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.links[l.ID] != l {
		return nil, nil, errLinkGone
	}
	if l.approved != nil {
		return nil, nil, errLinkDone
	}
	if n := len(l.toTrusted); n > 0 && l.toTrusted[n-1] == data {
		return nil, nil, nil
	}
	if len(l.toTrusted) >= maxLinkMsgs {
		return nil, nil, errLinkMsgs
	}
	l.toTrusted = append(l.toTrusted, data)
	msg = relayToTrustedMsg(l, len(l.toTrusted)-1)
	if l.peerDev != "" {
		if c := h.devices[l.peerDev]; c != nil {
			targets = append(targets, c)
		}
		return targets, msg, nil
	}
	for _, c := range h.users[l.UserID] {
		targets = append(targets, c)
	}
	return targets, msg, nil
}

// linkBacklog — сообщения нового устройства после seen-го для доверенного устройства, которое
// ведёт сопряжение (оно переподключилось и могло их не получить).
func (h *Hub) linkBacklog(l *Link, dev string, seen int) []map[string]any {
	h.mu.Lock()
	defer h.mu.Unlock()
	if l.peerDev != dev {
		return nil
	}
	var out []map[string]any
	for i := max(seen, 0); i < len(l.toTrusted); i++ {
		out = append(out, relayToTrustedMsg(l, i))
	}
	return out
}

// approveLink завершает запрос: conn — новое устройство, если оно на связи (иначе одобрение ждёт его
// в запросе); ok — false, если запроса уже нет.
func (h *Hub) approveLink(l *Link, msg map[string]any) (conn *Client, ok bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.links[l.ID] != l || l.approved != nil {
		return nil, false
	}
	if l.conn == nil {
		l.approved = msg
		return nil, true
	}
	delete(h.links, l.ID)
	return l.conn, true
}

// removeLink удаляет запрос; conn — новое устройство, если оно на связи; ok — false, если запроса уже нет.
func (h *Hub) removeLink(l *Link) (conn *Client, ok bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.links[l.ID] != l {
		return nil, false
	}
	delete(h.links, l.ID)
	return l.conn, true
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
			type gone struct {
				l        *Link
				conn     *Client
				approved bool
			}
			var expired []gone
			for id, l := range h.links {
				old := time.Since(l.Created) > linkTTL
				away := l.conn == nil && !l.lost.IsZero() && time.Since(l.lost) > linkGrace
				if old || away {
					delete(h.links, id)
					expired = append(expired, gone{l, l.conn, l.approved != nil})
				}
			}
			h.mu.Unlock()
			for _, g := range expired {
				if g.conn != nil {
					g.conn.kick("link_expired")
				}
				if !g.approved {
					h.sendToUser(g.l.UserID, map[string]any{"t": "link.cancelled", "link_id": g.l.ID}, "")
				}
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
