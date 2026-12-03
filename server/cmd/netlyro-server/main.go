// netlyro-server — сервер-координатор NetLyro.
//
//	netlyro-server               запустить сервер (по умолчанию)
//	netlyro-server setup         мастер первоначальной настройки
//	netlyro-server invite        создать приглашение и вывести ссылку
//	netlyro-server admin-reset   новый пароль администратора (если забыт), 2FA выключается
//	netlyro-server backup ФАЙЛ   резервная копия аккаунтов, ключей и настроек (без сеансов)
//	netlyro-server info          адрес, режимы, отпечаток сертификата
//	netlyro-server check         проверка портов и DNS
//	netlyro-server version       версия
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"path/filepath"
	"runtime"
	"strings"
	"syscall"
	"time"

	"golang.org/x/term"

	"github.com/uproxe/NetLyro/server/internal/server"
)

func main() {
	if handled, err := runAsService(); handled {
		if err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		return
	}
	cmd := "run"
	args := os.Args[1:]
	if len(args) > 0 && !strings.HasPrefix(args[0], "-") {
		cmd, args = args[0], args[1:]
	}
	var err error
	switch cmd {
	case "run":
		err = cmdRun(args)
	case "setup":
		err = cmdSetup(args)
	case "invite":
		err = cmdInvite(args)
	case "admin-reset":
		err = cmdAdminReset(args)
	case "backup":
		err = cmdBackup(args)
	case "info":
		err = cmdInfo(args)
	case "check":
		err = cmdCheck(args)
	case "version", "-v", "--version":
		fmt.Println("netlyro-server", server.Version)
	case "help", "-h", "--help":
		fmt.Println(usage)
	default:
		err = fmt.Errorf("неизвестная команда %q\n\n%s", cmd, usage)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "Ошибка:", err)
		// Запущен двойным щелчком (Windows) — окно не должно закрыться раньше, чем ошибку прочитают.
		pauseIfOwnConsole()
		os.Exit(1)
	}
}

const usage = `Команды netlyro-server:
  (без команды)   запустить сервер
  setup           мастер первоначальной настройки
  invite          создать приглашение (-hours 24 -note "...")
  admin-reset     новый пароль администратора, двухфакторный вход выключается
  backup ФАЙЛ     резервная копия аккаунтов, ключей и настроек
  info            адрес, режимы, отпечаток сертификата
  check           проверка портов и DNS
  version         версия
Общий параметр: -data КАТАЛОГ (по умолчанию ` + "`/var/lib/netlyro`" + ` или C:\ProgramData\NetLyro)`

func dataFlag(fs *flag.FlagSet) *string {
	return fs.String("data", server.DefaultDataDir(), "каталог данных")
}

func newLogger(level string) *slog.Logger {
	l := slog.LevelInfo
	switch level {
	case "debug":
		l = slog.LevelDebug
	case "error":
		l = slog.LevelError
	}
	return slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: l}))
}

// startServer запускает сервер до отмены ctx (используется и службой Windows).
func startServer(ctx context.Context, dataDir string) error {
	cfg, err := server.LoadConfig(dataDir)
	if err != nil {
		return err
	}
	s, err := server.New(cfg, newLogger(cfg.LogLevel))
	if err != nil {
		return err
	}
	defer s.Close()
	return s.Run(ctx)
}

func cmdRun(args []string) error {
	fs := flag.NewFlagSet("run", flag.ExitOnError)
	data := dataFlag(fs)
	_ = fs.Parse(args)
	// Не настроен и запущен в консоли (например, двойным щелчком на Windows) — сначала мастер.
	if _, err := server.LoadConfig(*data); errors.Is(err, os.ErrNotExist) && term.IsTerminal(int(os.Stdin.Fd())) {
		fmt.Print("Сервер ещё не настроен — запускаю мастер настройки.\n\n")
		o := server.SetupOptions{AdminPassword: os.Getenv("NETLYRO_ADMIN_PASSWORD")}
		if err := server.RunSetup(*data, os.Stdin, os.Stdout, o); err != nil {
			return err
		}
		fmt.Println("\nЗапускаю сервер. Он работает, пока открыто это окно (Ctrl+C — остановить).")
		if runtime.GOOS == "windows" {
			fmt.Println("Чтобы сервер работал постоянно, установите его службой Windows — см. README.")
		}
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	return startServer(ctx, *data)
}

func cmdSetup(args []string) error {
	fs := flag.NewFlagSet("setup", flag.ExitOnError)
	data := dataFlag(fs)
	var o server.SetupOptions
	fs.StringVar(&o.Host, "host", "", "домен или IP сервера")
	fs.StringVar(&o.Listen, "listen", "", "адрес HTTPS, по умолчанию :443")
	fs.StringVar(&o.TLSMode, "tls", "", "acme, files или self")
	fs.StringVar(&o.CertFile, "cert", "", "файл сертификата (для -tls files)")
	fs.StringVar(&o.KeyFile, "key", "", "файл ключа (для -tls files)")
	fs.StringVar(&o.ACMEEmail, "email", "", "почта для Let's Encrypt")
	fs.StringVar(&o.RegMode, "registration", "", "invite или open")
	fs.StringVar(&o.AdminLogin, "admin", "", "логин администратора")
	fs.StringVar(&o.TURNMode, "turn", "", "builtin, external или off")
	fs.StringVar(&o.TURNHost, "turn-host", "", "адрес внешнего TURN")
	fs.IntVar(&o.TURNPort, "turn-port", 0, "порт TURN, по умолчанию 3478")
	fs.StringVar(&o.TURNPublicIP, "turn-public-ip", "", "внешний IPv4 для встроенного TURN")
	fs.BoolVar(&o.AllowPrivatePeers, "turn-allow-private", false, "разрешить ретрансляцию на частные адреса (только для испытаний)")
	fs.BoolVar(&o.NonInteractive, "yes", false, "без вопросов (пароль администратора — в NETLYRO_ADMIN_PASSWORD)")
	fs.BoolVar(&o.Force, "force", false, "перезаписать существующие настройки")
	_ = fs.Parse(args)
	o.AdminPassword = os.Getenv("NETLYRO_ADMIN_PASSWORD")
	return server.RunSetup(*data, os.Stdin, os.Stdout, o)
}

func openServer(dataDir string) (*server.Server, error) {
	cfg, err := server.LoadConfig(dataDir)
	if err != nil {
		return nil, err
	}
	return server.New(cfg, newLogger("error"))
}

func cmdInvite(args []string) error {
	fs := flag.NewFlagSet("invite", flag.ExitOnError)
	data := dataFlag(fs)
	hours := fs.Int("hours", 24, "срок действия, часов (1–168)")
	note := fs.String("note", "", "заметка")
	_ = fs.Parse(args)
	if *hours < 1 || *hours > 168 {
		return fmt.Errorf("срок — от 1 до 168 часов")
	}
	s, err := openServer(*data)
	if err != nil {
		return err
	}
	defer s.Close()
	link, err := s.CreateInvite(time.Duration(*hours)*time.Hour, *note)
	if err != nil {
		return err
	}
	fmt.Printf("Приглашение на %d ч, одноразовое:\n%s\n", *hours, link)
	return nil
}

func cmdAdminReset(args []string) error {
	fs := flag.NewFlagSet("admin-reset", flag.ExitOnError)
	data := dataFlag(fs)
	login := fs.String("login", "", "логин администратора (по умолчанию первый)")
	_ = fs.Parse(args)
	st, err := server.OpenStore(*data)
	if err != nil {
		return err
	}
	defer st.Close()
	if *login == "" {
		*login = st.FirstAdminLogin()
	}
	if *login == "" {
		*login = "admin"
	}
	pass := server.RandomID(15)
	h, err := server.HashPassword(pass)
	if err != nil {
		return err
	}
	if err := st.CreateAdmin(*login, h); err != nil {
		return err
	}
	if a, err := st.AdminByLogin(*login); err == nil {
		_ = st.DeleteAdminSessions(a.ID)
	}
	fmt.Printf("Администратор %s, новый пароль: %s\nДвухфакторный вход выключен. Смените пароль в панели.\n", *login, pass)
	return nil
}

func cmdBackup(args []string) error {
	fs := flag.NewFlagSet("backup", flag.ExitOnError)
	data := dataFlag(fs)
	_ = fs.Parse(args)
	if fs.NArg() != 1 {
		return fmt.Errorf("укажите файл: netlyro-server backup /root/netlyro-backup.db")
	}
	dest, _ := filepath.Abs(fs.Arg(0))
	st, err := server.OpenStore(*data)
	if err != nil {
		return err
	}
	defer st.Close()
	if err := st.Backup(dest); err != nil {
		return err
	}
	fmt.Printf("Резервная копия: %s\nСохраните вместе с ней каталог настроек: %s (config.json и tls/).\nПереписки в копии нет — её нет и на сервере.\n",
		dest, *data)
	return nil
}

func cmdInfo(args []string) error {
	fs := flag.NewFlagSet("info", flag.ExitOnError)
	data := dataFlag(fs)
	_ = fs.Parse(args)
	cfg, err := server.LoadConfig(*data)
	if err != nil {
		return err
	}
	st, err := server.OpenStore(*data)
	if err != nil {
		return err
	}
	defer st.Close()
	fp := server.Fingerprint(cfg)
	fmt.Printf("Адрес: %s\nHTTPS: %s\nTURN: %s\nРегистрация: %s\nАккаунтов: %d\nПанель: https://%s/admin\nСсылка на сервер: %s\n",
		cfg.PublicAddr(), cfg.TLS.Mode, cfg.TURN.Mode, st.Setting(server.SetRegMode, server.RegInvite), st.CountUsers(),
		cfg.PublicAddr(), server.ServerLink(cfg, fp))
	if fp != "" {
		fmt.Println("Отпечаток сертификата:", fp)
	}
	fmt.Println("Порты:", strings.Join(server.FirewallPorts(cfg), ", "))
	return nil
}

func cmdCheck(args []string) error {
	fs := flag.NewFlagSet("check", flag.ExitOnError)
	data := dataFlag(fs)
	_ = fs.Parse(args)
	cfg, err := server.LoadConfig(*data)
	if err != nil {
		return err
	}
	for _, l := range server.CheckNetwork(cfg) {
		fmt.Println(l)
	}
	return nil
}
