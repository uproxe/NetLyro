package server

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"os"
	"strconv"
	"sync"
	"sync/atomic"
	"time"
)

// ProtoVersion — версия протокола клиент–сервер. Клиент с другой основной версией получает
// понятную ошибку вместо странного поведения.
const ProtoVersion = 1

// Настройки в базе (меняются из панели).
const (
	SetRegMode    = "reg_mode"  // "open" или "invite"
	SetMaxUsers   = "max_users" // предел аккаунтов, по умолчанию 50
	SetServerName = "server_name"
	SetInviteTTL  = "invite_ttl_hours"
)

// Режимы регистрации.
const (
	RegOpen   = "open"
	RegInvite = "invite"
)

// Server — сервер-координатор.
type Server struct {
	cfgMu sync.RWMutex
	cfg   Config

	store   *Store
	hub     *Hub
	log     *slog.Logger
	started time.Time

	tls  *tlsState
	turn *builtinTURN

	// защита от перебора и злоупотреблений
	limAPI      *Limiter // все запросы API с одного IP
	limRegister *Limiter // регистрация с одного IP
	limAuth     *Limiter // вход, добавление устройства, восстановление с одного IP
	limAdmin    *Limiter // вход в панель с одного IP
	lockLogin   *Lockout // блокировка логина после серии неудачных паролей
	lockIP      *Lockout // блокировка IP после серии неудачных паролей
	lockAdmin   *Lockout
	usedSigs    *sigCache // повторное использование подписи входа

	signals  atomic.Int64 // всего пересланных сообщений сигнализации
	sigMin   atomic.Int64 // за последнюю полную минуту
	metrics  *sampler
	httpSrv  *http.Server
	redirect *http.Server
	now      func() time.Time // в тестах подменяется
}

// New создаёт сервер: открывает базу, проверяет настройки. Сеть не трогает.
func New(cfg Config, logger *slog.Logger) (*Server, error) {
	if err := cfg.Validate(); err != nil {
		return nil, err
	}
	st, err := OpenStore(cfg.DataDir)
	if err != nil {
		return nil, err
	}
	if logger == nil {
		logger = slog.New(slog.NewTextHandler(os.Stderr, nil))
	}
	s := &Server{
		cfg:         cfg,
		store:       st,
		log:         logger,
		started:     time.Now(),
		limAPI:      NewLimiter(120, time.Minute, 60),
		limRegister: NewLimiter(10, time.Hour, 5),
		limAuth:     NewLimiter(20, time.Minute, 10),
		limAdmin:    NewLimiter(10, time.Minute, 5),
		lockLogin:   NewLockout(5, 15*time.Minute, 15*time.Minute),
		lockIP:      NewLockout(20, 15*time.Minute, 15*time.Minute),
		lockAdmin:   NewLockout(5, 15*time.Minute, 15*time.Minute),
		usedSigs:    newSigCache(),
		metrics:     newSampler(),
		now:         time.Now,
	}
	s.hub = newHub(s)
	return s, nil
}

// Config возвращает копию текущих настроек.
func (s *Server) Config() Config {
	s.cfgMu.RLock()
	defer s.cfgMu.RUnlock()
	return s.cfg
}

// updateConfig меняет настройки (из панели) и сохраняет файл.
func (s *Server) updateConfig(f func(c *Config)) error {
	s.cfgMu.Lock()
	defer s.cfgMu.Unlock()
	c := s.cfg
	f(&c)
	if err := c.Validate(); err != nil {
		return err
	}
	if err := c.Save(); err != nil {
		return err
	}
	s.cfg = c
	return nil
}

// Store — доступ к базе (для команд и тестов).
func (s *Server) Store() *Store { return s.store }

// RegMode — текущий режим регистрации.
func (s *Server) RegMode() string { return s.store.Setting(SetRegMode, RegInvite) }

// MaxUsers — предел аккаунтов.
func (s *Server) MaxUsers() int {
	n, err := strconv.Atoi(s.store.Setting(SetMaxUsers, "50"))
	if err != nil || n < 1 {
		return 50
	}
	return n
}

// ServerName — название сервера для клиентов.
func (s *Server) ServerName() string { return s.store.Setting(SetServerName, "NetLyro") }

// Handler — все HTTP-обработчики (API, WebSocket, панель). Используется и в тестах.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	s.routesAPI(mux)
	s.routesAdmin(mux)
	mux.HandleFunc("GET /{$}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		fmt.Fprintln(w, "NetLyro: сервер работает. Подключайтесь из приложения NetLyro.")
	})
	return s.securityHeaders(mux)
}

func (s *Server) securityHeaders(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		h := w.Header()
		h.Set("X-Content-Type-Options", "nosniff")
		h.Set("Referrer-Policy", "no-referrer")
		h.Set("X-Frame-Options", "DENY")
		if s.tls != nil && s.tls.trusted {
			h.Set("Strict-Transport-Security", "max-age=31536000")
		}
		next.ServeHTTP(w, r)
	})
}

// Run запускает HTTPS, встроенный TURN и фоновые задачи; возвращается после ctx.Done().
func (s *Server) Run(ctx context.Context) error {
	cfg := s.Config()
	ts, err := newTLSState(cfg, s.log)
	if err != nil {
		return err
	}
	s.tls = ts
	ln, err := net.Listen("tcp", cfg.Listen)
	if err != nil {
		return fmt.Errorf("порт HTTPS %s занят или недоступен: %w", cfg.Listen, err)
	}
	s.httpSrv = &http.Server{
		Handler:           s.Handler(),
		TLSConfig:         ts.config,
		ReadHeaderTimeout: 10 * time.Second,
		ReadTimeout:       30 * time.Second,
		IdleTimeout:       120 * time.Second,
		MaxHeaderBytes:    16 << 10,
		// HTTP/2 не нужен: WebSocket работает поверх HTTP/1.1, а лишний протокол — лишняя память
		TLSNextProto: map[string]func(*http.Server, *tls.Conn, http.Handler){},
		ErrorLog:     slog.NewLogLogger(s.log.Handler(), slog.LevelDebug),
	}
	errCh := make(chan error, 3)
	go func() { errCh <- s.httpSrv.ServeTLS(ln, "", "") }()
	if cfg.HTTPRedirect != "" {
		s.redirect = &http.Server{Addr: cfg.HTTPRedirect, Handler: ts.httpHandler(cfg), ReadHeaderTimeout: 10 * time.Second}
		go func() { errCh <- s.redirect.ListenAndServe() }()
	}
	if cfg.TURN.Mode == TURNBuiltin {
		t, err := startBuiltinTURN(cfg, s.log)
		if err != nil {
			s.httpSrv.Close()
			return err
		}
		s.turn = t
	}
	go s.housekeeping(ctx)
	go s.hub.linkJanitor(ctx)
	s.log.Info("сервер запущен", "версия", Version, "адрес", cfg.Listen, "tls", cfg.TLS.Mode, "turn", cfg.TURN.Mode,
		"регистрация", s.RegMode())

	select {
	case <-ctx.Done():
	case err := <-errCh:
		if err != nil && !errors.Is(err, http.ErrServerClosed) {
			s.shutdown()
			return err
		}
	}
	s.shutdown()
	return nil
}

func (s *Server) shutdown() {
	sctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	s.hub.closeAll()
	if s.httpSrv != nil {
		_ = s.httpSrv.Shutdown(sctx)
	}
	if s.redirect != nil {
		_ = s.redirect.Shutdown(sctx)
	}
	if s.turn != nil {
		s.turn.Close()
	}
	s.log.Info("сервер остановлен")
}

// Close закрывает базу.
func (s *Server) Close() error { return s.store.Close() }

// housekeeping: счётчик сигнализации раз в минуту, замер процессора, уборка раз в час,
// сжатие базы раз в сутки. Больше фоновой работы нет.
func (s *Server) housekeeping(ctx context.Context) {
	minute := time.NewTicker(time.Minute)
	defer minute.Stop()
	var lastSignals int64
	lastClean := time.Now()
	lastCompact := time.Now()
	s.metrics.sample()
	for {
		select {
		case <-ctx.Done():
			return
		case now := <-minute.C:
			cur := s.signals.Load()
			s.sigMin.Store(cur - lastSignals)
			lastSignals = cur
			s.metrics.sample()
			s.usedSigs.cleanup(now)
			if now.Sub(lastClean) >= time.Hour {
				s.store.Cleanup(now)
				lastClean = now
			}
			if now.Sub(lastCompact) >= 24*time.Hour {
				s.store.Compact()
				lastCompact = now
			}
		}
	}
}

// sigCache помнит использованные подписи входа 10 минут: перехваченный запрос входа нельзя повторить.
type sigCache struct {
	mu   sync.Mutex
	seen map[string]time.Time
}

func newSigCache() *sigCache { return &sigCache{seen: map[string]time.Time{}} }

// use возвращает false, если подпись уже использовалась.
func (c *sigCache) use(sig string, now time.Time) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, ok := c.seen[sig]; ok {
		return false
	}
	if len(c.seen) > 100000 {
		c.seen = map[string]time.Time{}
	}
	c.seen[sig] = now
	return true
}

func (c *sigCache) cleanup(now time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for k, t := range c.seen {
		if now.Sub(t) > 10*time.Minute {
			delete(c.seen, k)
		}
	}
}
