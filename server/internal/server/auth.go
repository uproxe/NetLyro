package server

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/sha256"
	"crypto/subtle"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"runtime/debug"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"golang.org/x/crypto/argon2"
)

// Параметры Argon2id — минимальные рекомендованные OWASP (m=19 МиБ, t=2, p=1).
// Больше памяти на сервере с 512 МБ ставить рискованно: одновременно хешируется
// не больше двух паролей (семафор), это ≤ 40 МБ в пике.
const (
	argonTime    = 2
	argonMemory  = 19 * 1024
	argonThreads = 1
	argonKeyLen  = 32
	argonSaltLen = 16
)

var hashSem = make(chan struct{}, 2)

var (
	freeMu    sync.Mutex
	freeTimer *time.Timer
)

// releaseMemorySoon: каждое вычисление Argon2id занимает 19 МиБ, и среда выполнения Go держит
// эту память про запас ещё несколько минут. Через 2 секунды после последнего вычисления она
// возвращается системе — на VPS с 512 МБ это десятки мегабайт. Цена — одна сборка мусора на серию входов.
func releaseMemorySoon() {
	freeMu.Lock()
	defer freeMu.Unlock()
	if freeTimer != nil {
		freeTimer.Reset(2 * time.Second)
		return
	}
	freeTimer = time.AfterFunc(2*time.Second, debug.FreeOSMemory)
}

// HashPassword возвращает хеш в формате PHC: $argon2id$v=19$m=19456,t=2,p=1$<соль>$<хеш>.
func HashPassword(password string) (string, error) {
	salt := make([]byte, argonSaltLen)
	if _, err := rand.Read(salt); err != nil {
		return "", err
	}
	hashSem <- struct{}{}
	key := argon2.IDKey([]byte(password), salt, argonTime, argonMemory, argonThreads, argonKeyLen)
	<-hashSem
	releaseMemorySoon()
	enc := base64.RawStdEncoding
	return fmt.Sprintf("$argon2id$v=%d$m=%d,t=%d,p=%d$%s$%s", argon2.Version, argonMemory, argonTime, argonThreads,
		enc.EncodeToString(salt), enc.EncodeToString(key)), nil
}

// CheckPassword сверяет пароль с хешем за постоянное время.
func CheckPassword(password, encoded string) bool {
	parts := strings.Split(encoded, "$")
	if len(parts) != 6 || parts[1] != "argon2id" {
		return false
	}
	var ver int
	if _, err := fmt.Sscanf(parts[2], "v=%d", &ver); err != nil || ver != argon2.Version {
		return false
	}
	var m, t uint32
	var p uint8
	if _, err := fmt.Sscanf(parts[3], "m=%d,t=%d,p=%d", &m, &t, &p); err != nil {
		return false
	}
	if m == 0 || t == 0 || p == 0 || m > 256*1024 || t > 10 || p > 8 {
		return false
	}
	enc := base64.RawStdEncoding
	salt, err := enc.DecodeString(parts[4])
	if err != nil {
		return false
	}
	want, err := enc.DecodeString(parts[5])
	if err != nil || len(want) == 0 || len(want) > 64 {
		return false
	}
	hashSem <- struct{}{}
	got := argon2.IDKey([]byte(password), salt, t, m, p, uint32(len(want))) // #nosec G115 -- не больше 64
	<-hashSem
	releaseMemorySoon()
	return subtle.ConstantTimeCompare(got, want) == 1
}

// dummyHash — чтобы вход с несуществующим логином занимал столько же времени, сколько с существующим.
var dummyHash = func() string {
	h, _ := HashPassword("netlyro-dummy-password")
	return h
}()

// NewToken — случайный токен (32 байта) в base64url и его SHA-256 для хранения.
func NewToken() (string, []byte) {
	b := make([]byte, 32)
	if _, err := rand.Read(b); err != nil {
		panic(err)
	}
	t := base64.RawURLEncoding.EncodeToString(b)
	return t, TokenHash(t)
}

// TokenHash — SHA-256 токена. В базе хранится только он.
func TokenHash(token string) []byte {
	h := sha256.Sum256([]byte(token))
	return h[:]
}

// RandomID — случайный идентификатор из n байт в base64url.
func RandomID(n int) string {
	b := make([]byte, n)
	if _, err := rand.Read(b); err != nil {
		panic(err)
	}
	return base64.RawURLEncoding.EncodeToString(b)
}

// ValidateLogin: 3–32 символа, латиница в нижнем регистре, цифры, «_», «.», «-», начинается с буквы.
func ValidateLogin(login string) error {
	if len(login) < 3 || len(login) > 32 {
		return errors.New("логин — от 3 до 32 символов")
	}
	for i, r := range login {
		ok := (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '_' || r == '.' || r == '-'
		if !ok {
			return errors.New("логин: только латинские буквы, цифры и знаки _ . -")
		}
		if i == 0 && !(r >= 'a' && r <= 'z') {
			return errors.New("логин должен начинаться с буквы")
		}
	}
	return nil
}

// NormalizeLogin приводит логин к нижнему регистру и убирает пробелы по краям.
func NormalizeLogin(s string) string { return strings.ToLower(strings.TrimSpace(s)) }

// ValidatePassword — не короче 8 символов и не длиннее 256 байт.
func ValidatePassword(p string) error {
	if utf8.RuneCountInString(p) < 8 {
		return errors.New("пароль — не короче 8 символов")
	}
	if len(p) > 256 {
		return errors.New("пароль слишком длинный")
	}
	return nil
}

// decodeB64 принимает base64 в любом из распространённых вариантов (стандартный или url,
// с дополнением или без).
func decodeB64(s string) ([]byte, error) {
	s = strings.TrimSpace(s)
	for _, enc := range []*base64.Encoding{base64.RawStdEncoding, base64.StdEncoding, base64.RawURLEncoding, base64.URLEncoding} {
		if b, err := enc.DecodeString(s); err == nil {
			return b, nil
		}
	}
	return nil, errors.New("не base64")
}

// decodeKey декодирует открытый ключ и проверяет длину.
func decodeKey(s string, size int) ([]byte, error) {
	b, err := decodeB64(s)
	if err != nil {
		return nil, err
	}
	if len(b) != size {
		return nil, fmt.Errorf("ключ должен быть %d байт", size)
	}
	return b, nil
}

// checkCurveKey проверяет открытый ключ Curve25519: 32 байта и не «слабый» ключ, при котором
// общий секрет Диффи — Хеллмана был бы предсказуемым (нулевой и точки малого порядка).
// Сервер не участвует в шифровании, но отсекает заведомо вредные ключи; клиенты проверяют то же.
func checkCurveKey(s string) error {
	k, err := decodeKey(s, 32)
	if err != nil {
		return err
	}
	k[31] &= 0x7f // старший бит в X25519 не используется
	for _, bad := range lowOrderPoints {
		if bytes.Equal(k, bad) {
			return errors.New("недопустимый ключ Curve25519")
		}
	}
	return nil
}

// Точки малого порядка Curve25519 (с обнулённым старшим битом) — по списку из libsodium.
var lowOrderPoints = func() [][]byte {
	hexes := []string{
		"0000000000000000000000000000000000000000000000000000000000000000",
		"0100000000000000000000000000000000000000000000000000000000000000",
		"e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
		"5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
		"ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
		"edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
		"eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
	}
	out := make([][]byte, 0, len(hexes))
	for _, h := range hexes {
		b := make([]byte, 32)
		for i := 0; i < 32; i++ {
			fmt.Sscanf(h[2*i:2*i+2], "%02x", &b[i])
		}
		out = append(out, b)
	}
	return out
}()

// VerifySig проверяет подпись Ed25519 (ключ и подпись в base64).
func VerifySig(pubB64, sigB64 string, msg []byte) bool {
	pub, err := decodeKey(pubB64, ed25519.PublicKeySize)
	if err != nil {
		return false
	}
	sig, err := decodeKey(sigB64, ed25519.SignatureSize)
	if err != nil {
		return false
	}
	return ed25519.Verify(ed25519.PublicKey(pub), msg, sig)
}

// LoginMessage — что подписывает ключ устройства при входе (ts — Unix-время в секундах).
func LoginMessage(login, deviceID string, ts int64) []byte {
	return []byte(fmt.Sprintf("netlyro-login-v1\n%s\n%s\n%d", login, deviceID, ts))
}

// DeviceIn — устройство в запросе клиента.
type DeviceIn struct {
	ID       string `json:"id"`
	Name     string `json:"name"`
	Platform string `json:"platform"`
	Curve    string `json:"curve"`
	Ed       string `json:"ed"`
}

// ToDevice проверяет поля и превращает в Device.
func (d DeviceIn) ToDevice() (Device, error) {
	name := strings.TrimSpace(d.Name)
	if name == "" || utf8.RuneCountInString(name) > 64 {
		return Device{}, errors.New("имя устройства — от 1 до 64 символов")
	}
	switch d.Platform {
	case "windows", "linux", "macos", "android", "ios":
	default:
		return Device{}, errors.New("неизвестная платформа устройства")
	}
	if err := validDeviceID(d.ID); err != nil {
		return Device{}, err
	}
	if err := checkCurveKey(d.Curve); err != nil {
		return Device{}, fmt.Errorf("curve: %w", err)
	}
	if _, err := decodeKey(d.Ed, ed25519.PublicKeySize); err != nil {
		return Device{}, fmt.Errorf("ed: %w", err)
	}
	return Device{ID: d.ID, Name: name, Platform: d.Platform, Curve: d.Curve, Ed: d.Ed}, nil
}

// Идентификатор устройства создаёт клиент: 16–64 символа base64url.
func validDeviceID(id string) error {
	if len(id) < 16 || len(id) > 64 {
		return errors.New("идентификатор устройства — от 16 до 64 символов")
	}
	for _, r := range id {
		if !((r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '-' || r == '_') {
			return errors.New("идентификатор устройства: только base64url")
		}
	}
	return nil
}

// ListedDevice — устройство в подписанном списке.
type ListedDevice struct {
	ID    string `json:"id"`
	Curve string `json:"curve"`
	Ed    string `json:"ed"`
}

// DeviceList — подписанный ключом аккаунта список устройств. Клиент подписывает точные
// байты JSON, сервер хранит и отдаёт их без изменений, поэтому вопрос «канонической
// формы» не возникает.
type DeviceList struct {
	V       int            `json:"v"`
	User    string         `json:"user"` // логин владельца
	Version int64          `json:"version"`
	Devices []ListedDevice `json:"devices"`
}

// MaxListBytes — предел размера подписанного списка.
const MaxListBytes = 8 * 1024

// ParseDeviceList декодирует список (base64), проверяет подпись ключом аккаунта и структуру.
func ParseDeviceList(listB64, sigB64, accountKey, login string) (*DeviceList, []byte, error) {
	raw, err := decodeB64(listB64)
	if err != nil {
		return nil, nil, errors.New("список устройств не в base64")
	}
	if len(raw) == 0 || len(raw) > MaxListBytes {
		return nil, nil, errors.New("неверный размер списка устройств")
	}
	if !VerifySig(accountKey, sigB64, raw) {
		return nil, nil, errors.New("подпись списка устройств не сходится с ключом аккаунта")
	}
	dl := &DeviceList{}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(dl); err != nil {
		return nil, nil, errors.New("список устройств: неверный формат")
	}
	if dl.V != 1 || dl.User != login || dl.Version < 1 || len(dl.Devices) == 0 {
		return nil, nil, errors.New("список устройств: неверные поля")
	}
	seen := map[string]bool{}
	for _, d := range dl.Devices {
		if seen[d.ID] {
			return nil, nil, errors.New("список устройств: повтор устройства")
		}
		seen[d.ID] = true
		if err := validDeviceID(d.ID); err != nil {
			return nil, nil, err
		}
		if err := checkCurveKey(d.Curve); err != nil {
			return nil, nil, err
		}
		if _, err := decodeKey(d.Ed, ed25519.PublicKeySize); err != nil {
			return nil, nil, err
		}
	}
	return dl, raw, nil
}

// ValidAccountKey проверяет открытый ключ аккаунта (Ed25519).
func ValidAccountKey(k string) error {
	_, err := decodeKey(k, ed25519.PublicKeySize)
	return err
}
