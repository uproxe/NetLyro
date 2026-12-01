package server

import (
	"sync"
	"time"
)

// Limiter — «ведро с токенами» по ключу (IP, логин). Всё в памяти, после
// перезапуска сбрасывается — для защиты от перебора этого достаточно.
type Limiter struct {
	mu      sync.Mutex
	rate    float64 // токенов в секунду
	burst   float64
	buckets map[string]*bucket
	last    time.Time
}

type bucket struct {
	tokens float64
	at     time.Time
}

// NewLimiter: per — сколько действий разрешено за interval, burst — сколько подряд.
func NewLimiter(per int, interval time.Duration, burst int) *Limiter {
	return &Limiter{rate: float64(per) / interval.Seconds(), burst: float64(burst), buckets: map[string]*bucket{}, last: time.Now()}
}

// Allow тратит один токен ключа; false — лимит исчерпан.
func (l *Limiter) Allow(key string) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	now := time.Now()
	b := l.buckets[key]
	if b == nil {
		b = &bucket{tokens: l.burst, at: now}
		l.buckets[key] = b
	}
	b.tokens += now.Sub(b.at).Seconds() * l.rate
	if b.tokens > l.burst {
		b.tokens = l.burst
	}
	b.at = now
	// раз в минуту выбрасываем полные вёдра, чтобы карта не росла
	if now.Sub(l.last) > time.Minute {
		l.last = now
		for k, v := range l.buckets {
			if v.tokens+now.Sub(v.at).Seconds()*l.rate >= l.burst {
				delete(l.buckets, k)
			}
		}
		if _, ok := l.buckets[key]; !ok {
			l.buckets[key] = b
		}
	}
	if b.tokens < 1 {
		return false
	}
	b.tokens--
	return true
}

// Lockout блокирует ключ после серии неудачных попыток (вход в аккаунт или панель).
type Lockout struct {
	mu       sync.Mutex
	max      int
	window   time.Duration
	duration time.Duration
	fails    map[string]*failState
}

type failState struct {
	count int
	first time.Time
	until time.Time
}

// NewLockout: после max неудач за window ключ блокируется на duration.
func NewLockout(max int, window, duration time.Duration) *Lockout {
	return &Lockout{max: max, window: window, duration: duration, fails: map[string]*failState{}}
}

// Locked — заблокирован ли ключ сейчас.
func (l *Lockout) Locked(key string) bool {
	l.mu.Lock()
	defer l.mu.Unlock()
	f := l.fails[key]
	return f != nil && time.Now().Before(f.until)
}

// Fail отмечает неудачную попытку.
func (l *Lockout) Fail(key string) {
	l.mu.Lock()
	defer l.mu.Unlock()
	now := time.Now()
	f := l.fails[key]
	if f == nil || now.Sub(f.first) > l.window {
		f = &failState{first: now}
		l.fails[key] = f
	}
	f.count++
	if f.count >= l.max {
		f.until = now.Add(l.duration)
		f.count = 0
		f.first = now
	}
	if len(l.fails) > 10000 { // защита от раздувания карты
		for k, v := range l.fails {
			if now.After(v.until) && now.Sub(v.first) > l.window {
				delete(l.fails, k)
			}
		}
	}
}

// Success сбрасывает счётчик после удачного входа.
func (l *Lockout) Success(key string) {
	l.mu.Lock()
	delete(l.fails, key)
	l.mu.Unlock()
}
