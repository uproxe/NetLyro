package server

import (
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
)

// Version задаётся при сборке: -ldflags "-X github.com/uproxe/NetLyro/server/internal/server.Version=0.1.0".
var Version = "dev"

// Режимы TLS.
const (
	TLSModeACME  = "acme"  // сертификат Let's Encrypt, нужен домен
	TLSModeFiles = "files" // свои файлы сертификата и ключа
	TLSModeSelf  = "self"  // самоподписанный сертификат, клиент сверяет отпечаток из ссылки
)

// TLSConfig — настройки HTTPS.
type TLSConfig struct {
	Mode      string `json:"mode"`
	CertFile  string `json:"cert_file,omitempty"`
	KeyFile   string `json:"key_file,omitempty"`
	ACMEEmail string `json:"acme_email,omitempty"`
}

// Режимы TURN.
const (
	TURNOff      = "off"      // без TURN: в части сетей (строгий NAT, корпоративные сети) соединение не установится
	TURNBuiltin  = "builtin"  // TURN внутри netlyro-server (работает и на Windows Server)
	TURNExternal = "external" // отдельный TURN, обычно Coturn, на этом же или другом сервере
)

// TURNConfig — резервная ретрансляция для случаев, когда прямое соединение невозможно.
// Учётные данные клиентам выдаются временные (HMAC от общего секрета, схема «TURN REST API»):
// их понимают и Coturn (use-auth-secret), и встроенный TURN.
type TURNConfig struct {
	Mode string `json:"mode"`
	// Secret — общий секрет. Для Coturn это static-auth-secret в turnserver.conf.
	Secret string `json:"secret,omitempty"`
	// Host — адрес TURN для клиентов; пусто — public_host.
	Host string `json:"host,omitempty"`
	// Port — порт TURN и STUN (UDP и TCP), по умолчанию 3478.
	Port  int    `json:"port"`
	Realm string `json:"realm,omitempty"`
	// CredentialHours — срок действия выданных учётных данных (по умолчанию 12 часов).
	// Разговор длиннее срока не обрывается: продление выделения проверяется теми же данными,
	// поэтому клиент перед истечением запрашивает новые.
	CredentialHours int `json:"credential_hours"`

	// Только для встроенного TURN.
	// Диапазон портов ретрансляции: 40 портов хватает примерно на 20 одновременных
	// соединений через TURN, для 50 пользователей этого достаточно.
	RelayMinPort int `json:"relay_min_port,omitempty"`
	RelayMaxPort int `json:"relay_max_port,omitempty"`
	// PublicIP — внешний IPv4 сервера. Пусто — адрес из public_host или сетевой карты.
	PublicIP string `json:"public_ip,omitempty"`
	// UserQuota — сколько выделений одновременно может держать один пользователь.
	UserQuota int `json:"user_quota,omitempty"`
	// AllowPrivatePeers разрешает ретрансляцию на частные адреса (10.x, 192.168.x, 127.x).
	// По умолчанию выключено: иначе TURN можно использовать для доступа во внутреннюю сеть.
	AllowPrivatePeers bool `json:"allow_private_peers,omitempty"`
}

// Config — файл config.json в каталоге данных (права 0600: в нём секрет TURN).
// Всё, что меняется из панели (режим регистрации, лимиты), хранится в базе.
type Config struct {
	// PublicHost — домен или IP, по которому клиенты подключаются к серверу.
	PublicHost string `json:"public_host"`
	// Listen — адрес HTTPS, по умолчанию ":443".
	Listen string `json:"listen"`
	// HTTPRedirect — адрес для перенаправления http→https (например ":80"), пусто — выключено.
	HTTPRedirect string     `json:"http_redirect,omitempty"`
	TLS          TLSConfig  `json:"tls"`
	TURN         TURNConfig `json:"turn"`
	// AdminAllowIPs — с каких адресов или сетей открывается панель (пусто — с любых).
	AdminAllowIPs []string `json:"admin_allow_ips,omitempty"`
	// WSPingSeconds — как часто сервер проверяет соединение клиента. Реже — меньше
	// расход батареи на Android, чаще — быстрее замечается обрыв.
	WSPingSeconds int `json:"ws_ping_seconds"`
	// LogLevel: "error", "info" или "debug".
	LogLevel string `json:"log_level"`

	DataDir string `json:"-"`
}

// DefaultDataDir — каталог данных по умолчанию для текущей системы.
func DefaultDataDir() string {
	if d := os.Getenv("NETLYRO_DATA"); d != "" {
		return d
	}
	if runtime.GOOS == "windows" {
		pd := os.Getenv("ProgramData")
		if pd == "" {
			pd = `C:\ProgramData`
		}
		return filepath.Join(pd, "NetLyro")
	}
	return "/var/lib/netlyro"
}

// DefaultConfig — настройки по умолчанию.
func DefaultConfig(dataDir string) Config {
	return Config{
		Listen:        ":443",
		TLS:           TLSConfig{Mode: TLSModeSelf},
		TURN:          TURNConfig{Mode: TURNBuiltin, Port: 3478, CredentialHours: 12, RelayMinPort: 49160, RelayMaxPort: 49199, UserQuota: 4},
		WSPingSeconds: 240,
		LogLevel:      "info",
		DataDir:       dataDir,
	}
}

func configPath(dataDir string) string { return filepath.Join(dataDir, "config.json") }

// ConfigExists сообщает, проведена ли первоначальная настройка.
func ConfigExists(dataDir string) bool {
	_, err := os.Stat(configPath(dataDir))
	return err == nil
}

// LoadConfig читает config.json.
// NoConfigError — сервер ещё не настроен (errors.Is(err, os.ErrNotExist) — да).
type NoConfigError struct{ Path string }

func (e *NoConfigError) Error() string {
	return fmt.Sprintf("нет файла настроек %s: сначала выполните «netlyro-server setup»", e.Path)
}

func (e *NoConfigError) Unwrap() error { return os.ErrNotExist }

func LoadConfig(dataDir string) (Config, error) {
	cfg := DefaultConfig(dataDir)
	b, err := os.ReadFile(configPath(dataDir))
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return cfg, &NoConfigError{Path: configPath(dataDir)}
		}
		return cfg, err
	}
	if err := json.Unmarshal(b, &cfg); err != nil {
		return cfg, fmt.Errorf("ошибка в %s: %w", configPath(dataDir), err)
	}
	cfg.DataDir = dataDir
	return cfg, cfg.Validate()
}

// Save атомарно записывает config.json с правами 0600.
func (c Config) Save() error {
	if err := os.MkdirAll(c.DataDir, 0o700); err != nil {
		return err
	}
	b, err := json.MarshalIndent(c, "", "  ")
	if err != nil {
		return err
	}
	tmp := configPath(c.DataDir) + ".tmp"
	if err := os.WriteFile(tmp, append(b, '\n'), 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, configPath(c.DataDir))
}

// Validate проверяет настройки и подставляет значения по умолчанию.
func (c *Config) Validate() error {
	if strings.TrimSpace(c.PublicHost) == "" {
		return errors.New("не указан public_host (домен или IP сервера)")
	}
	if c.Listen == "" {
		c.Listen = ":443"
	}
	c.Listen = NormalizeListen(c.Listen) // «9443» — то же, что «:9443»
	if _, _, err := net.SplitHostPort(c.Listen); err != nil {
		return fmt.Errorf("неверный listen %q (нужно «:порт» или «адрес:порт», например :10443): %w", c.Listen, err)
	}
	switch c.TLS.Mode {
	case TLSModeACME:
		if net.ParseIP(c.PublicHost) != nil {
			return errors.New("для сертификата Let's Encrypt нужен домен, а не IP: выберите самоподписанный сертификат")
		}
	case TLSModeFiles:
		if c.TLS.CertFile == "" || c.TLS.KeyFile == "" {
			return errors.New("для режима files нужны cert_file и key_file")
		}
	case TLSModeSelf:
	default:
		return fmt.Errorf("неизвестный режим TLS %q (acme, files или self)", c.TLS.Mode)
	}
	if c.TURN.Port == 0 {
		c.TURN.Port = 3478
	}
	if c.TURN.CredentialHours <= 0 || c.TURN.CredentialHours > 48 {
		c.TURN.CredentialHours = 12
	}
	if c.TURN.Realm == "" {
		c.TURN.Realm = "netlyro"
	}
	switch c.TURN.Mode {
	case TURNOff:
	case TURNExternal:
		if len(c.TURN.Secret) < 16 {
			return errors.New("для внешнего TURN нужен общий секрет turn.secret (не короче 16 символов)")
		}
	case TURNBuiltin:
		if len(c.TURN.Secret) < 16 {
			return errors.New("не задан turn.secret (не короче 16 символов)")
		}
		if c.TURN.RelayMinPort == 0 || c.TURN.RelayMaxPort == 0 {
			c.TURN.RelayMinPort, c.TURN.RelayMaxPort = 49160, 49199
		}
		if c.TURN.RelayMinPort > c.TURN.RelayMaxPort || c.TURN.RelayMinPort < 1024 || c.TURN.RelayMaxPort > 65535 {
			return errors.New("неверный диапазон портов TURN")
		}
		if c.TURN.PublicIP != "" && net.ParseIP(c.TURN.PublicIP) == nil {
			return fmt.Errorf("неверный turn.public_ip %q", c.TURN.PublicIP)
		}
		if c.TURN.UserQuota <= 0 {
			c.TURN.UserQuota = 4
		}
	default:
		return fmt.Errorf("неизвестный режим TURN %q (off, builtin или external)", c.TURN.Mode)
	}
	for _, a := range c.AdminAllowIPs {
		if _, _, err := net.ParseCIDR(a); err != nil && net.ParseIP(a) == nil {
			return fmt.Errorf("неверный адрес в admin_allow_ips: %q", a)
		}
	}
	if c.WSPingSeconds < 15 {
		c.WSPingSeconds = 240
	}
	if c.LogLevel == "" {
		c.LogLevel = "info"
	}
	return nil
}

// PublicPort — порт HTTPS, который видят клиенты.
func (c Config) PublicPort() int {
	_, p, _ := net.SplitHostPort(c.Listen)
	n, _ := strconv.Atoi(p)
	if n == 0 {
		n = 443
	}
	return n
}

// PublicAddr — host[:port] для ссылок (порт опускается, если он 443).
func (c Config) PublicAddr() string {
	if c.PublicPort() == 443 {
		if strings.Contains(c.PublicHost, ":") { // IPv6
			return "[" + c.PublicHost + "]"
		}
		return c.PublicHost
	}
	return net.JoinHostPort(c.PublicHost, strconv.Itoa(c.PublicPort()))
}

// TURNHost — адрес TURN для клиентов.
func (c Config) TURNHost() string {
	if c.TURN.Host != "" {
		return c.TURN.Host
	}
	return c.PublicHost
}
