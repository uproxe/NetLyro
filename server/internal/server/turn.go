package server

import (
	"crypto/rand"
	"encoding/binary"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"strconv"
	"sync"
	"time"

	"github.com/pion/logging"
	"github.com/pion/turn/v5"
)

// turnCredentials — временные учётные данные TURN для вошедшего пользователя
// (схема TURN REST API: имя «срок:номер», пароль — HMAC-SHA1 от общего секрета).
// Их понимают и Coturn (use-auth-secret), и встроенный TURN.
func (s *Server) turnCredentials(uid int64) map[string]any {
	cfg := s.Config()
	if cfg.TURN.Mode == TURNOff {
		return map[string]any{"ice_servers": []any{}}
	}
	ttl := time.Duration(cfg.TURN.CredentialHours) * time.Hour
	user, pass, err := turn.GenerateLongTermTURNRESTCredentials(cfg.TURN.Secret, strconv.FormatInt(uid, 10), ttl)
	if err != nil {
		return map[string]any{"ice_servers": []any{}}
	}
	hp := net.JoinHostPort(cfg.TURNHost(), strconv.Itoa(cfg.TURN.Port))
	return map[string]any{
		"ice_servers": []any{
			map[string]any{"urls": []string{"stun:" + hp}},
			map[string]any{
				"urls":       []string{"turn:" + hp + "?transport=udp", "turn:" + hp + "?transport=tcp"},
				"username":   user,
				"credential": pass,
			},
		},
		"ttl": int(ttl.Seconds()),
	}
}

// builtinTURN — TURN внутри netlyro-server (pion/turn).
type builtinTURN struct {
	srv *turn.Server
	mu  sync.Mutex
	// число выделений по пользователям — для предела на пользователя и для панели
	allocs map[string]int
	total  int
}

// privateNets — адреса, на которые TURN не ретранслирует: иначе через него можно
// достучаться до внутренней сети сервера (служебные адреса облака, localhost и т. п.).
var privateNets = func() []*net.IPNet {
	var out []*net.IPNet
	for _, c := range []string{
		"0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12",
		"192.0.0.0/24", "192.0.2.0/24", "192.88.99.0/24", "192.168.0.0/16", "198.18.0.0/15", "198.51.100.0/24",
		"203.0.113.0/24", "224.0.0.0/4", "240.0.0.0/4", "::1/128", "fc00::/7", "fe80::/10", "ff00::/8",
	} {
		_, n, _ := net.ParseCIDR(c)
		out = append(out, n)
	}
	return out
}()

// peerAllowed — разрешена ли ретрансляция на адрес собеседника.
func peerAllowed(ip net.IP, allowPrivate bool) bool {
	if allowPrivate {
		return true
	}
	if v4 := ip.To4(); v4 != nil {
		ip = v4 // адреса вида ::ffff:10.0.0.1 тоже проверяются как IPv4
	}
	for _, n := range privateNets {
		if n.Contains(ip) {
			return false
		}
	}
	return true
}

// relayIP — адрес, который TURN сообщает клиентам как адрес ретрансляции.
func relayIP(cfg Config) (net.IP, error) {
	if cfg.TURN.PublicIP != "" {
		return net.ParseIP(cfg.TURN.PublicIP), nil
	}
	if ip := net.ParseIP(cfg.PublicHost); ip != nil && ip.To4() != nil {
		return ip, nil
	}
	if ips, err := net.LookupIP(cfg.PublicHost); err == nil {
		for _, ip := range ips {
			if ip.To4() != nil {
				return ip, nil
			}
		}
	}
	addrs, _ := net.InterfaceAddrs()
	for _, a := range addrs {
		if n, ok := a.(*net.IPNet); ok && n.IP.To4() != nil && !n.IP.IsLoopback() {
			return n.IP, nil
		}
	}
	return nil, errors.New("не удалось определить внешний IPv4 для TURN: укажите turn.public_ip")
}

func startBuiltinTURN(cfg Config, log *slog.Logger) (*builtinTURN, error) {
	rip, err := relayIP(cfg)
	if err != nil {
		return nil, err
	}
	addr := ":" + strconv.Itoa(cfg.TURN.Port)
	udp, err := net.ListenPacket("udp4", "0.0.0.0"+addr)
	if err != nil {
		return nil, fmt.Errorf("порт TURN %d/udp занят или недоступен: %w", cfg.TURN.Port, err)
	}
	setUDPBuffers(udp)
	tcp, err := net.Listen("tcp4", "0.0.0.0"+addr)
	if err != nil {
		udp.Close()
		return nil, fmt.Errorf("порт TURN %d/tcp занят или недоступен: %w", cfg.TURN.Port, err)
	}
	lf := logging.NewDefaultLoggerFactory()
	lf.DefaultLogLevel = logging.LogLevelError
	// в журнал проверки учётных данных попадали бы имена пользователей — он выключен
	lf.ScopeLevels = map[string]logging.LogLevel{"turn-auth": logging.LogLevelDisabled}

	b := &builtinTURN{allocs: map[string]int{}}
	allowPrivate := cfg.TURN.AllowPrivatePeers
	perm := func(_ net.Addr, peer net.IP) bool { return peerAllowed(peer, allowPrivate) }
	minPort := uint16(cfg.TURN.RelayMinPort) // #nosec G115 -- порты проверены в Config.Validate: 1024–65535
	maxPort := uint16(cfg.TURN.RelayMaxPort) // #nosec G115 -- то же
	gen := func() bufferedRelay {
		return bufferedRelay{&turn.RelayAddressGeneratorPortRange{
			RelayAddress: rip, Address: "0.0.0.0", MinPort: minPort, MaxPort: maxPort,
		}}
	}
	quota := cfg.TURN.UserQuota
	srv, err := turn.NewServer(turn.ServerConfig{
		Realm:         cfg.TURN.Realm,
		LoggerFactory: lf,
		AuthHandler:   turn.LongTermTURNRESTAuthHandler(cfg.TURN.Secret, lf.NewLogger("turn-auth")),
		QuotaHandler: func(userID, _ string, _ net.Addr) bool {
			b.mu.Lock()
			defer b.mu.Unlock()
			return b.allocs[userID] < quota
		},
		EventHandler: turn.EventHandler{
			OnAllocationCreated: func(_, _ net.Addr, _, userID, _ string, _ net.Addr, _ int) {
				b.mu.Lock()
				b.allocs[userID]++
				b.total++
				b.mu.Unlock()
			},
			OnAllocationDeleted: func(_, _ net.Addr, _, userID, _ string) {
				b.mu.Lock()
				if b.allocs[userID]--; b.allocs[userID] <= 0 {
					delete(b.allocs, userID)
				}
				b.total--
				b.mu.Unlock()
			},
		},
		PacketConnConfigs: []turn.PacketConnConfig{{PacketConn: udp, RelayAddressGenerator: gen(), PermissionHandler: perm}},
		ListenerConfigs:   []turn.ListenerConfig{{Listener: tcp, RelayAddressGenerator: gen(), PermissionHandler: perm}},
	})
	if err != nil {
		udp.Close()
		tcp.Close()
		return nil, fmt.Errorf("запуск TURN: %w", err)
	}
	b.srv = srv
	log.Info("встроенный TURN запущен", "порт", cfg.TURN.Port, "ретрансляция", rip.String(),
		"порты", fmt.Sprintf("%d-%d", cfg.TURN.RelayMinPort, cfg.TURN.RelayMaxPort))
	return b, nil
}

// Allocations — сколько выделений сейчас (для панели).
func (b *builtinTURN) Allocations() int {
	if b == nil {
		return 0
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.total
}

func (b *builtinTURN) Close() {
	if b != nil && b.srv != nil {
		_ = b.srv.Close()
	}
}

// STUNCheck отправляет запрос STUN Binding на адрес и ждёт ответ — так панель проверяет,
// что внешний TURN (Coturn) отвечает. Возвращает время ответа.
func STUNCheck(hostPort string, timeout time.Duration) (time.Duration, error) {
	conn, err := net.DialTimeout("udp", hostPort, timeout)
	if err != nil {
		return 0, err
	}
	defer conn.Close()
	req := make([]byte, 20)
	binary.BigEndian.PutUint16(req[0:], 0x0001)     // Binding Request
	binary.BigEndian.PutUint32(req[4:], 0x2112A442) // magic cookie
	if _, err := rand.Read(req[8:20]); err != nil {
		return 0, err
	}
	start := time.Now()
	_ = conn.SetDeadline(start.Add(timeout))
	if _, err := conn.Write(req); err != nil {
		return 0, err
	}
	resp := make([]byte, 1500)
	n, err := conn.Read(resp)
	if err != nil {
		return 0, errors.New("нет ответа")
	}
	if n < 20 || binary.BigEndian.Uint16(resp[0:]) != 0x0101 || string(resp[8:20]) != string(req[8:20]) {
		return 0, errors.New("неверный ответ STUN")
	}
	return time.Since(start), nil
}

// udpBuffer — сколько просить у ядра под очередь UDP-сокетов TURN. На слабом VPS процесс может
// ненадолго не получать процессор (соседи, ограничение по времени); пакеты в это время ждут в очереди
// сокета, и если она мала (по умолчанию в Linux ~208 КБ), теряются, а передача через TURN замедляется.
// Ядро урезает запрос до net.core.rmem_max / wmem_max — установщик поднимает их до 4 МБ.
const udpBuffer = 4 << 20

func setUDPBuffers(c net.PacketConn) {
	if u, ok := c.(*net.UDPConn); ok {
		_ = u.SetReadBuffer(udpBuffer)
		_ = u.SetWriteBuffer(udpBuffer)
	}
}

// bufferedRelay — выделение портов ретрансляции с увеличенной очередью сокетов.
type bufferedRelay struct {
	*turn.RelayAddressGeneratorPortRange
}

func (b bufferedRelay) AllocatePacketConn(c turn.AllocateListenerConfig) (net.PacketConn, net.Addr, error) {
	pc, addr, err := b.RelayAddressGeneratorPortRange.AllocatePacketConn(c)
	if err == nil {
		setUDPBuffers(pc)
	}
	return pc, addr, err
}
