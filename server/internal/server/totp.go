package server

import (
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha1" //nolint:gosec // TOTP по RFC 6238 использует HMAC-SHA1, так работают все приложения-аутентификаторы
	"crypto/subtle"
	"encoding/base32"
	"encoding/binary"
	"fmt"
	"net/url"
	"strings"
	"time"
)

// Двухфакторный вход в панель по RFC 6238 (30 секунд, 6 цифр) — совместим с
// любым приложением-аутентификатором (Aegis, FreeOTP, Google Authenticator и др.).

var b32 = base32.StdEncoding.WithPadding(base32.NoPadding)

// NewTOTPSecret — случайный секрет 160 бит в base32.
func NewTOTPSecret() string {
	b := make([]byte, 20)
	if _, err := rand.Read(b); err != nil {
		panic(err)
	}
	return b32.EncodeToString(b)
}

func totpCode(secret []byte, counter uint64) string {
	var msg [8]byte
	binary.BigEndian.PutUint64(msg[:], counter)
	m := hmac.New(sha1.New, secret)
	m.Write(msg[:])
	sum := m.Sum(nil)
	off := sum[len(sum)-1] & 0x0f
	v := binary.BigEndian.Uint32(sum[off:off+4]) & 0x7fffffff
	return fmt.Sprintf("%06d", v%1000000)
}

// CheckTOTP проверяет код с допуском ±30 секунд на расхождение часов.
func CheckTOTP(secretB32, code string, now time.Time) bool {
	code = strings.ReplaceAll(strings.TrimSpace(code), " ", "")
	if len(code) != 6 {
		return false
	}
	secret, err := b32.DecodeString(strings.ToUpper(secretB32))
	if err != nil {
		return false
	}
	c := uint64(now.Unix() / 30) // #nosec G115 -- время после 1970 г., неотрицательно
	ok := 0
	for _, d := range []int64{-1, 0, 1} {
		ok |= subtle.ConstantTimeCompare([]byte(totpCode(secret, uint64(int64(c)+d))), []byte(code)) // #nosec G115 -- счётчик ~5·10⁷
	}
	return ok == 1
}

// TOTPCodeAt — код на момент t (для тестов и проверки при включении).
func TOTPCodeAt(secretB32 string, t time.Time) string {
	secret, _ := b32.DecodeString(strings.ToUpper(secretB32))
	return totpCode(secret, uint64(t.Unix()/30)) // #nosec G115 -- время после 1970 г.
}

// TOTPURI — ссылка otpauth:// для QR-кода в приложении-аутентификаторе.
func TOTPURI(secret, account, issuer string) string {
	v := url.Values{}
	v.Set("secret", secret)
	v.Set("issuer", issuer)
	v.Set("algorithm", "SHA1")
	v.Set("digits", "6")
	v.Set("period", "30")
	return "otpauth://totp/" + url.PathEscape(issuer+":"+account) + "?" + v.Encode()
}
