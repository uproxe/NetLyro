package server

import (
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"time"
)

const maxBody = 64 << 10

func (s *Server) routesAPI(mux *http.ServeMux) {
	mux.HandleFunc("GET /api/v1/info", s.apiInfo)
	mux.HandleFunc("POST /api/v1/register", s.apiRegister)
	mux.HandleFunc("POST /api/v1/login", s.apiLogin)
	mux.HandleFunc("POST /api/v1/link/start", s.apiLinkStart)
	mux.HandleFunc("POST /api/v1/recover", s.apiRecover)
	mux.HandleFunc("POST /api/v1/invite/check", s.apiInviteCheck)
	mux.HandleFunc("GET /api/v1/ws", s.handleWS)
}

// clientIP — адрес клиента. Сервер сам принимает TLS, прокси перед ним не предполагается,
// поэтому заголовкам X-Forwarded-For не доверяем.
func clientIP(r *http.Request) string {
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func writeErr(w http.ResponseWriter, status int, code, msg string) {
	writeJSON(w, status, map[string]string{"error": code, "message": msg})
}

// readJSON читает тело запроса (не больше 64 КБ) и проверяет общий лимит запросов с IP.
func (s *Server) readJSON(w http.ResponseWriter, r *http.Request, v any) bool {
	if !s.limAPI.Allow("api:" + clientIP(r)) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много запросов, попробуйте позже")
		return false
	}
	r.Body = http.MaxBytesReader(w, r.Body, maxBody)
	dec := json.NewDecoder(r.Body)
	dec.DisallowUnknownFields()
	if err := dec.Decode(v); err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, "неверный запрос")
		return false
	}
	return true
}

// apiInfo — что нужно клиенту до входа: название, версия протокола, режим регистрации.
func (s *Server) apiInfo(w http.ResponseWriter, r *http.Request) {
	if !s.limAPI.Allow("api:" + clientIP(r)) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много запросов")
		return
	}
	cfg := s.Config()
	writeJSON(w, http.StatusOK, map[string]any{
		"name":         s.ServerName(),
		"version":      Version,
		"proto":        ProtoVersion,
		"registration": s.RegMode(),
		"turn":         cfg.TURN.Mode != TURNOff,
	})
}

type registerReq struct {
	Login      string   `json:"login"`
	Password   string   `json:"password"`
	Invite     string   `json:"invite,omitempty"`
	AccountKey string   `json:"account_key"`
	Device     DeviceIn `json:"device"`
	List       string   `json:"list"`
	Sig        string   `json:"sig"`
}

// checkFirstDevice проверяет ключ аккаунта, устройство и список из одного этого устройства.
func checkFirstDevice(login, accountKey string, din DeviceIn, list, sig string) (Device, *DeviceList, []byte, error) {
	if err := ValidAccountKey(accountKey); err != nil {
		return Device{}, nil, nil, errors.New("неверный ключ аккаунта")
	}
	dev, err := din.ToDevice()
	if err != nil {
		return Device{}, nil, nil, err
	}
	dl, raw, err := ParseDeviceList(list, sig, accountKey, login)
	if err != nil {
		return Device{}, nil, nil, err
	}
	if len(dl.Devices) != 1 || dl.Devices[0].ID != dev.ID || dl.Devices[0].Curve != dev.Curve || dl.Devices[0].Ed != dev.Ed {
		return Device{}, nil, nil, errors.New("в списке должно быть только это устройство")
	}
	return dev, dl, raw, nil
}

func (s *Server) apiRegister(w http.ResponseWriter, r *http.Request) {
	ip := clientIP(r)
	var req registerReq
	if !s.readJSON(w, r, &req) {
		return
	}
	if !s.limRegister.Allow(ip) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много регистраций с этого адреса, попробуйте позже")
		return
	}
	login := NormalizeLogin(req.Login)
	if err := ValidateLogin(login); err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, err.Error())
		return
	}
	if err := ValidatePassword(req.Password); err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, err.Error())
		return
	}
	var inviteHash []byte
	if s.RegMode() == RegInvite {
		if req.Invite == "" {
			writeErr(w, http.StatusForbidden, "invite_required", "регистрация только по приглашению")
			return
		}
		inviteHash = TokenHash(req.Invite)
	}
	dev, dl, raw, err := checkFirstDevice(login, req.AccountKey, req.Device, req.List, req.Sig)
	if err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, err.Error())
		return
	}
	if s.hub.pendingDeviceID(dev.ID) {
		writeErr(w, http.StatusConflict, ErrCodeConflict, ErrDeviceIDTaken.Error())
		return
	}
	hash, err := HashPassword(req.Password)
	if err != nil {
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	u, err := s.store.CreateUser(NewAccount{Login: login, PassHash: hash, AccountKey: req.AccountKey, Device: dev,
		List: raw, ListSig: req.Sig, ListVer: dl.Version, InviteHash: inviteHash, MaxUsers: s.MaxUsers()})
	switch {
	case errors.Is(err, ErrInviteInvalid):
		writeErr(w, http.StatusForbidden, "invite_invalid", "приглашение недействительно: истекло, отозвано или уже использовано")
		return
	case errors.Is(err, ErrLoginTaken):
		writeErr(w, http.StatusConflict, "login_taken", "этот логин уже занят")
		return
	case errors.Is(err, ErrUserLimit):
		writeErr(w, http.StatusForbidden, ErrCodeLimit, "на сервере больше нет мест для новых аккаунтов")
		return
	case errors.Is(err, ErrDeviceIDTaken):
		writeErr(w, http.StatusConflict, ErrCodeConflict, err.Error())
		return
	case err != nil:
		s.log.Error("регистрация", "err", err)
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	token, th := NewToken()
	if err := s.store.CreateSession(th, dev.ID); err != nil {
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	s.log.Info("новый аккаунт", "логин", u.Login, "по_приглашению", inviteHash != nil)
	writeJSON(w, http.StatusOK, map[string]any{"token": token, "device_id": dev.ID, "user": map[string]any{"id": u.PublicID, "login": u.Login}})
}

// checkCredentials проверяет пароль с защитой от перебора (по логину и по IP).
// Возвращает пользователя или пишет ошибку в ответ.
func (s *Server) checkCredentials(w http.ResponseWriter, r *http.Request, loginRaw, password string) *User {
	ip := clientIP(r)
	login := NormalizeLogin(loginRaw)
	if !s.limAuth.Allow(ip) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много попыток, попробуйте позже")
		return nil
	}
	if s.lockLogin.Locked(login) || s.lockIP.Locked(ip) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много неудачных попыток входа, подождите 15 минут")
		return nil
	}
	u, err := s.store.UserByLogin(login)
	hash := dummyHash
	if err == nil {
		hash = u.PassHash
	}
	if !CheckPassword(password, hash) || err != nil {
		s.lockLogin.Fail(login)
		s.lockIP.Fail(ip)
		writeErr(w, http.StatusUnauthorized, "bad_credentials", "неверный логин или пароль")
		return nil
	}
	if u.Blocked {
		writeErr(w, http.StatusForbidden, "blocked", "аккаунт заблокирован администратором")
		return nil
	}
	s.lockLogin.Success(login)
	return u
}

type loginReq struct {
	Login    string `json:"login"`
	Password string `json:"password"`
	DeviceID string `json:"device_id"`
	TS       int64  `json:"ts"`
	Sig      string `json:"sig"`
}

// apiLogin — повторный вход уже подтверждённого устройства: пароль + подпись ключом устройства.
func (s *Server) apiLogin(w http.ResponseWriter, r *http.Request) {
	var req loginReq
	if !s.readJSON(w, r, &req) {
		return
	}
	u := s.checkCredentials(w, r, req.Login, req.Password)
	if u == nil {
		return
	}
	if u.ResetPending {
		writeErr(w, http.StatusConflict, "recover_required", "аккаунт сброшен администратором: подключите это устройство как первое")
		return
	}
	dev, err := s.store.DeviceByID(req.DeviceID)
	if err != nil || dev.UserID != u.ID {
		writeErr(w, http.StatusForbidden, "unknown_device", "это устройство не подтверждено — добавьте его через доверенное устройство")
		return
	}
	now := s.now().Unix()
	if req.TS < now-300 || req.TS > now+300 {
		writeErr(w, http.StatusBadRequest, "clock", "время на устройстве отличается от сервера больше чем на 5 минут")
		return
	}
	if !VerifySig(dev.Ed, req.Sig, LoginMessage(u.Login, dev.ID, req.TS)) {
		writeErr(w, http.StatusForbidden, "bad_signature", "подпись устройства не сходится")
		return
	}
	if !s.usedSigs.use(req.Sig, s.now()) {
		writeErr(w, http.StatusForbidden, "replay", "этот запрос входа уже использован")
		return
	}
	token, th := NewToken()
	if err := s.store.CreateSession(th, dev.ID); err != nil {
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"token": token, "device_id": dev.ID, "must_change_password": u.PassMustChange,
		"user": map[string]any{"id": u.PublicID, "login": u.Login}})
}

type linkStartReq struct {
	Login    string   `json:"login"`
	Password string   `json:"password"`
	Device   DeviceIn `json:"device"`
}

// apiLinkStart — новое устройство просит доступ к аккаунту. Пароль нужен, но устройство
// станет доверенным только после подтверждения существующим доверенным устройством.
func (s *Server) apiLinkStart(w http.ResponseWriter, r *http.Request) {
	var req linkStartReq
	if !s.readJSON(w, r, &req) {
		return
	}
	u := s.checkCredentials(w, r, req.Login, req.Password)
	if u == nil {
		return
	}
	if u.ResetPending {
		writeErr(w, http.StatusConflict, "recover_required", "аккаунт сброшен администратором: подключите это устройство как первое")
		return
	}
	dev, err := req.Device.ToDevice()
	if err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, err.Error())
		return
	}
	devs, _ := s.store.DevicesOf(u.ID)
	if len(devs) >= MaxDevicesPerUser {
		writeErr(w, http.StatusForbidden, ErrCodeLimit, ErrDeviceLimit.Error())
		return
	}
	if s.store.DeviceExists(dev.ID) || s.hub.pendingDeviceID(dev.ID) {
		writeErr(w, http.StatusConflict, ErrCodeConflict, ErrDeviceIDTaken.Error())
		return
	}
	secret := RandomID(32)
	l := &Link{ID: RandomID(16), secretHash: TokenHash(secret), UserID: u.ID, Login: u.Login, Device: dev, Created: time.Now()}
	if !s.hub.addLink(l) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeLimit, "слишком много запросов на добавление устройств, подождите")
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{"link_id": l.ID, "secret": secret, "expires_in": int(linkTTL.Seconds()),
		"trusted_online": len(s.hub.onlineDevices(u.ID))})
}

type recoverReq struct {
	Login      string   `json:"login"`
	Password   string   `json:"password"`
	AccountKey string   `json:"account_key"`
	Device     DeviceIn `json:"device"`
	List       string   `json:"list"`
	Sig        string   `json:"sig"`
}

// apiRecover — первое устройство после сброса аккаунта администратором (все устройства потеряны).
func (s *Server) apiRecover(w http.ResponseWriter, r *http.Request) {
	var req recoverReq
	if !s.readJSON(w, r, &req) {
		return
	}
	u := s.checkCredentials(w, r, req.Login, req.Password)
	if u == nil {
		return
	}
	if !u.ResetPending {
		writeErr(w, http.StatusForbidden, "not_reset", "аккаунт не сброшен: добавьте устройство через доверенное устройство")
		return
	}
	dev, dl, raw, err := checkFirstDevice(u.Login, req.AccountKey, req.Device, req.List, req.Sig)
	if err != nil {
		writeErr(w, http.StatusBadRequest, ErrCodeBadRequest, err.Error())
		return
	}
	if err := s.store.RecoverAccount(u.ID, req.AccountKey, dev, raw, req.Sig, dl.Version); err != nil {
		if errors.Is(err, ErrDeviceIDTaken) || errors.Is(err, ErrNotResetPending) {
			writeErr(w, http.StatusConflict, ErrCodeConflict, err.Error())
			return
		}
		s.log.Error("восстановление аккаунта", "err", err)
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	token, th := NewToken()
	if err := s.store.CreateSession(th, dev.ID); err != nil {
		writeErr(w, http.StatusInternalServerError, ErrCodeInternal, "ошибка сервера")
		return
	}
	s.hub.notifyDevicesChanged(u.ID, u.PublicID)
	writeJSON(w, http.StatusOK, map[string]any{"token": token, "device_id": dev.ID, "must_change_password": true,
		"user": map[string]any{"id": u.PublicID, "login": u.Login}})
}

// apiInviteCheck — клиент проверяет ссылку-приглашение до того, как показать форму регистрации.
func (s *Server) apiInviteCheck(w http.ResponseWriter, r *http.Request) {
	var req struct {
		Token string `json:"token"`
	}
	if !s.readJSON(w, r, &req) {
		return
	}
	if !s.limAuth.Allow(clientIP(r)) {
		writeErr(w, http.StatusTooManyRequests, ErrCodeRateLimited, "слишком много запросов")
		return
	}
	valid := req.Token != "" && len(req.Token) <= 100 && s.store.InviteValid(TokenHash(req.Token))
	writeJSON(w, http.StatusOK, map[string]any{"valid": valid})
}
