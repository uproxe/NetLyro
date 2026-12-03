package server

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/base64"
	"encoding/pem"
	"errors"
	"fmt"
	"log/slog"
	"math/big"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"sync"
	"time"

	"golang.org/x/crypto/acme/autocert"
)

// tlsState — настройки TLS и сведения о сертификате для панели.
type tlsState struct {
	config  *tls.Config
	trusted bool // сертификат от удостоверяющего центра (можно включать HSTS)
	acme    *autocert.Manager
	files   *certFiles
	self    *tls.Certificate
	fp      string // отпечаток открытого ключа самоподписанного сертификата (для ссылок)
}

func baseTLS() *tls.Config {
	return &tls.Config{
		MinVersion: tls.VersionTLS12, // TLS 1.3 выбирается сам, если клиент его поддерживает
		// Для TLS 1.2 — только ECDHE (прямая секретность) и AEAD: без CBC с SHA-1, которые Go ещё
		// включает по умолчанию ради старых клиентов. Наборы TLS 1.3 не настраиваются — они все AEAD.
		CipherSuites: []uint16{
			tls.TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
			tls.TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
			tls.TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
			tls.TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
			tls.TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
			tls.TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
		},
		NextProtos: []string{"http/1.1"},
	}
}

func newTLSState(cfg Config, log *slog.Logger) (*tlsState, error) {
	st := &tlsState{}
	c := baseTLS()
	switch cfg.TLS.Mode {
	case TLSModeACME:
		m := &autocert.Manager{
			Prompt:     autocert.AcceptTOS,
			HostPolicy: autocert.HostWhitelist(cfg.PublicHost),
			Cache:      autocert.DirCache(filepath.Join(cfg.DataDir, "acme")),
			Email:      cfg.TLS.ACMEEmail,
		}
		c.GetCertificate = m.GetCertificate
		c.NextProtos = append(c.NextProtos, "acme-tls/1") // проверка Let's Encrypt через порт 443
		st.acme, st.trusted = m, true
	case TLSModeFiles:
		f := &certFiles{cert: cfg.TLS.CertFile, key: cfg.TLS.KeyFile}
		if err := f.load(); err != nil {
			return nil, err
		}
		c.GetCertificate = f.get
		st.files, st.trusted = f, true
	case TLSModeSelf:
		cert, err := LoadOrCreateSelfSigned(cfg.DataDir, cfg.PublicHost)
		if err != nil {
			return nil, err
		}
		c.Certificates = []tls.Certificate{*cert}
		st.self = cert
		st.fp = SPKIFingerprint(cert)
		log.Info("самоподписанный сертификат", "отпечаток", st.fp)
	}
	st.config = c
	return st, nil
}

// httpHandler — обработчик порта 80: проверки Let's Encrypt и перенаправление на HTTPS.
func (st *tlsState) httpHandler(cfg Config) http.Handler {
	redirect := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, "https://"+cfg.PublicAddr()+r.URL.RequestURI(), http.StatusMovedPermanently)
	})
	if st.acme != nil {
		return st.acme.HTTPHandler(redirect)
	}
	return redirect
}

// CertExpiry — когда истекает действующий сертификат (нулевое время — неизвестно).
func (st *tlsState) CertExpiry(host string) time.Time {
	var cert *tls.Certificate
	switch {
	case st == nil:
		return time.Time{}
	case st.self != nil:
		cert = st.self
	case st.files != nil:
		cert, _ = st.files.get(nil)
	case st.acme != nil:
		cert, _ = st.acme.GetCertificate(&tls.ClientHelloInfo{ServerName: host})
	}
	if cert == nil || len(cert.Certificate) == 0 {
		return time.Time{}
	}
	x, err := x509.ParseCertificate(cert.Certificate[0])
	if err != nil {
		return time.Time{}
	}
	return x.NotAfter
}

// certFiles перечитывает файлы сертификата, если они изменились (например, их обновил certbot).
type certFiles struct {
	cert, key string
	mu        sync.Mutex
	loaded    *tls.Certificate
	mtime     time.Time
	checked   time.Time
}

func (f *certFiles) load() error {
	st, err := os.Stat(f.cert)
	if err != nil {
		return fmt.Errorf("файл сертификата: %w", err)
	}
	c, err := tls.LoadX509KeyPair(f.cert, f.key)
	if err != nil {
		return fmt.Errorf("сертификат или ключ: %w", err)
	}
	f.loaded, f.mtime = &c, st.ModTime()
	return nil
}

func (f *certFiles) get(*tls.ClientHelloInfo) (*tls.Certificate, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if time.Since(f.checked) > time.Minute {
		f.checked = time.Now()
		if st, err := os.Stat(f.cert); err == nil && !st.ModTime().Equal(f.mtime) {
			if err := f.load(); err != nil {
				slog.Default().Error("не удалось перечитать сертификат, используется прежний", "err", err)
			}
		}
	}
	if f.loaded == nil {
		return nil, errors.New("нет сертификата")
	}
	return f.loaded, nil
}

// LoadOrCreateSelfSigned загружает или создаёт самоподписанный сертификат (ECDSA P-256, 10 лет).
// Ключ не меняется при перевыпуске, поэтому отпечаток в ссылках остаётся верным.
func LoadOrCreateSelfSigned(dataDir, host string) (*tls.Certificate, error) {
	dir := filepath.Join(dataDir, "tls")
	certPath, keyPath := filepath.Join(dir, "cert.pem"), filepath.Join(dir, "key.pem")
	if c, err := tls.LoadX509KeyPair(certPath, keyPath); err == nil {
		return &c, nil
	}
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return nil, err
	}
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return nil, err
	}
	serial, _ := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 120))
	tpl := &x509.Certificate{
		SerialNumber:          serial,
		Subject:               pkix.Name{CommonName: host, Organization: []string{"NetLyro"}},
		NotBefore:             time.Now().Add(-time.Hour),
		NotAfter:              time.Now().AddDate(10, 0, 0),
		KeyUsage:              x509.KeyUsageDigitalSignature,
		ExtKeyUsage:           []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		BasicConstraintsValid: true,
	}
	if ip := net.ParseIP(host); ip != nil {
		tpl.IPAddresses = []net.IP{ip}
	} else {
		tpl.DNSNames = []string{host}
	}
	der, err := x509.CreateCertificate(rand.Reader, tpl, tpl, &key.PublicKey, key)
	if err != nil {
		return nil, err
	}
	kb, err := x509.MarshalECPrivateKey(key)
	if err != nil {
		return nil, err
	}
	if err := os.WriteFile(keyPath, pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: kb}), 0o600); err != nil {
		return nil, err
	}
	if err := os.WriteFile(certPath, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}), 0o644); err != nil {
		return nil, err
	}
	c, err := tls.LoadX509KeyPair(certPath, keyPath)
	if err != nil {
		return nil, err
	}
	return &c, nil
}

// SPKIFingerprint — SHA-256 открытого ключа сертификата в base64url. Клиент сверяет его
// со значением из ссылки-приглашения, когда сертификат самоподписанный.
func SPKIFingerprint(c *tls.Certificate) string {
	if c == nil || len(c.Certificate) == 0 {
		return ""
	}
	x, err := x509.ParseCertificate(c.Certificate[0])
	if err != nil {
		return ""
	}
	sum := sha256.Sum256(x.RawSubjectPublicKeyInfo)
	return base64.RawURLEncoding.EncodeToString(sum[:])
}
