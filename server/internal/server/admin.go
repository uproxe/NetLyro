package server

import (
	"crypto/subtle"
	"embed"
	"encoding/base64"
	"fmt"
	"html/template"
	"net"
	"net/http"
	"net/url"
	"runtime"
	"strconv"
	"strings"
	"time"

	qrcode "github.com/skip2/go-qrcode"
)

//go:embed web/*
var webFS embed.FS

var adminTpl = template.Must(template.New("").Funcs(template.FuncMap{
	"ts": func(ms int64) string {
		if ms == 0 {
			return "—"
		}
		return time.UnixMilli(ms).Format("02.01.2006 15:04")
	},
	"time":  func(t time.Time) string { return t.Format("02.01.2006 15:04") },
	"bytes": humanBytes,
	"pid":   FormatPublicID,
	"since": func(t time.Time) string { return humanDuration(time.Since(t)) },
	"pct":   func(f float64) string { return strconv.FormatFloat(f, 'f', 1, 64) },
}).ParseFS(webFS, "web/*.html"))

const (
	adminCookie = "__Host-netlyro_admin"
	// loginCookie — токен формы входа (double-submit): то же значение в cookie и в скрытом поле. Чужой сайт не
	// может ни прочитать cookie, ни отправить её (SameSite=Strict), поэтому подделать вход не выйдет, даже если
	// браузер или VPN скрывают, откуда отправлена форма.
	loginCookie     = "__Host-netlyro_login"
	adminSessionTTL = 12 * time.Hour
)

func humanBytes(b uint64) string {
	const k = 1024
	switch {
	case b >= k*k*k:
		return fmt.Sprintf("%.1f ГБ", float64(b)/(k*k*k))
	case b >= k*k:
		return fmt.Sprintf("%.1f МБ", float64(b)/(k*k))
	case b >= k:
		return fmt.Sprintf("%.0f КБ", float64(b)/k)
	}
	return fmt.Sprintf("%d Б", b)
}

func humanDuration(d time.Duration) string {
	d = d.Round(time.Minute)
	days := int(d.Hours()) / 24
	h := int(d.Hours()) % 24
	m := int(d.Minutes()) % 60
	switch {
	case days > 0:
		return fmt.Sprintf("%d д %d ч", days, h)
	case h > 0:
		return fmt.Sprintf("%d ч %d мин", h, m)
	}
	return fmt.Sprintf("%d мин", m)
}

// page — общие данные страниц панели.
type page struct {
	Title  string
	Nav    string
	Admin  *Admin
	CSRF   string
	Flash  string
	Error  string
	Data   any
	Server string
}

func (s *Server) routesAdmin(mux *http.ServeMux) {
	mux.HandleFunc("GET /admin/static/{name}", s.adminStatic)
	mux.HandleFunc("GET /admin/login", s.adminLoginPage)
	mux.HandleFunc("POST /admin/login", s.adminLogin)
	mux.HandleFunc("POST /admin/logout", s.admin(s.adminLogout))
	mux.HandleFunc("GET /admin/{$}", s.admin(s.adminDashboard))
	mux.HandleFunc("GET /admin", func(w http.ResponseWriter, r *http.Request) { http.Redirect(w, r, "/admin/", http.StatusFound) })
	mux.HandleFunc("GET /admin/users", s.admin(s.adminUsers))
	mux.HandleFunc("GET /admin/users/{id}", s.admin(s.adminUser))
	mux.HandleFunc("POST /admin/users/{id}", s.admin(s.adminUserAction))
	mux.HandleFunc("GET /admin/invites", s.admin(s.adminInvites))
	mux.HandleFunc("POST /admin/invites", s.admin(s.adminInviteCreate))
	mux.HandleFunc("POST /admin/invites/revoke", s.admin(s.adminInviteRevoke))
	mux.HandleFunc("GET /admin/connections", s.admin(s.adminConnections))
	mux.HandleFunc("GET /admin/settings", s.admin(s.adminSettings))
	mux.HandleFunc("POST /admin/settings", s.admin(s.adminSettingsSave))
	mux.HandleFunc("POST /admin/settings/turn", s.admin(s.adminTURNSave))
	mux.HandleFunc("POST /admin/password", s.admin(s.adminPassword))
	mux.HandleFunc("POST /admin/2fa/setup", s.admin(s.admin2FASetup))
	mux.HandleFunc("POST /admin/2fa/confirm", s.admin(s.admin2FAConfirm))
	mux.HandleFunc("POST /admin/2fa/disable", s.admin(s.admin2FADisable))
}

func adminHeaders(w http.ResponseWriter) {
	h := w.Header()
	// без JavaScript вообще: XSS негде выполниться, даже если что-то просочится в разметку
	h.Set("Content-Security-Policy", "default-src 'none'; style-src 'self'; img-src 'self' data:; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
	h.Set("Cache-Control", "no-store")
	// Не «no-referrer», как у остальных ответов: с ним браузер отправляет формы с «Origin: null», и проверка
	// sameOrigin отвергла бы любой вход и любое действие в панели. «same-origin» — Origin и Referer только своему
	// серверу, чужим сайтам — ничего.
	h.Set("Referrer-Policy", "same-origin")
}

func (s *Server) adminIPAllowed(r *http.Request) bool {
	allow := s.Config().AdminAllowIPs
	if len(allow) == 0 {
		return true
	}
	ip := net.ParseIP(clientIP(r))
	for _, a := range allow {
		if _, n, err := net.ParseCIDR(a); err == nil && ip != nil && n.Contains(ip) {
			return true
		}
		if x := net.ParseIP(a); x != nil && x.Equal(ip) {
			return true
		}
	}
	return false
}

type adminHandler func(w http.ResponseWriter, r *http.Request, p *page)

// admin — проверка сеанса, адреса и CSRF-токена для каждой страницы панели.
func (s *Server) admin(h adminHandler) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		adminHeaders(w)
		if !s.adminIPAllowed(r) {
			http.Error(w, "Доступ к панели с этого адреса запрещён", http.StatusForbidden)
			return
		}
		ck, err := r.Cookie(adminCookie)
		if err != nil || ck.Value == "" || len(ck.Value) > 100 {
			http.Redirect(w, r, "/admin/login", http.StatusSeeOther)
			return
		}
		a, csrf, err := s.store.AdminSession(TokenHash(ck.Value))
		if err != nil {
			http.Redirect(w, r, "/admin/login", http.StatusSeeOther)
			return
		}
		if r.Method == http.MethodPost {
			r.Body = http.MaxBytesReader(w, r.Body, maxBody)
			if err := r.ParseForm(); err != nil || subtle.ConstantTimeCompare([]byte(r.PostFormValue("csrf")), []byte(csrf)) != 1 || !sameOrigin(r) {
				http.Error(w, "Форма устарела — обновите страницу и повторите", http.StatusForbidden)
				return
			}
		}
		p := &page{Admin: a, CSRF: csrf, Server: s.ServerName()}
		switch r.URL.Query().Get("ok") {
		case "saved":
			p.Flash = "Сохранено."
		case "revoked":
			p.Flash = "Приглашение отозвано."
		case "done":
			p.Flash = "Готово."
		}
		h(w, r, p)
	}
}

// sameOrigin — дополнительная защита от CSRF: если браузер прислал Origin или Referer, он должен быть нашим.
// sameOrigin — запрос не пришёл с чужого сайта (дополнительная защита форм панели; основная — токены форм).
// Первым смотрим Sec-Fetch-Site: его ставит сам браузер, страница подделать не может. Origin бывает «null» —
// так браузер скрывает источник (строгие настройки приватности, расширения), и тогда по нему ничего не понять.
func sameOrigin(r *http.Request) bool {
	switch r.Header.Get("Sec-Fetch-Site") {
	case "same-origin", "none":
		return true
	case "same-site", "cross-site":
		return false
	}
	for _, hdr := range []string{"Origin", "Referer"} {
		if v := r.Header.Get(hdr); v != "" && v != "null" {
			u, err := url.Parse(v)
			return err == nil && strings.EqualFold(u.Host, r.Host)
		}
	}
	return true
}

func (s *Server) render(w http.ResponseWriter, name string, p *page) {
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	if err := adminTpl.ExecuteTemplate(w, name, p); err != nil {
		s.log.Error("шаблон панели", "шаблон", name, "err", err)
	}
}

func (s *Server) adminStatic(w http.ResponseWriter, r *http.Request) {
	name := r.PathValue("name")
	var ctype string
	switch name {
	case "admin.css":
		ctype = "text/css; charset=utf-8"
	case "icon.svg":
		ctype = "image/svg+xml"
	default:
		http.NotFound(w, r)
		return
	}
	b, err := webFS.ReadFile("web/" + name)
	if err != nil {
		http.NotFound(w, r)
		return
	}
	w.Header().Set("Content-Type", ctype)
	w.Header().Set("Cache-Control", "max-age=86400")
	_, _ = w.Write(b)
}

// ---------- вход ----------

func (s *Server) adminLoginPage(w http.ResponseWriter, r *http.Request) {
	adminHeaders(w)
	if !s.adminIPAllowed(r) {
		http.Error(w, "Доступ к панели с этого адреса запрещён", http.StatusForbidden)
		return
	}
	s.renderLogin(w, &page{Title: "Вход", Server: s.ServerName()}, http.StatusOK)
}

// renderLogin — страница входа с новым токеном формы (заголовки — до кода ответа).
func (s *Server) renderLogin(w http.ResponseWriter, p *page, status int) {
	p.CSRF = RandomID(24)
	http.SetCookie(w, &http.Cookie{Name: loginCookie, Value: p.CSRF, Path: "/", Secure: true, HttpOnly: true,
		SameSite: http.SameSiteStrictMode, MaxAge: 3600})
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.WriteHeader(status)
	s.render(w, "login", p)
}

// loginTokenOK — токен из формы совпадает с cookie страницы входа.
func loginTokenOK(r *http.Request) bool {
	ck, err := r.Cookie(loginCookie)
	form := r.PostFormValue("csrf")
	return err == nil && len(form) >= 20 && subtle.ConstantTimeCompare([]byte(ck.Value), []byte(form)) == 1
}

func (s *Server) adminLogin(w http.ResponseWriter, r *http.Request) {
	adminHeaders(w)
	if !s.adminIPAllowed(r) {
		http.Error(w, "Доступ к панели с этого адреса запрещён", http.StatusForbidden)
		return
	}
	ip := clientIP(r)
	p := &page{Title: "Вход", Server: s.ServerName()}
	r.Body = http.MaxBytesReader(w, r.Body, maxBody)
	if err := r.ParseForm(); err != nil || !sameOrigin(r) {
		s.log.Info("вход в панель: запрос с чужого сайта отвергнут", "ip", ip, "origin", r.Header.Get("Origin"),
			"sec_fetch_site", r.Header.Get("Sec-Fetch-Site"), "host", r.Host)
		http.Error(w, "Неверный запрос: форма отправлена не со страницы панели", http.StatusBadRequest)
		return
	}
	if !loginTokenOK(r) {
		// страница входа открыта давно, cookie удалены или форма отправлена не с этой страницы
		_, ckErr := r.Cookie(loginCookie)
		s.log.Info("вход в панель: форма без действующего токена", "ip", ip, "cookie", ckErr == nil,
			"поле", r.PostFormValue("csrf") != "")
		p.Error = "Страница входа устарела — введите логин и пароль ещё раз."
		s.renderLogin(w, p, http.StatusBadRequest)
		return
	}
	login := strings.TrimSpace(r.PostFormValue("login"))
	if !s.limAdmin.Allow(ip) || s.lockAdmin.Locked(ip) || s.lockAdmin.Locked("a:"+login) {
		p.Error = "Слишком много попыток. Подождите 15 минут."
		s.renderLogin(w, p, http.StatusTooManyRequests)
		return
	}
	a, err := s.store.AdminByLogin(login)
	hash := dummyHash
	if err == nil {
		hash = a.PassHash
	}
	ok := CheckPassword(r.PostFormValue("password"), hash) && err == nil
	if ok && a.TOTPSecret != "" && !CheckTOTP(a.TOTPSecret, r.PostFormValue("code"), s.now()) {
		ok = false
	}
	if !ok {
		s.lockAdmin.Fail(ip)
		s.lockAdmin.Fail("a:" + login)
		s.log.Info("неудачный вход в панель", "ip", ip)
		p.Error = "Неверный логин, пароль или код."
		s.renderLogin(w, p, http.StatusUnauthorized)
		return
	}
	s.lockAdmin.Success(ip)
	s.lockAdmin.Success("a:" + login)
	token, th := NewToken()
	if err := s.store.CreateAdminSession(th, a.ID, RandomID(24), adminSessionTTL); err != nil {
		http.Error(w, "Ошибка сервера", http.StatusInternalServerError)
		return
	}
	http.SetCookie(w, &http.Cookie{Name: adminCookie, Value: token, Path: "/", Secure: true, HttpOnly: true,
		SameSite: http.SameSiteStrictMode, MaxAge: int(adminSessionTTL.Seconds())})
	s.log.Info("вход в панель", "администратор", a.Login)
	http.Redirect(w, r, "/admin/", http.StatusSeeOther)
}

func (s *Server) adminLogout(w http.ResponseWriter, r *http.Request, p *page) {
	if ck, err := r.Cookie(adminCookie); err == nil {
		_ = s.store.DeleteAdminSession(TokenHash(ck.Value))
	}
	http.SetCookie(w, &http.Cookie{Name: adminCookie, Value: "", Path: "/", Secure: true, HttpOnly: true, SameSite: http.SameSiteStrictMode, MaxAge: -1})
	http.Redirect(w, r, "/admin/login", http.StatusSeeOther)
}

// ---------- состояние ----------

type dashData struct {
	Version, OS, Uptime, RegMode, TLSMode, TURNMode string
	Sys                                             SysInfo
	Users, MaxUsers, Devices, OnlineUsers           int
	OnlineDevices, Conns, PendingLinks              int
	SignalsMin, SignalsTotal                        int64
	DBSize                                          uint64
	CertExpiry                                      string
	CertWarn                                        bool
	TURNAllocs                                      int
	TURNStatus                                      string
	TURNOk                                          bool
}

func (s *Server) adminDashboard(w http.ResponseWriter, r *http.Request, p *page) {
	cfg := s.Config()
	_, ou, od, pend := s.hub.Snapshot()
	dbSize := uint64(max(s.store.DBSize(), 0)) // #nosec G115 -- размер файла неотрицателен
	d := dashData{
		Version: Version, OS: runtime.GOOS + "/" + runtime.GOARCH, Uptime: humanDuration(time.Since(s.started)),
		RegMode: s.RegMode(), TLSMode: cfg.TLS.Mode, TURNMode: cfg.TURN.Mode, Sys: s.collectSysInfo(),
		Users: s.store.CountUsers(), MaxUsers: s.MaxUsers(), Devices: s.store.CountDevices(),
		OnlineUsers: ou, OnlineDevices: od, Conns: s.hub.ConnCount(), PendingLinks: pend,
		SignalsMin: s.sigMin.Load(), SignalsTotal: s.signals.Load(), DBSize: dbSize,
		TURNAllocs: s.turn.Allocations(),
	}
	if exp := s.tls.CertExpiry(cfg.PublicHost); !exp.IsZero() {
		d.CertExpiry = exp.Format("02.01.2006")
		d.CertWarn = time.Until(exp) < 14*24*time.Hour
	} else {
		d.CertExpiry = "нет сведений"
	}
	switch cfg.TURN.Mode {
	case TURNOff:
		d.TURNStatus = "выключен — в части сетей прямое соединение установить не удастся"
	case TURNBuiltin:
		d.TURNStatus, d.TURNOk = "работает (встроенный)", s.turn != nil
		if s.turn == nil {
			d.TURNStatus = "не запущен"
		}
	case TURNExternal:
		hp := net.JoinHostPort(cfg.TURNHost(), strconv.Itoa(cfg.TURN.Port))
		if rtt, err := STUNCheck(hp, 1500*time.Millisecond); err == nil {
			d.TURNStatus, d.TURNOk = fmt.Sprintf("отвечает (%s, %d мс)", hp, rtt.Milliseconds()), true
		} else {
			d.TURNStatus = fmt.Sprintf("не отвечает (%s): %v", hp, err)
		}
	}
	p.Title, p.Nav, p.Data = "Состояние", "dash", d
	s.render(w, "dashboard", p)
}

// ---------- пользователи ----------

func (s *Server) adminUsers(w http.ResponseWriter, r *http.Request, p *page) {
	users, err := s.store.ListUsers()
	if err != nil {
		http.Error(w, "Ошибка сервера", http.StatusInternalServerError)
		return
	}
	online := map[int64]bool{}
	for _, u := range users {
		online[u.ID] = len(s.hub.onlineDevices(u.ID)) > 0
	}
	p.Title, p.Nav = "Пользователи", "users"
	p.Data = map[string]any{"Users": users, "Online": online, "Max": s.MaxUsers()}
	s.render(w, "users", p)
}

func (s *Server) adminUserByPath(r *http.Request) (*User, bool) {
	id, err := strconv.ParseInt(r.PathValue("id"), 10, 64)
	if err != nil {
		return nil, false
	}
	u, err := s.store.UserByID(id)
	return u, err == nil
}

func (s *Server) adminUser(w http.ResponseWriter, r *http.Request, p *page) {
	u, ok := s.adminUserByPath(r)
	if !ok {
		http.NotFound(w, r)
		return
	}
	devs, _ := s.store.DevicesOf(u.ID)
	online := map[string]bool{}
	for _, id := range s.hub.onlineDevices(u.ID) {
		online[id] = true
	}
	p.Title, p.Nav = "Пользователь "+u.Login, "users"
	p.Data = map[string]any{"User": u, "Devices": devs, "Online": online}
	s.render(w, "user", p)
}

func (s *Server) adminUserAction(w http.ResponseWriter, r *http.Request, p *page) {
	u, ok := s.adminUserByPath(r)
	if !ok {
		http.NotFound(w, r)
		return
	}
	back := "/admin/users/" + strconv.FormatInt(u.ID, 10)
	switch r.PostFormValue("action") {
	case "block":
		if err := s.store.SetBlocked(u.ID, true); err == nil {
			s.hub.kickUser(u.ID, "blocked", "")
			s.log.Info("пользователь заблокирован", "логин", u.Login, "администратор", p.Admin.Login)
		}
	case "unblock":
		_ = s.store.SetBlocked(u.ID, false)
		s.log.Info("пользователь разблокирован", "логин", u.Login, "администратор", p.Admin.Login)
	case "delete":
		if r.PostFormValue("confirm") != u.Login {
			p.Title, p.Nav, p.Error = "Пользователь "+u.Login, "users", "Для удаления введите логин пользователя."
			devs, _ := s.store.DevicesOf(u.ID)
			p.Data = map[string]any{"User": u, "Devices": devs, "Online": map[string]bool{}}
			s.render(w, "user", p)
			return
		}
		s.hub.kickUser(u.ID, "deleted", "")
		_ = s.store.DeleteUser(u.ID)
		s.hub.notifyDevicesChanged(u.ID, u.PublicID)
		s.log.Info("пользователь удалён", "логин", u.Login, "администратор", p.Admin.Login)
		http.Redirect(w, r, "/admin/users?ok=done", http.StatusSeeOther)
		return
	case "reset":
		// все устройства потеряны: временный пароль, устройства удаляются, новое устройство станет первым
		temp := RandomID(9)
		h, err := HashPassword(temp)
		if err != nil {
			http.Error(w, "Ошибка сервера", http.StatusInternalServerError)
			return
		}
		s.hub.kickUser(u.ID, "reset", "")
		if err := s.store.ResetAccount(u.ID, h); err != nil {
			http.Error(w, "Ошибка сервера", http.StatusInternalServerError)
			return
		}
		s.hub.notifyDevicesChanged(u.ID, u.PublicID)
		s.log.Info("аккаунт сброшен", "логин", u.Login, "администратор", p.Admin.Login)
		u, _ = s.store.UserByID(u.ID)
		p.Title, p.Nav = "Пользователь "+u.Login, "users"
		p.Flash = "Аккаунт сброшен. Временный пароль показан один раз: " + temp
		p.Data = map[string]any{"User": u, "Devices": []Device{}, "Online": map[string]bool{}, "TempPassword": temp}
		s.render(w, "user", p)
		return
	case "device":
		id := r.PostFormValue("device")
		if d, err := s.store.DeviceByID(id); err == nil && d.UserID == u.ID {
			s.hub.kickDevice(id, "revoked")
			_ = s.store.DeleteDevice(id)
			s.hub.notifyDevicesChanged(u.ID, u.PublicID)
			s.log.Info("устройство удалено администратором", "логин", u.Login, "администратор", p.Admin.Login)
		}
	}
	http.Redirect(w, r, back+"?ok=done", http.StatusSeeOther)
}

// ---------- приглашения ----------

func (s *Server) adminInvites(w http.ResponseWriter, r *http.Request, p *page) {
	inv, _ := s.store.ListInvites()
	ttl, _ := strconv.Atoi(s.store.Setting(SetInviteTTL, "24"))
	p.Title, p.Nav = "Приглашения", "invites"
	p.Data = map[string]any{"Invites": inv, "Now": nowMs(), "TTL": ttl, "Mode": s.RegMode()}
	s.render(w, "invites", p)
}

func (s *Server) adminInviteCreate(w http.ResponseWriter, r *http.Request, p *page) {
	hours, err := strconv.Atoi(r.PostFormValue("hours"))
	if err != nil || hours < 1 || hours > 168 {
		hours = 24
	}
	note := strings.TrimSpace(r.PostFormValue("note"))
	if len([]rune(note)) > 100 {
		note = string([]rune(note)[:100])
	}
	link, err := s.CreateInvite(time.Duration(hours)*time.Hour, note)
	if err != nil {
		http.Error(w, "Ошибка сервера", http.StatusInternalServerError)
		return
	}
	png, _ := qrcode.Encode(link, qrcode.Medium, 320)
	inv, _ := s.store.ListInvites()
	ttl, _ := strconv.Atoi(s.store.Setting(SetInviteTTL, "24"))
	p.Title, p.Nav = "Приглашения", "invites"
	p.Data = map[string]any{"Invites": inv, "Now": nowMs(), "TTL": ttl, "Mode": s.RegMode(), "Link": link, "Hours": hours,
		"QR": template.URL("data:image/png;base64," + base64.StdEncoding.EncodeToString(png))}
	s.log.Info("создано приглашение", "администратор", p.Admin.Login, "часов", hours)
	s.render(w, "invites", p)
}

// CreateInvite создаёт приглашение и возвращает ссылку (используется и командой invite).
func (s *Server) CreateInvite(ttl time.Duration, note string) (string, error) {
	token, th := NewToken()
	if err := s.store.CreateInvite(th, time.Now().Add(ttl), note); err != nil {
		return "", err
	}
	cfg := s.Config()
	fp := ""
	if s.tls != nil {
		fp = s.tls.fp
	} else {
		fp = Fingerprint(cfg)
	}
	return InviteLink(cfg, fp, token), nil
}

func (s *Server) adminInviteRevoke(w http.ResponseWriter, r *http.Request, p *page) {
	_ = s.store.RevokeInvite(r.PostFormValue("id"))
	http.Redirect(w, r, "/admin/invites?ok=revoked", http.StatusSeeOther)
}

// ---------- подключения ----------

func (s *Server) adminConnections(w http.ResponseWriter, r *http.Request, p *page) {
	conns, ou, od, pend := s.hub.Snapshot()
	p.Title, p.Nav = "Подключения", "conns"
	p.Data = map[string]any{"Conns": conns, "Users": ou, "Devices": od, "Pending": pend, "All": s.hub.ConnCount(),
		"SignalsMin": s.sigMin.Load(), "TURNAllocs": s.turn.Allocations()}
	s.render(w, "connections", p)
}

// ---------- настройки ----------

func (s *Server) settingsData() map[string]any {
	cfg := s.Config()
	ttl, _ := strconv.Atoi(s.store.Setting(SetInviteTTL, "24"))
	fp := ""
	if s.tls != nil {
		fp = s.tls.fp
	}
	return map[string]any{"Mode": s.RegMode(), "Max": s.MaxUsers(), "Name": s.ServerName(), "TTL": ttl, "Cfg": cfg,
		"TURNHost": cfg.TURNHost(), "ServerLink": ServerLink(cfg, fp), "FP": fp}
}

func (s *Server) adminSettings(w http.ResponseWriter, r *http.Request, p *page) {
	p.Title, p.Nav, p.Data = "Настройки", "settings", s.settingsData()
	s.render(w, "settings", p)
}

func (s *Server) adminSettingsSave(w http.ResponseWriter, r *http.Request, p *page) {
	mode := r.PostFormValue("reg_mode")
	if mode != RegOpen && mode != RegInvite {
		mode = RegInvite
	}
	max, err := strconv.Atoi(r.PostFormValue("max_users"))
	if err != nil || max < 1 || max > 1000 {
		max = 50
	}
	ttl, err := strconv.Atoi(r.PostFormValue("invite_ttl"))
	if err != nil || ttl < 1 || ttl > 168 {
		ttl = 24
	}
	name := strings.TrimSpace(r.PostFormValue("name"))
	if name == "" || len([]rune(name)) > 40 {
		name = "NetLyro"
	}
	_ = s.store.SetSetting(SetRegMode, mode)
	_ = s.store.SetSetting(SetMaxUsers, strconv.Itoa(max))
	_ = s.store.SetSetting(SetInviteTTL, strconv.Itoa(ttl))
	_ = s.store.SetSetting(SetServerName, name)
	s.log.Info("настройки изменены", "администратор", p.Admin.Login, "регистрация", mode)
	http.Redirect(w, r, "/admin/settings?ok=saved", http.StatusSeeOther)
}

func (s *Server) adminTURNSave(w http.ResponseWriter, r *http.Request, p *page) {
	mode := r.PostFormValue("turn_mode")
	host := strings.TrimSpace(r.PostFormValue("turn_host"))
	port, err := strconv.Atoi(r.PostFormValue("turn_port"))
	if err != nil || port < 1 || port > 65535 {
		port = 3478
	}
	secret := strings.TrimSpace(r.PostFormValue("turn_secret"))
	err = s.updateConfig(func(c *Config) {
		c.TURN.Mode, c.TURN.Host, c.TURN.Port = mode, host, port
		if secret != "" {
			c.TURN.Secret = secret
		}
		if c.TURN.Secret == "" && mode != TURNOff {
			c.TURN.Secret = RandomID(32)
		}
	})
	if err != nil {
		p.Title, p.Nav, p.Data, p.Error = "Настройки", "settings", s.settingsData(), err.Error()
		s.render(w, "settings", p)
		return
	}
	s.log.Info("настройки TURN изменены", "администратор", p.Admin.Login, "режим", mode)
	p.Title, p.Nav, p.Data = "Настройки", "settings", s.settingsData()
	p.Flash = "Сохранено. Если включили, выключили встроенный TURN или сменили его порт — перезапустите службу NetLyro."
	s.render(w, "settings", p)
}

func (s *Server) adminPassword(w http.ResponseWriter, r *http.Request, p *page) {
	p.Title, p.Nav, p.Data = "Настройки", "settings", s.settingsData()
	if !CheckPassword(r.PostFormValue("old"), p.Admin.PassHash) {
		p.Error = "Неверный текущий пароль."
	} else if np := r.PostFormValue("new"); np != r.PostFormValue("new2") {
		p.Error = "Новые пароли не совпадают."
	} else if err := ValidatePassword(np); err != nil || len([]rune(np)) < 12 {
		p.Error = "Пароль администратора — не короче 12 символов."
	} else if h, err := HashPassword(np); err == nil {
		_ = s.store.SetAdminPassword(p.Admin.ID, h)
		_ = s.store.DeleteAdminSessions(p.Admin.ID)
		s.log.Info("пароль администратора изменён", "администратор", p.Admin.Login)
		http.Redirect(w, r, "/admin/login", http.StatusSeeOther)
		return
	}
	s.render(w, "settings", p)
}

func (s *Server) admin2FASetup(w http.ResponseWriter, r *http.Request, p *page) {
	secret := NewTOTPSecret()
	uri := TOTPURI(secret, p.Admin.Login, "NetLyro "+s.ServerName())
	png, _ := qrcode.Encode(uri, qrcode.Medium, 280)
	p.Title, p.Nav = "Двухфакторный вход", "settings"
	p.Data = map[string]any{"Secret": secret, "QR": template.URL("data:image/png;base64," + base64.StdEncoding.EncodeToString(png))}
	s.render(w, "totp", p)
}

func (s *Server) admin2FAConfirm(w http.ResponseWriter, r *http.Request, p *page) {
	secret := r.PostFormValue("secret")
	if len(secret) != 32 || !CheckTOTP(secret, r.PostFormValue("code"), s.now()) {
		png, _ := qrcode.Encode(TOTPURI(secret, p.Admin.Login, "NetLyro "+s.ServerName()), qrcode.Medium, 280)
		p.Title, p.Nav, p.Error = "Двухфакторный вход", "settings", "Код не подошёл. Проверьте время на телефоне и введите новый код."
		p.Data = map[string]any{"Secret": secret, "QR": template.URL("data:image/png;base64," + base64.StdEncoding.EncodeToString(png))}
		s.render(w, "totp", p)
		return
	}
	_ = s.store.SetAdminTOTP(p.Admin.ID, secret)
	s.log.Info("двухфакторный вход включён", "администратор", p.Admin.Login)
	http.Redirect(w, r, "/admin/settings?ok=saved", http.StatusSeeOther)
}

func (s *Server) admin2FADisable(w http.ResponseWriter, r *http.Request, p *page) {
	if !CheckPassword(r.PostFormValue("password"), p.Admin.PassHash) {
		p.Title, p.Nav, p.Data, p.Error = "Настройки", "settings", s.settingsData(), "Неверный пароль."
		s.render(w, "settings", p)
		return
	}
	_ = s.store.SetAdminTOTP(p.Admin.ID, "")
	s.log.Info("двухфакторный вход выключен", "администратор", p.Admin.Login)
	http.Redirect(w, r, "/admin/settings?ok=saved", http.StatusSeeOther)
}
