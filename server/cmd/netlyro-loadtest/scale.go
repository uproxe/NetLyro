package main

import (
	"errors"
	"fmt"
	"io"
	"math/rand/v2"
	"net/http"
	"net/http/cookiejar"
	"net/url"
	"os/exec"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// ---------- задержка доставки сигнализации ----------

// latRecorder собирает задержки доставки: отправитель кладёт в данные сигнализации время отправки
// («t<наносекунды>:…»), получатель — на той же машине — вычитает его из своего времени.
type latRecorder struct {
	on  atomic.Bool
	mu  sync.Mutex
	val []time.Duration
}

var latencies latRecorder

func (l *latRecorder) note(data any) {
	if !l.on.Load() {
		return
	}
	s, _ := data.(string)
	if !strings.HasPrefix(s, "t") {
		return
	}
	i := strings.IndexByte(s, ':')
	if i < 0 {
		return
	}
	ns, err := strconv.ParseInt(s[1:i], 10, 64)
	if err != nil {
		return
	}
	d := time.Since(time.Unix(0, ns))
	l.mu.Lock()
	l.val = append(l.val, d)
	l.mu.Unlock()
}

func (l *latRecorder) start() {
	l.mu.Lock()
	l.val = nil
	l.mu.Unlock()
	l.on.Store(true)
}

// stop возвращает число замеров и задержки p50, p95, p99 и наибольшую.
func (l *latRecorder) stop() (int, [4]time.Duration) {
	l.on.Store(false)
	l.mu.Lock()
	v := append([]time.Duration(nil), l.val...)
	l.mu.Unlock()
	var r [4]time.Duration
	if len(v) == 0 {
		return 0, r
	}
	sort.Slice(v, func(i, j int) bool { return v[i] < v[j] })
	q := func(p float64) time.Duration { return v[min(len(v)-1, int(p*float64(len(v))))] }
	r[0], r[1], r[2], r[3] = q(0.50), q(0.95), q(0.99), v[len(v)-1]
	return len(v), r
}

func ms(d time.Duration) string { return fmt.Sprintf("%.1f", float64(d.Microseconds())/1000) }

// srcIP — адрес источника для i-го «абонента»: 127.1.x.y (весь 127/8 в Linux — локальные адреса).
func srcIP(i int) string { return fmt.Sprintf("127.1.%d.%d", i/250, i%250+1) }

// parallel выполняет f(i) для i < n не более чем в k потоков; возвращает первую ошибку.
func parallel(n, k int, f func(i int) error) error {
	var wg sync.WaitGroup
	var first error
	var mu sync.Mutex
	var next atomic.Int64
	for w := 0; w < k; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for {
				i := int(next.Add(1) - 1)
				if i >= n {
					return
				}
				if err := f(i); err != nil {
					mu.Lock()
					if first == nil {
						first = err
					}
					mu.Unlock()
					return
				}
			}
		}()
	}
	wg.Wait()
	return first
}

var csrfRe = regexp.MustCompile(`name="csrf" value="([^"]+)"`)

// adminSession — вход в панель как из браузера: страница входа (cookie и токен формы), затем форма.
func adminSession(timeout time.Duration) (*http.Client, error) {
	jar, _ := cookiejar.New(nil)
	ac := &http.Client{Jar: jar, Transport: httpc.Transport, Timeout: timeout}
	resp, err := ac.Get(*serverURL + "/admin/login")
	if err != nil {
		return nil, err
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	m := csrfRe.FindSubmatch(body)
	if m == nil {
		return nil, fmt.Errorf("панель: нет формы входа (ответ %d)", resp.StatusCode)
	}
	resp, err = ac.PostForm(*serverURL+"/admin/login", url.Values{"login": {*adminLogin}, "password": {*adminPass},
		"csrf": {string(m[1])}})
	if err != nil {
		return nil, err
	}
	resp.Body.Close()
	return ac, nil
}

// adminSetMaxUsers поднимает предел аккаунтов (по умолчанию 50) через панель — как это сделал бы администратор.
func adminSetMaxUsers(max int) error {
	ac, err := adminSession(30 * time.Second)
	if err != nil {
		return err
	}
	resp, err := ac.Get(*serverURL + "/admin/settings")
	if err != nil {
		return err
	}
	body, _ := io.ReadAll(resp.Body)
	resp.Body.Close()
	m := csrfRe.FindSubmatch(body)
	if m == nil {
		return fmt.Errorf("панель: нет формы настроек (ответ %d)", resp.StatusCode)
	}
	resp, err = ac.PostForm(*serverURL+"/admin/settings", url.Values{"csrf": {string(m[1])}, "reg_mode": {"open"},
		"max_users": {strconv.Itoa(max)}, "invite_ttl": {"24"}, "name": {"NetLyro"}})
	if err != nil {
		return err
	}
	resp.Body.Close()
	if resp.StatusCode != http.StatusOK && resp.StatusCode != http.StatusSeeOther {
		return fmt.Errorf("панель: сохранение настроек — %d", resp.StatusCode)
	}
	return nil
}

// ---------- сценарий scale ----------

func runScale(rep *report) error {
	phase := time.Duration(*phaseSec) * time.Second
	n := *users
	if n < 2 || n >= *maxConns {
		return fmt.Errorf("пользователей должно быть от 2 до %d (предел сервера)", *maxConns-1)
	}
	if *adminLogin != "" {
		if err := adminSetMaxUsers(min(n+20, 1000)); err != nil {
			return fmt.Errorf("предел аккаунтов: %w", err)
		}
	}
	tag := strconv.FormatInt(time.Now().Unix()%100000, 36)
	us := make([]*user, n)
	for i := range us {
		us[i] = newUser(fmt.Sprintf("sc%s%d", tag, i))
		us[i].src = srcIP(i / *perIP)
	}

	// 1. Регистрация: пароль — Argon2id на сервере (не больше двух вычислений одновременно).
	err := measure(rep, fmt.Sprintf("регистрация %d пользователей", n), func(extra map[string]string) error {
		start := time.Now()
		if err := parallel(n, 8, func(i int) error { return us[i].register() }); err != nil {
			return fmt.Errorf("регистрация: %w", err)
		}
		extra["в_секунду"] = fmt.Sprintf("%.1f", float64(n)/time.Since(start).Seconds())
		return nil
	})
	if err != nil {
		return err
	}

	// 2. Все в сети; каждый подписан на статус watchN случайных собеседников.
	conns := make([]*conn, n)
	defer func() {
		for _, c := range conns {
			if c != nil {
				c.close()
			}
		}
	}()
	err = measure(rep, fmt.Sprintf("%d в сети, подписки на статус", n), func(extra map[string]string) error {
		start := time.Now()
		err := parallel(n, 16, func(i int) error {
			watch := make([]string, 0, *watchN)
			for _, j := range rand.Perm(n)[:min(*watchN+1, n)] {
				if j != i && len(watch) < *watchN {
					watch = append(watch, us[j].pid)
				}
			}
			c, err := openConnFrom(us[i].src, us[i].devs[0], watch)
			if err != nil {
				return fmt.Errorf("подключение %d: %w", i, err)
			}
			conns[i] = c
			return nil
		})
		if err != nil {
			return err
		}
		extra["подключились_за_с"] = fmt.Sprintf("%.1f", time.Since(start).Seconds())
		extra["соединений"] = strconv.Itoa(n)
		time.Sleep(phase)
		return nil
	})
	if err != nil {
		return err
	}

	// 3. Предел: сверх maxConns сервер отказывает (HTTP 503), уже подключённые не страдают.
	err = measure(rep, "предел соединений", func(extra map[string]string) error {
		var extraWS []*conn
		defer func() {
			for _, c := range extraWS {
				c.close()
			}
		}()
		accepted, refused := 0, 0
		free := *maxConns - n
		base := n / *perIP + 10
		for k := 0; k < free+5; k++ {
			ws, err := dialFrom(srcIP(base + k/20))
			if err != nil {
				if strings.Contains(err.Error(), "HTTP 503") {
					refused++
					continue
				}
				return fmt.Errorf("соединение сверх: %w", err)
			}
			accepted++
			extraWS = append(extraWS, &conn{ws: ws})
		}
		extra["принято_сверх"] = strconv.Itoa(accepted)
		extra["отказано"] = strconv.Itoa(refused)
		if accepted != free || refused != 5 {
			return fmt.Errorf("предел %d: принято сверх %d (ожидалось %d), отказано %d (ожидалось 5)", *maxConns, accepted, free, refused)
		}
		// уже подключённые продолжают работать
		if r := conns[0].req(map[string]any{"t": "signal", "to": us[1].devs[0].id, "data": "cGluZw"}); r["t"] != "ok" {
			return fmt.Errorf("сигнализация у предела: %v", r)
		}
		return nil
	})
	if err != nil {
		return err
	}
	time.Sleep(3 * time.Second) // сервер освобождает места закрытых соединений

	// 4–5. Сигнализация: «установка соединения» — 6 пакетов по ~1,5 КБ случайному собеседнику.
	storm := func(name string, every time.Duration, dur time.Duration) error {
		return measure(rep, name, func(extra map[string]string) error {
			var sent, failed atomic.Int64
			var received0 int64
			for _, c := range conns {
				received0 += c.signals.Load()
			}
			pad := strings.Repeat("A", 1500)
			stop := make(chan struct{})
			var wg sync.WaitGroup
			latencies.start()
			for i := range conns {
				wg.Add(1)
				go func(i int) {
					defer wg.Done()
					select {
					case <-time.After(time.Duration(rand.Int64N(int64(every)))):
					case <-stop:
						return
					}
					t := time.NewTicker(every)
					defer t.Stop()
					for {
						j := rand.IntN(n - 1)
						if j >= i {
							j++
						}
						for k := 0; k < 6; k++ {
							data := "t" + strconv.FormatInt(time.Now().UnixNano(), 10) + ":" + pad
							if r := conns[i].req(map[string]any{"t": "signal", "to": us[j].devs[0].id, "data": data}); r["t"] == "ok" {
								sent.Add(1)
							} else {
								failed.Add(1)
							}
						}
						select {
						case <-stop:
							return
						case <-t.C:
						}
					}
				}(i)
			}
			time.Sleep(dur)
			close(stop)
			wg.Wait()
			time.Sleep(2 * time.Second) // доходят последние
			cnt, q := latencies.stop()
			var received int64
			for _, c := range conns {
				received += c.signals.Load()
			}
			received -= received0
			secs := dur.Seconds()
			extra["в_секунду"] = fmt.Sprintf("%.0f", float64(sent.Load())/secs)
			extra["отправлено"] = strconv.FormatInt(sent.Load(), 10)
			extra["доставлено"] = strconv.FormatInt(received, 10)
			extra["ошибок"] = strconv.FormatInt(failed.Load(), 10)
			extra["задержка_мс_p50"] = ms(q[0])
			extra["p95"] = ms(q[1])
			extra["p99"] = ms(q[2])
			extra["макс"] = ms(q[3])
			if failed.Load() > 0 {
				return fmt.Errorf("%s: ошибок сигнализации %d", name, failed.Load())
			}
			if received < sent.Load() || cnt == 0 {
				return fmt.Errorf("%s: отправлено %d, доставлено %d", name, sent.Load(), received)
			}
			return nil
		})
	}
	if err := storm("сигнализация: обычная (раз в 60 с)", 60*time.Second, 4*phase); err != nil {
		return err
	}
	if err := storm("сигнализация: пик (раз в 5 с)", 5*time.Second, 2*phase); err != nil {
		return err
	}

	// 6. Перезапуск: все клиенты переподключаются одновременно.
	if *restartCmd == "" {
		return nil
	}
	return measure(rep, fmt.Sprintf("перезапуск, %d переподключений", n), func(extra map[string]string) error {
		for _, c := range conns {
			c.reconnect.Store(0)
		}
		start := time.Now()
		if out, err := exec.Command("sh", "-c", *restartCmd).CombinedOutput(); err != nil {
			return fmt.Errorf("перезапуск: %v %s", err, out)
		}
		deadline := time.Now().Add(120 * time.Second)
		for time.Now().Before(deadline) {
			done := 0
			for _, c := range conns {
				if c.reconnect.Load() > 0 && c.online.Load() {
					done++
				}
			}
			if done == n {
				extra["все_переподключились_за_с"] = fmt.Sprintf("%.1f", time.Since(start).Seconds())
				time.Sleep(phase / 2)
				if r := conns[n-1].req(map[string]any{"t": "signal", "to": us[0].devs[0].id, "data": "cGluZw"}); r["t"] != "ok" {
					return fmt.Errorf("сигнализация после перезапуска: %v", r)
				}
				return nil
			}
			time.Sleep(200 * time.Millisecond)
		}
		return errors.New("не все клиенты переподключились за 120 с")
	})
}
