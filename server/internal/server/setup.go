package server

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"golang.org/x/term"
)

// SetupOptions — ответы мастера. Пустые поля в интерактивном режиме спрашиваются.
type SetupOptions struct {
	Host, Listen, TLSMode, CertFile, KeyFile, ACMEEmail string
	RegMode, AdminLogin, AdminPassword                  string
	TURNMode, TURNHost, TURNPublicIP                    string
	TURNPort                                            int
	AllowPrivatePeers                                   bool
	NonInteractive, Force                               bool
}

type wizard struct {
	in  *bufio.Reader
	out io.Writer
	opt SetupOptions
}

func (w *wizard) say(format string, a ...any) { fmt.Fprintf(w.out, format+"\n", a...) }

func (w *wizard) ask(prompt, def string) string {
	if w.opt.NonInteractive {
		return def
	}
	if def != "" {
		fmt.Fprintf(w.out, "%s [%s]: ", prompt, def)
	} else {
		fmt.Fprintf(w.out, "%s: ", prompt)
	}
	line, _ := w.in.ReadString('\n')
	line = strings.TrimSpace(line)
	if line == "" {
		return def
	}
	return line
}

func (w *wizard) choose(prompt string, options []string, def int) int {
	if w.opt.NonInteractive {
		return def
	}
	w.say("%s", prompt)
	for i, o := range options {
		w.say("  %d) %s", i+1, o)
	}
	for {
		v := w.ask("Номер", strconv.Itoa(def+1))
		n, err := strconv.Atoi(v)
		if err == nil && n >= 1 && n <= len(options) {
			return n - 1
		}
		w.say("Введите число от 1 до %d.", len(options))
	}
}

func (w *wizard) password(prompt string) string {
	fmt.Fprintf(w.out, "%s: ", prompt)
	if f, ok := w.out.(*os.File); ok && term.IsTerminal(int(os.Stdin.Fd())) && f != nil {
		b, err := term.ReadPassword(int(os.Stdin.Fd()))
		fmt.Fprintln(w.out)
		if err == nil {
			return string(b)
		}
	}
	line, _ := w.in.ReadString('\n')
	return strings.TrimRight(line, "\r\n")
}

// RunSetup — мастер первоначальной настройки (запускается установщиком в консоли сервера).
// Почему не веб-страница: до создания администратора ею мог бы воспользоваться кто угодно.
func RunSetup(dataDir string, in io.Reader, out io.Writer, opt SetupOptions) error {
	w := &wizard{in: bufio.NewReader(in), out: out, opt: opt}
	if ConfigExists(dataDir) && !opt.Force {
		if opt.NonInteractive || strings.ToLower(w.ask("Сервер уже настроен. Настроить заново? Аккаунты сохранятся (да/нет)", "нет")) != "да" {
			return errors.New("настройка отменена: сервер уже настроен")
		}
	}
	cfg := DefaultConfig(dataDir)
	w.say("\nНастройка сервера NetLyro\n")

	// 1. Адрес
	w.say("Шаг 1 из 6. Адрес сервера — домен или внешний IP, по которому к нему будут подключаться.")
	if ips := localIPs(); len(ips) > 0 {
		w.say("Адреса этого компьютера: %s", strings.Join(ips, ", "))
	}
	host := opt.Host
	for {
		host = strings.TrimSpace(strings.ToLower(w.ask("Домен или IP", host)))
		if host != "" && !strings.ContainsAny(host, "/: ") || net.ParseIP(host) != nil {
			break
		}
		if opt.NonInteractive {
			return errors.New("укажите адрес сервера (--host)")
		}
		w.say("Нужен домен (например, chat.example.ru) или IP без http:// и порта.")
	}
	cfg.PublicHost = host
	isIP := net.ParseIP(host) != nil
	if opt.Listen != "" {
		cfg.Listen = opt.Listen
	}
	for {
		listen := NormalizeListen(w.ask("Порт HTTPS (номер, например 443 или 10443)", strings.TrimPrefix(cfg.Listen, ":")))
		err := checkListen(listen)
		if err == nil || opt.NonInteractive {
			cfg.Listen = listen // без вопросов занятость порта покажет проверка сети в шаге 6
			break
		}
		w.say("%v", err)
	}

	// 2. HTTPS
	w.say("\nШаг 2 из 6. HTTPS.")
	modes := []string{TLSModeACME, TLSModeFiles, TLSModeSelf}
	def := 0
	if isIP {
		def = 2
	}
	if opt.TLSMode != "" {
		for i, m := range modes {
			if m == opt.TLSMode {
				def = i
			}
		}
	}
	cfg.TLS.Mode = modes[w.choose("Сертификат:", []string{
		"Let's Encrypt — бесплатно и автоматически, нужен домен и открытый порт 443",
		"Свои файлы сертификата и ключа",
		"Самоподписанный — для работы по IP; приложение проверит отпечаток из ссылки-приглашения",
	}, def)]
	switch cfg.TLS.Mode {
	case TLSModeACME:
		if isIP {
			return errors.New("сертификат Let's Encrypt на IP в этом режиме не выдаётся — выберите самоподписанный")
		}
		cfg.TLS.ACMEEmail = w.ask("Почта для уведомлений Let's Encrypt (можно пусто)", opt.ACMEEmail)
		cfg.HTTPRedirect = ""
	case TLSModeFiles:
		cfg.TLS.CertFile = w.ask("Путь к сертификату (fullchain.pem)", opt.CertFile)
		cfg.TLS.KeyFile = w.ask("Путь к ключу (privkey.pem)", opt.KeyFile)
	}

	// 3. Регистрация
	w.say("\nШаг 3 из 6. Регистрация пользователей.")
	regDef := 0
	if opt.RegMode == RegOpen {
		regDef = 1
	}
	regMode := []string{RegInvite, RegOpen}[w.choose("Кто может создать аккаунт:", []string{
		"Только по приглашениям (рекомендуется) — ссылка или QR-код из панели",
		"Любой, кто знает адрес сервера",
	}, regDef)]

	// 4. Администратор
	w.say("\nШаг 4 из 6. Администратор панели (https://%s/admin).", cfg.PublicAddr())
	login := strings.TrimSpace(w.ask("Логин администратора", firstNonEmpty(opt.AdminLogin, "admin")))
	if login == "" || len(login) > 64 {
		return errors.New("неверный логин администратора")
	}
	pass := opt.AdminPassword
	for pass == "" {
		if opt.NonInteractive {
			return errors.New("укажите пароль администратора (переменная NETLYRO_ADMIN_PASSWORD)")
		}
		p1 := w.password("Пароль (от 12 символов)")
		if len([]rune(p1)) < 12 {
			w.say("Слишком короткий.")
			continue
		}
		if p1 != w.password("Ещё раз") {
			w.say("Пароли не совпадают.")
			continue
		}
		pass = p1
	}
	if len([]rune(pass)) < 12 || len(pass) > 256 {
		return errors.New("пароль администратора — от 12 символов")
	}

	// 5. STUN и TURN
	w.say("\nШаг 5 из 6. STUN и TURN — резервный канал, когда устройства не могут соединиться напрямую.")
	tmodes := []string{TURNBuiltin, TURNExternal, TURNOff}
	tdef := 0
	for i, m := range tmodes {
		if m == opt.TURNMode {
			tdef = i
		}
	}
	cfg.TURN.Mode = tmodes[w.choose("TURN:", []string{
		"Встроенный — ничего ставить не нужно (порты 3478 и 49160–49199)",
		"Отдельный Coturn — на этом или другом сервере (покажу готовые настройки)",
		"Без TURN — в части сетей соединение не установится",
	}, tdef)]
	cfg.TURN.Secret = RandomID(32)
	if opt.TURNPort != 0 {
		cfg.TURN.Port = opt.TURNPort
	}
	if cfg.TURN.Mode == TURNExternal {
		cfg.TURN.Host = w.ask("Адрес Coturn (пусто — этот сервер)", opt.TURNHost)
	}
	if cfg.TURN.Mode == TURNBuiltin {
		cfg.TURN.PublicIP = opt.TURNPublicIP
		cfg.TURN.AllowPrivatePeers = opt.AllowPrivatePeers
		if cfg.TURN.PublicIP == "" && !isIP {
			if ip, err := relayIP(cfg); err == nil {
				cfg.TURN.PublicIP = w.ask("Внешний IPv4 сервера для TURN", ip.String())
			}
		}
	}
	if err := cfg.Validate(); err != nil {
		return err
	}

	// 6. Проверка сети
	w.say("\nШаг 6 из 6. Проверка сети.")
	for _, line := range CheckNetwork(cfg) {
		w.say("  %s", line)
	}

	// Сохранение
	if err := cfg.Save(); err != nil {
		return fmt.Errorf("запись настроек: %w", err)
	}
	st, err := OpenStore(dataDir)
	if err != nil {
		return err
	}
	defer st.Close()
	_ = st.SetSetting(SetRegMode, regMode)
	if st.Setting(SetMaxUsers, "") == "" {
		_ = st.SetSetting(SetMaxUsers, "50")
	}
	h, err := HashPassword(pass)
	if err != nil {
		return err
	}
	if err := st.CreateAdmin(login, h); err != nil {
		return err
	}
	fp := ""
	if cfg.TLS.Mode == TLSModeSelf {
		c, err := LoadOrCreateSelfSigned(dataDir, cfg.PublicHost)
		if err != nil {
			return err
		}
		fp = SPKIFingerprint(c)
	}
	if cfg.TURN.Mode == TURNExternal {
		path := filepath.Join(dataDir, "turnserver.conf.example")
		if err := os.WriteFile(path, []byte(CoturnConfig(cfg)), 0o600); err == nil {
			w.say("\nНастройки для Coturn записаны в %s — скопируйте их в /etc/turnserver.conf на сервере TURN.", path)
		}
	}
	w.say("\nГотово. Настройки: %s", configPath(dataDir))
	w.say("Панель: https://%s/admin (логин %s)", cfg.PublicAddr(), login)
	if fp != "" {
		w.say("Отпечаток сертификата (приложение сверит его по ссылке-приглашению): %s", fp)
	}
	w.say("Ссылка на сервер: %s", ServerLink(cfg, fp))
	w.say("Приглашение можно создать в панели или командой: netlyro-server invite")
	return nil
}

func firstNonEmpty(a ...string) string {
	for _, s := range a {
		if s != "" {
			return s
		}
	}
	return ""
}

func localIPs() []string {
	var out []string
	addrs, _ := net.InterfaceAddrs()
	for _, a := range addrs {
		if n, ok := a.(*net.IPNet); ok && !n.IP.IsLoopback() && !n.IP.IsLinkLocalUnicast() {
			out = append(out, n.IP.String())
		}
	}
	return out
}

// NormalizeListen превращает ответ «9443» в «:9443» (все адреса); «адрес:порт» оставляет как есть.
func NormalizeListen(s string) string {
	s = strings.TrimSpace(s)
	if _, err := strconv.Atoi(s); err == nil {
		return ":" + s
	}
	return s
}

// checkListen — порт указан верно и свободен (его не слушает другая программа, например nginx или VPN).
func checkListen(listen string) error {
	_, port, err := net.SplitHostPort(listen)
	if n, perr := strconv.Atoi(port); err != nil || perr != nil || n < 1 || n > 65535 {
		return fmt.Errorf("неверный порт %q: нужен номер от 1 до 65535, например 10443", listen)
	}
	ln, err := net.Listen("tcp", listen)
	if err != nil {
		return fmt.Errorf("порт %s занят другой программой или нет прав (%v); выберите другой — проверить: ss -tlnp | grep ':%s '", port, err, port)
	}
	ln.Close()
	return nil
}

// CheckNetwork проверяет, свободны ли порты и куда указывает домен. Возвращает строки отчёта.
func CheckNetwork(cfg Config) []string {
	var out []string
	if ln, err := net.Listen("tcp", cfg.Listen); err == nil {
		ln.Close()
		out = append(out, "✓ порт HTTPS "+cfg.Listen+" свободен")
	} else {
		out = append(out, "✗ порт HTTPS "+cfg.Listen+" занят или нет прав: "+err.Error())
	}
	if cfg.TURN.Mode == TURNBuiltin {
		p := ":" + strconv.Itoa(cfg.TURN.Port)
		if c, err := net.ListenPacket("udp4", p); err == nil {
			c.Close()
			out = append(out, "✓ порт TURN "+strconv.Itoa(cfg.TURN.Port)+"/udp свободен")
		} else {
			out = append(out, "✗ порт TURN "+strconv.Itoa(cfg.TURN.Port)+"/udp занят: "+err.Error())
		}
		if l, err := net.Listen("tcp4", p); err == nil {
			l.Close()
			out = append(out, "✓ порт TURN "+strconv.Itoa(cfg.TURN.Port)+"/tcp свободен")
		} else {
			out = append(out, "✗ порт TURN "+strconv.Itoa(cfg.TURN.Port)+"/tcp занят: "+err.Error())
		}
	}
	if cfg.TURN.Mode == TURNExternal {
		hp := net.JoinHostPort(cfg.TURNHost(), strconv.Itoa(cfg.TURN.Port))
		if rtt, err := STUNCheck(hp, 2*time.Second); err == nil {
			out = append(out, fmt.Sprintf("✓ TURN %s отвечает (%d мс)", hp, rtt.Milliseconds()))
		} else {
			out = append(out, "! TURN "+hp+" пока не отвечает — настройте Coturn по файлу-примеру")
		}
	}
	if net.ParseIP(cfg.PublicHost) == nil {
		ips, err := net.LookupHost(cfg.PublicHost)
		if err != nil {
			out = append(out, "✗ домен "+cfg.PublicHost+" не находится в DNS — добавьте A-запись на IP сервера")
		} else {
			local := map[string]bool{}
			for _, ip := range localIPs() {
				local[ip] = true
			}
			match := false
			for _, ip := range ips {
				if local[ip] {
					match = true
				}
			}
			if match {
				out = append(out, "✓ домен указывает на этот сервер ("+strings.Join(ips, ", ")+")")
			} else {
				out = append(out, "! домен указывает на "+strings.Join(ips, ", ")+" — это не адрес сетевой карты; нормально, если сервер за NAT провайдера")
			}
		}
	}
	out = append(out, "Откройте в брандмауэре: "+strings.Join(FirewallPorts(cfg), ", "))
	return out
}

// FirewallPorts — какие порты нужно открыть.
func FirewallPorts(cfg Config) []string {
	ports := []string{strconv.Itoa(cfg.PublicPort()) + "/tcp"}
	if cfg.HTTPRedirect != "" {
		_, p, _ := net.SplitHostPort(cfg.HTTPRedirect)
		ports = append(ports, p+"/tcp")
	}
	if cfg.TURN.Mode == TURNBuiltin {
		ports = append(ports, fmt.Sprintf("%d/udp", cfg.TURN.Port), fmt.Sprintf("%d/tcp", cfg.TURN.Port),
			fmt.Sprintf("%d-%d/udp", cfg.TURN.RelayMinPort, cfg.TURN.RelayMaxPort))
	}
	return ports
}

// CoturnConfig — готовый turnserver.conf под NetLyro: временные учётные данные,
// запрет ретрансляции во внутренние сети, пределы на пользователя и общий объём.
func CoturnConfig(cfg Config) string {
	return fmt.Sprintf(`# turnserver.conf для NetLyro (создан netlyro-server setup)
listening-port=%d
fingerprint
use-auth-secret
static-auth-secret=%s
realm=%s
# порты ретрансляции: 40 портов хватает примерно на 20 одновременных соединений
min-port=49160
max-port=49199
# пределы: выделений на пользователя, всего, скорость на сеанс (байт/с, 0 — без предела)
user-quota=4
total-quota=60
max-bps=0
stale-nonce=600
# запрет ретрансляции во внутренние и служебные сети
no-multicast-peers
denied-peer-ip=0.0.0.0-0.255.255.255
denied-peer-ip=10.0.0.0-10.255.255.255
denied-peer-ip=100.64.0.0-100.127.255.255
denied-peer-ip=127.0.0.0-127.255.255.255
denied-peer-ip=169.254.0.0-169.254.255.255
denied-peer-ip=172.16.0.0-172.31.255.255
denied-peer-ip=192.0.0.0-192.0.0.255
denied-peer-ip=192.0.2.0-192.0.2.255
denied-peer-ip=192.88.99.0-192.88.99.255
denied-peer-ip=192.168.0.0-192.168.255.255
denied-peer-ip=198.18.0.0-198.19.255.255
denied-peer-ip=198.51.100.0-198.51.100.255
denied-peer-ip=203.0.113.0-203.0.113.255
denied-peer-ip=240.0.0.0-255.255.255.255
denied-peer-ip=::1
denied-peer-ip=fc00::-fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff
denied-peer-ip=fe80::-febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff
# без консоли управления и без TLS-портов (трафик и так зашифрован DTLS/SRTP)
no-cli
no-tls
no-dtls
# минимум журналов
simple-log
`, cfg.TURN.Port, cfg.TURN.Secret, cfg.TURN.Realm)
}
