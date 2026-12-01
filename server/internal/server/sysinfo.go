package server

import (
	"net/url"
	"runtime"
	"sync"
	"time"
)

// SysInfo — сведения о сервере для панели.
type SysInfo struct {
	ProcRSS     uint64 // память процесса, байт
	GoHeap      uint64 // куча Go, байт
	MemTotal    uint64 // память системы
	MemAvail    uint64 // доступно системе
	DiskTotal   uint64 // диск, где каталог данных
	DiskFree    uint64
	CPUPercent  float64 // процессор процесса за последнюю минуту, % одного ядра
	Goroutines  int
	NumCPU      int
	CPUMeasured bool
}

// sampler раз в минуту запоминает процессорное время процесса, чтобы показать загрузку
// без постоянного фонового опроса.
type sampler struct {
	mu      sync.Mutex
	lastCPU time.Duration
	lastAt  time.Time
	percent float64
	have    bool
}

func newSampler() *sampler { return &sampler{} }

func (s *sampler) sample() {
	cpu, ok := processCPUTime()
	if !ok {
		return
	}
	now := time.Now()
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.lastAt.IsZero() {
		if d := now.Sub(s.lastAt); d > 0 {
			s.percent = float64(cpu-s.lastCPU) / float64(d) * 100
			s.have = true
		}
	}
	s.lastCPU, s.lastAt = cpu, now
}

func (s *sampler) cpu() (float64, bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.percent, s.have
}

// collectSysInfo собирает сведения (вызывается только при открытии панели).
func (s *Server) collectSysInfo() SysInfo {
	var ms runtime.MemStats
	runtime.ReadMemStats(&ms)
	si := SysInfo{GoHeap: ms.HeapAlloc, Goroutines: runtime.NumGoroutine(), NumCPU: runtime.NumCPU()}
	si.ProcRSS = processRSS()
	si.MemTotal, si.MemAvail = systemMemory()
	si.DiskTotal, si.DiskFree = diskUsage(s.Config().DataDir)
	si.CPUPercent, si.CPUMeasured = s.metrics.cpu()
	return si
}

// ---------- ссылки ----------

// InviteLink — ссылка-приглашение для QR-кода. Для самоподписанного сертификата в неё
// добавляется отпечаток ключа, и клиент проверяет, что подключился именно к этому серверу.
func InviteLink(cfg Config, fp, token string) string {
	v := url.Values{}
	v.Set("s", cfg.PublicAddr())
	v.Set("t", token)
	if fp != "" {
		v.Set("fp", fp)
	}
	return "netlyro://join?" + v.Encode()
}

// ServerLink — ссылка на сервер без приглашения (для открытой регистрации).
func ServerLink(cfg Config, fp string) string {
	v := url.Values{}
	v.Set("s", cfg.PublicAddr())
	if fp != "" {
		v.Set("fp", fp)
	}
	return "netlyro://server?" + v.Encode()
}

// Fingerprint — отпечаток для ссылок (только для самоподписанного сертификата).
func Fingerprint(cfg Config) string {
	if cfg.TLS.Mode != TLSModeSelf {
		return ""
	}
	c, err := LoadOrCreateSelfSigned(cfg.DataDir, cfg.PublicHost)
	if err != nil {
		return ""
	}
	return SPKIFingerprint(c)
}
