package server

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	_ "modernc.org/sqlite" // SQLite на чистом Go: без CGO, собирается под Linux и Windows
)

// Store — вся работа с SQLite. Переписки здесь нет: только учётные записи, устройства
// с открытыми ключами, подписанные списки устройств, одноразовые ключи Olm, приглашения,
// сеансы, зашифрованное состояние аккаунтов и настройки.
//
// Одно соединение: SQLite всё равно пишет последовательно, а для 50 пользователей это
// проще и экономнее по памяти. Поэтому внутри Store нельзя держать открытый *sql.Rows
// и одновременно делать другой запрос.
type Store struct {
	db   *sql.DB
	path string
}

// Ошибки хранилища.
var (
	ErrNotFound        = errors.New("не найдено")
	ErrInviteInvalid   = errors.New("приглашение недействительно")
	ErrLoginTaken      = errors.New("логин занят")
	ErrUserLimit       = errors.New("достигнут предел числа учётных записей")
	ErrDeviceLimit     = errors.New("достигнут предел числа устройств")
	ErrListVersion     = errors.New("версия списка устройств должна быть больше текущей")
	ErrListDevices     = errors.New("список устройств не совпадает с зарегистрированными устройствами")
	ErrVersionConflict = errors.New("состояние изменено другим устройством")
	ErrNotResetPending = errors.New("аккаунт не находится в режиме восстановления")
	ErrDeviceIDTaken   = errors.New("идентификатор устройства занят")
)

// MaxDevicesPerUser — предел устройств на аккаунт.
const MaxDevicesPerUser = 10

const schema = `
CREATE TABLE IF NOT EXISTS settings (
	key   TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS users (
	id               INTEGER PRIMARY KEY,
	login            TEXT NOT NULL UNIQUE,
	public_id        TEXT NOT NULL UNIQUE,
	pass_hash        TEXT NOT NULL,
	account_key      TEXT NOT NULL,
	created_at       INTEGER NOT NULL,
	blocked          INTEGER NOT NULL DEFAULT 0,
	pass_must_change INTEGER NOT NULL DEFAULT 0,
	reset_pending    INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS devices (
	id         TEXT PRIMARY KEY,
	user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
	name       TEXT NOT NULL,
	platform   TEXT NOT NULL,
	curve      TEXT NOT NULL,
	ed         TEXT NOT NULL,
	created_at INTEGER NOT NULL,
	last_seen  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS devices_user ON devices(user_id);
CREATE TABLE IF NOT EXISTS device_lists (
	user_id    INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
	version    INTEGER NOT NULL,
	list       BLOB NOT NULL,
	sig        TEXT NOT NULL,
	updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS one_time_keys (
	device_id TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
	key_id    TEXT NOT NULL,
	key       TEXT NOT NULL,
	fallback  INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (device_id, key_id)
);
CREATE TABLE IF NOT EXISTS sessions (
	token_hash BLOB PRIMARY KEY,
	device_id  TEXT NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
	created_at INTEGER NOT NULL,
	last_used  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS sessions_device ON sessions(device_id);
CREATE TABLE IF NOT EXISTS invites (
	token_hash BLOB PRIMARY KEY,
	created_at INTEGER NOT NULL,
	expires_at INTEGER NOT NULL,
	used_at    INTEGER,
	used_by    TEXT,
	revoked    INTEGER NOT NULL DEFAULT 0,
	note       TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS account_state (
	user_id    INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
	version    INTEGER NOT NULL,
	blob       BLOB NOT NULL,
	updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS admins (
	id          INTEGER PRIMARY KEY,
	login       TEXT NOT NULL UNIQUE,
	pass_hash   TEXT NOT NULL,
	totp_secret TEXT NOT NULL DEFAULT '',
	created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_sessions (
	token_hash BLOB PRIMARY KEY,
	admin_id   INTEGER NOT NULL REFERENCES admins(id) ON DELETE CASCADE,
	csrf       TEXT NOT NULL,
	created_at INTEGER NOT NULL,
	expires_at INTEGER NOT NULL
);
`

// OpenStore открывает (или создаёт) базу в каталоге данных.
func OpenStore(dataDir string) (*Store, error) {
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		return nil, err
	}
	path := filepath.Join(dataDir, "netlyro.db")
	_, statErr := os.Stat(path)
	fresh := errors.Is(statErr, os.ErrNotExist)

	// secure_delete — удалённые записи затираются нулями внутри файла базы;
	// WAL с ограничением размера журнала; кэш 2 МБ, чтобы не расходовать память.
	dsn := "file:" + filepath.ToSlash(path) +
		"?_pragma=busy_timeout(5000)" +
		"&_pragma=foreign_keys(1)" +
		"&_pragma=secure_delete(1)" +
		"&_pragma=journal_mode(WAL)" +
		"&_pragma=synchronous(NORMAL)" +
		"&_pragma=journal_size_limit(1048576)" +
		"&_pragma=cache_size(-2000)" +
		"&_pragma=temp_store(MEMORY)" +
		"&_txlock=immediate"
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	db.SetMaxIdleConns(1)
	db.SetConnMaxLifetime(0)
	if fresh {
		// auto_vacuum задаётся до создания таблиц: файл уменьшается после удалений
		if _, err := db.Exec("PRAGMA auto_vacuum=INCREMENTAL"); err != nil {
			db.Close()
			return nil, err
		}
	}
	if _, err := db.Exec(schema); err != nil {
		db.Close()
		return nil, fmt.Errorf("создание таблиц: %w", err)
	}
	_ = os.Chmod(path, 0o600)
	return &Store{db: db, path: path}, nil
}

// Close закрывает базу, перед этим сбрасывая журнал в основной файл.
func (s *Store) Close() error {
	_, _ = s.db.Exec("PRAGMA wal_checkpoint(TRUNCATE)")
	return s.db.Close()
}

// Path — путь к файлу базы.
func (s *Store) Path() string { return s.path }

func nowMs() int64 { return time.Now().UnixMilli() }

// ---------- настройки ----------

// Setting возвращает значение настройки или def.
func (s *Store) Setting(key, def string) string {
	var v string
	if err := s.db.QueryRow("SELECT value FROM settings WHERE key=?", key).Scan(&v); err != nil {
		return def
	}
	return v
}

// SetSetting сохраняет настройку.
func (s *Store) SetSetting(key, value string) error {
	_, err := s.db.Exec("INSERT INTO settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value", key, value)
	return err
}

// ---------- пользователи ----------

// User — учётная запись.
type User struct {
	ID             int64
	Login          string
	PublicID       string
	PassHash       string
	AccountKey     string
	CreatedAt      int64
	Blocked        bool
	PassMustChange bool
	ResetPending   bool
	Devices        int // заполняется только в ListUsers
}

const userCols = "id, login, public_id, pass_hash, account_key, created_at, blocked, pass_must_change, reset_pending"

func scanUser(row interface{ Scan(...any) error }) (*User, error) {
	u := &User{}
	var blocked, mustChange, reset int
	if err := row.Scan(&u.ID, &u.Login, &u.PublicID, &u.PassHash, &u.AccountKey, &u.CreatedAt, &blocked, &mustChange, &reset); err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			return nil, ErrNotFound
		}
		return nil, err
	}
	u.Blocked, u.PassMustChange, u.ResetPending = blocked != 0, mustChange != 0, reset != 0
	return u, nil
}

// Алфавит Crockford base32 без похожих символов (нет I, L, O, U).
const idAlphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"

// NewPublicID — случайный публичный идентификатор из 8 символов (40 бит).
func NewPublicID() string {
	b := make([]byte, 8)
	if _, err := rand.Read(b); err != nil {
		panic(err)
	}
	for i := range b {
		b[i] = idAlphabet[int(b[i])%32] // 256 делится на 32 — без перекоса
	}
	return string(b)
}

// NormalizePublicID приводит ввод вида «k7q3-9fx2» к «K7Q39FX2» (похожие буквы заменяются цифрами).
func NormalizePublicID(s string) string {
	return strings.NewReplacer("-", "", " ", "", "O", "0", "I", "1", "L", "1").Replace(strings.ToUpper(strings.TrimSpace(s)))
}

// FormatPublicID — «K7Q39FX2» → «K7Q3-9FX2».
func FormatPublicID(id string) string {
	if len(id) != 8 {
		return id
	}
	return id[:4] + "-" + id[4:]
}

func isUniqueErr(err error) bool {
	return err != nil && (strings.Contains(err.Error(), "UNIQUE") || strings.Contains(err.Error(), "PRIMARY KEY"))
}

// NewAccount — данные для создания аккаунта с первым устройством.
type NewAccount struct {
	Login      string
	PassHash   string
	AccountKey string
	Device     Device
	List       []byte // подписанный список устройств с одним устройством
	ListSig    string
	ListVer    int64
	InviteHash []byte // nil — открытая регистрация
	MaxUsers   int
}

// CreateUser создаёт пользователя с первым устройством. Приглашение (если есть)
// погашается в той же транзакции: одну ссылку нельзя использовать дважды даже
// одновременными запросами.
func (s *Store) CreateUser(a NewAccount) (*User, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	now := nowMs()
	var n int
	if err := tx.QueryRow("SELECT COUNT(*) FROM users").Scan(&n); err != nil {
		return nil, err
	}
	if n >= a.MaxUsers {
		return nil, ErrUserLimit
	}
	var exists int
	if err := tx.QueryRow("SELECT COUNT(*) FROM users WHERE login=?", a.Login).Scan(&exists); err != nil {
		return nil, err
	}
	if exists > 0 {
		return nil, ErrLoginTaken
	}
	if a.InviteHash != nil {
		res, err := tx.Exec(`UPDATE invites SET used_at=?, used_by=? WHERE token_hash=? AND used_at IS NULL AND revoked=0 AND expires_at>?`,
			now, a.Login, a.InviteHash, now)
		if err != nil {
			return nil, err
		}
		if c, _ := res.RowsAffected(); c != 1 {
			return nil, ErrInviteInvalid
		}
	}
	var uid int64
	var pid string
	for i := 0; ; i++ {
		pid = NewPublicID()
		res, err := tx.Exec("INSERT INTO users(login, public_id, pass_hash, account_key, created_at) VALUES(?,?,?,?,?)",
			a.Login, pid, a.PassHash, a.AccountKey, now)
		if isUniqueErr(err) && i < 5 {
			continue // совпал случайный идентификатор — берём другой
		}
		if err != nil {
			return nil, err
		}
		uid, _ = res.LastInsertId()
		break
	}
	d := a.Device
	d.UserID, d.CreatedAt, d.LastSeen = uid, now, now
	if err := insertDevice(tx, d); err != nil {
		return nil, err
	}
	if _, err := tx.Exec("INSERT INTO device_lists(user_id, version, list, sig, updated_at) VALUES(?,?,?,?,?)",
		uid, a.ListVer, a.List, a.ListSig, now); err != nil {
		return nil, err
	}
	if err := tx.Commit(); err != nil {
		return nil, err
	}
	return &User{ID: uid, Login: a.Login, PublicID: pid, PassHash: a.PassHash, AccountKey: a.AccountKey, CreatedAt: now}, nil
}

// UserByLogin ищет пользователя по логину.
func (s *Store) UserByLogin(login string) (*User, error) {
	return scanUser(s.db.QueryRow("SELECT "+userCols+" FROM users WHERE login=?", login))
}

// UserByID ищет пользователя по номеру.
func (s *Store) UserByID(id int64) (*User, error) {
	return scanUser(s.db.QueryRow("SELECT "+userCols+" FROM users WHERE id=?", id))
}

// UserByPublicID ищет пользователя по публичному идентификатору.
func (s *Store) UserByPublicID(pid string) (*User, error) {
	return scanUser(s.db.QueryRow("SELECT "+userCols+" FROM users WHERE public_id=?", pid))
}

// CountUsers — число учётных записей.
func (s *Store) CountUsers() int {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM users").Scan(&n)
	return n
}

// ListUsers — все пользователи с числом устройств.
func (s *Store) ListUsers() ([]User, error) {
	rows, err := s.db.Query(`SELECT ` + userCols + `, (SELECT COUNT(*) FROM devices d WHERE d.user_id=users.id)
		FROM users ORDER BY login`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []User
	for rows.Next() {
		var u User
		var blocked, mustChange, reset int
		if err := rows.Scan(&u.ID, &u.Login, &u.PublicID, &u.PassHash, &u.AccountKey, &u.CreatedAt, &blocked, &mustChange, &reset, &u.Devices); err != nil {
			return nil, err
		}
		u.Blocked, u.PassMustChange, u.ResetPending = blocked != 0, mustChange != 0, reset != 0
		out = append(out, u)
	}
	return out, rows.Err()
}

func boolInt(b bool) int {
	if b {
		return 1
	}
	return 0
}

// SetBlocked блокирует или разблокирует пользователя. Блокировка завершает все сеансы.
func (s *Store) SetBlocked(uid int64, blocked bool) error {
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	if _, err := tx.Exec("UPDATE users SET blocked=? WHERE id=?", boolInt(blocked), uid); err != nil {
		return err
	}
	if blocked {
		if _, err := tx.Exec("DELETE FROM sessions WHERE device_id IN (SELECT id FROM devices WHERE user_id=?)", uid); err != nil {
			return err
		}
	}
	return tx.Commit()
}

// DeleteUser удаляет пользователя со всеми устройствами, ключами и состоянием.
func (s *Store) DeleteUser(uid int64) error {
	_, err := s.db.Exec("DELETE FROM users WHERE id=?", uid)
	return err
}

// SetPassword меняет хеш пароля; mustChange — пароль временный, пользователь должен его сменить.
func (s *Store) SetPassword(uid int64, hash string, mustChange bool) error {
	_, err := s.db.Exec("UPDATE users SET pass_hash=?, pass_must_change=? WHERE id=?", hash, boolInt(mustChange), uid)
	return err
}

// ResetAccount — все устройства потеряны. Удаляются устройства (с ключами и сеансами),
// список устройств, ключ аккаунта и зашифрованное состояние; ставится временный пароль.
// Первое новое устройство создаст новый ключ аккаунта (RecoverAccount), собеседники
// увидят предупреждение о смене ключа. Старую переписку это не раскрывает: её на сервере нет.
func (s *Store) ResetAccount(uid int64, passHash string) error {
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	for _, q := range []string{
		"DELETE FROM devices WHERE user_id=?",
		"DELETE FROM device_lists WHERE user_id=?",
		"DELETE FROM account_state WHERE user_id=?",
	} {
		if _, err := tx.Exec(q, uid); err != nil {
			return err
		}
	}
	if _, err := tx.Exec("UPDATE users SET pass_hash=?, pass_must_change=1, reset_pending=1, account_key='' WHERE id=?", passHash, uid); err != nil {
		return err
	}
	return tx.Commit()
}

// RecoverAccount — первое устройство после сброса: новый ключ аккаунта и список устройств.
func (s *Store) RecoverAccount(uid int64, accountKey string, d Device, list []byte, sig string, ver int64) error {
	tx, err := s.db.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var reset, devs int
	if err := tx.QueryRow("SELECT reset_pending, (SELECT COUNT(*) FROM devices WHERE user_id=?) FROM users WHERE id=?", uid, uid).Scan(&reset, &devs); err != nil {
		return err
	}
	if reset != 1 || devs != 0 {
		return ErrNotResetPending
	}
	now := nowMs()
	d.UserID, d.CreatedAt, d.LastSeen = uid, now, now
	if err := insertDevice(tx, d); err != nil {
		return err
	}
	if _, err := tx.Exec("UPDATE users SET account_key=?, reset_pending=0 WHERE id=?", accountKey, uid); err != nil {
		return err
	}
	if _, err := tx.Exec(`INSERT INTO device_lists(user_id, version, list, sig, updated_at) VALUES(?,?,?,?,?)
		ON CONFLICT(user_id) DO UPDATE SET version=excluded.version, list=excluded.list, sig=excluded.sig, updated_at=excluded.updated_at`,
		uid, ver, list, sig, now); err != nil {
		return err
	}
	return tx.Commit()
}

// ---------- устройства и подписанный список ----------

// Device — устройство пользователя. Ключи — только открытые части.
type Device struct {
	ID        string
	UserID    int64
	Name      string
	Platform  string
	Curve     string // Curve25519 (Olm)
	Ed        string // Ed25519 устройства
	CreatedAt int64
	LastSeen  int64
}

func insertDevice(tx *sql.Tx, d Device) error {
	_, err := tx.Exec(`INSERT INTO devices(id, user_id, name, platform, curve, ed, created_at, last_seen) VALUES(?,?,?,?,?,?,?,?)`,
		d.ID, d.UserID, d.Name, d.Platform, d.Curve, d.Ed, d.CreatedAt, d.LastSeen)
	if isUniqueErr(err) {
		return ErrDeviceIDTaken
	}
	return err
}

const deviceCols = "id, user_id, name, platform, curve, ed, created_at, last_seen"

func scanDevice(row interface{ Scan(...any) error }) (*Device, error) {
	d := &Device{}
	if err := row.Scan(&d.ID, &d.UserID, &d.Name, &d.Platform, &d.Curve, &d.Ed, &d.CreatedAt, &d.LastSeen); err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			return nil, ErrNotFound
		}
		return nil, err
	}
	return d, nil
}

// DevicesOf — устройства пользователя.
func (s *Store) DevicesOf(uid int64) ([]Device, error) {
	rows, err := s.db.Query("SELECT "+deviceCols+" FROM devices WHERE user_id=? ORDER BY created_at", uid)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []Device
	for rows.Next() {
		d, err := scanDevice(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, *d)
	}
	return out, rows.Err()
}

// DeviceByID ищет устройство.
func (s *Store) DeviceByID(id string) (*Device, error) {
	return scanDevice(s.db.QueryRow("SELECT "+deviceCols+" FROM devices WHERE id=?", id))
}

// DeviceExists — занят ли идентификатор устройства.
func (s *Store) DeviceExists(id string) bool {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM devices WHERE id=?", id).Scan(&n)
	return n > 0
}

// CountDevices — всего устройств на сервере.
func (s *Store) CountDevices() int {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM devices").Scan(&n)
	return n
}

// DeleteDevice удаляет устройство (из панели администратора): открытые ключи, одноразовые
// ключи и сеансы. Подписанный список не меняется — его переподпишет владелец.
func (s *Store) DeleteDevice(id string) error {
	_, err := s.db.Exec("DELETE FROM devices WHERE id=?", id)
	return err
}

// TouchDevice обновляет время последнего подключения (видно только владельцу).
func (s *Store) TouchDevice(id string) {
	_, _ = s.db.Exec("UPDATE devices SET last_seen=? WHERE id=?", nowMs(), id)
}

// DeviceListRecord — подписанный список устройств в базе.
type DeviceListRecord struct {
	Version int64
	List    []byte
	Sig     string
}

// DeviceList возвращает текущий подписанный список устройств пользователя.
func (s *Store) DeviceList(uid int64) (*DeviceListRecord, error) {
	r := &DeviceListRecord{}
	err := s.db.QueryRow("SELECT version, list, sig FROM device_lists WHERE user_id=?", uid).Scan(&r.Version, &r.List, &r.Sig)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, ErrNotFound
	}
	return r, err
}

// ApplyDeviceList принимает новый подписанный список (подпись уже проверена). Каждое
// устройство списка должно быть уже зарегистрировано с теми же ключами — или быть
// добавляемым устройством add. Устройства, которых в списке нет, удаляются.
// newAccountKey != "" — одновременно сменить ключ аккаунта. Возвращает удалённые устройства.
func (s *Store) ApplyDeviceList(uid int64, dl *DeviceList, raw []byte, sig string, add *Device, newAccountKey string) ([]string, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	var cur int64
	if err := tx.QueryRow("SELECT version FROM device_lists WHERE user_id=?", uid).Scan(&cur); err != nil && !errors.Is(err, sql.ErrNoRows) {
		return nil, err
	}
	if dl.Version <= cur {
		return nil, ErrListVersion
	}
	rows, err := tx.Query("SELECT id, curve, ed FROM devices WHERE user_id=?", uid)
	if err != nil {
		return nil, err
	}
	existing := map[string][2]string{}
	for rows.Next() {
		var id, c, e string
		if err := rows.Scan(&id, &c, &e); err != nil {
			rows.Close()
			return nil, err
		}
		existing[id] = [2]string{c, e}
	}
	rows.Close()
	if len(dl.Devices) > MaxDevicesPerUser {
		return nil, ErrDeviceLimit
	}
	listed := map[string]bool{}
	addListed := false
	for _, ld := range dl.Devices {
		listed[ld.ID] = true
		if k, ok := existing[ld.ID]; ok {
			if k[0] != ld.Curve || k[1] != ld.Ed {
				return nil, ErrListDevices
			}
			continue
		}
		if add != nil && ld.ID == add.ID && ld.Curve == add.Curve && ld.Ed == add.Ed {
			addListed = true
			continue
		}
		return nil, ErrListDevices
	}
	if add != nil && !addListed {
		return nil, ErrListDevices
	}
	var removed []string
	for id := range existing {
		if !listed[id] {
			if _, err := tx.Exec("DELETE FROM devices WHERE id=?", id); err != nil {
				return nil, err
			}
			removed = append(removed, id)
		}
	}
	now := nowMs()
	if add != nil {
		d := *add
		d.UserID, d.CreatedAt, d.LastSeen = uid, now, now
		if err := insertDevice(tx, d); err != nil {
			return nil, err
		}
	}
	if newAccountKey != "" {
		if _, err := tx.Exec("UPDATE users SET account_key=? WHERE id=?", newAccountKey, uid); err != nil {
			return nil, err
		}
	}
	if _, err := tx.Exec(`INSERT INTO device_lists(user_id, version, list, sig, updated_at) VALUES(?,?,?,?,?)
		ON CONFLICT(user_id) DO UPDATE SET version=excluded.version, list=excluded.list, sig=excluded.sig, updated_at=excluded.updated_at`,
		uid, dl.Version, raw, sig, now); err != nil {
		return nil, err
	}
	return removed, tx.Commit()
}

// ---------- сеансы ----------

// CreateSession сохраняет хеш токена сеанса (сам токен на сервере не хранится).
func (s *Store) CreateSession(tokenHash []byte, deviceID string) error {
	now := nowMs()
	_, err := s.db.Exec("INSERT INTO sessions(token_hash, device_id, created_at, last_used) VALUES(?,?,?,?)", tokenHash, deviceID, now, now)
	return err
}

// SessionDevice возвращает устройство и пользователя сеанса и обновляет время использования.
func (s *Store) SessionDevice(tokenHash []byte) (*Device, *User, error) {
	var devID string
	if err := s.db.QueryRow("SELECT device_id FROM sessions WHERE token_hash=?", tokenHash).Scan(&devID); err != nil {
		if errors.Is(err, sql.ErrNoRows) {
			return nil, nil, ErrNotFound
		}
		return nil, nil, err
	}
	d, err := s.DeviceByID(devID)
	if err != nil {
		return nil, nil, err
	}
	u, err := s.UserByID(d.UserID)
	if err != nil {
		return nil, nil, err
	}
	_, _ = s.db.Exec("UPDATE sessions SET last_used=? WHERE token_hash=?", nowMs(), tokenHash)
	return d, u, nil
}

// DeleteSessionsOfUser завершает все сеансы пользователя, кроме keep (может быть nil).
func (s *Store) DeleteSessionsOfUser(uid int64, keep []byte) error {
	if keep == nil {
		keep = []byte{} // с NULL сравнение «<>» не удалило бы ничего
	}
	_, err := s.db.Exec(`DELETE FROM sessions WHERE device_id IN (SELECT id FROM devices WHERE user_id=?) AND token_hash<>?`, uid, keep)
	return err
}

// DeleteSessionsOfDevice завершает сеансы устройства.
func (s *Store) DeleteSessionsOfDevice(devID string) error {
	_, err := s.db.Exec("DELETE FROM sessions WHERE device_id=?", devID)
	return err
}

// ---------- одноразовые ключи Olm ----------

// OneTimeKey — открытый одноразовый или резервный ключ устройства.
type OneTimeKey struct {
	ID       string `json:"id"`
	Key      string `json:"key"`
	Fallback bool   `json:"fallback,omitempty"`
}

// MaxOneTimeKeys — сколько одноразовых ключей хранится на устройство.
const MaxOneTimeKeys = 50

// AddOneTimeKeys добавляет ключи (не больше MaxOneTimeKeys); резервный ключ заменяет прежний.
// Возвращает, сколько одноразовых ключей теперь у устройства.
func (s *Store) AddOneTimeKeys(devID string, keys []OneTimeKey, fallback *OneTimeKey) (int, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return 0, err
	}
	defer tx.Rollback()
	var have int
	if err := tx.QueryRow("SELECT COUNT(*) FROM one_time_keys WHERE device_id=? AND fallback=0", devID).Scan(&have); err != nil {
		return 0, err
	}
	for _, k := range keys {
		if have >= MaxOneTimeKeys {
			break
		}
		res, err := tx.Exec("INSERT OR IGNORE INTO one_time_keys(device_id, key_id, key, fallback) VALUES(?,?,?,0)", devID, k.ID, k.Key)
		if err != nil {
			return 0, err
		}
		if c, _ := res.RowsAffected(); c == 1 {
			have++
		}
	}
	if fallback != nil {
		if _, err := tx.Exec("DELETE FROM one_time_keys WHERE device_id=? AND fallback=1", devID); err != nil {
			return 0, err
		}
		if _, err := tx.Exec("INSERT OR REPLACE INTO one_time_keys(device_id, key_id, key, fallback) VALUES(?,?,?,1)", devID, fallback.ID, fallback.Key); err != nil {
			return 0, err
		}
	}
	return have, tx.Commit()
}

// CountOneTimeKeys — сколько одноразовых ключей осталось у устройства.
func (s *Store) CountOneTimeKeys(devID string) int {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM one_time_keys WHERE device_id=? AND fallback=0", devID).Scan(&n)
	return n
}

// ClaimKey выдаёт один одноразовый ключ и удаляет его; если одноразовых не осталось —
// резервный (он не удаляется, его заменит само устройство).
func (s *Store) ClaimKey(devID string) (*OneTimeKey, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	k := &OneTimeKey{}
	var fb int
	err = tx.QueryRow("SELECT key_id, key, fallback FROM one_time_keys WHERE device_id=? ORDER BY fallback, rowid LIMIT 1", devID).Scan(&k.ID, &k.Key, &fb)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, ErrNotFound
	}
	if err != nil {
		return nil, err
	}
	k.Fallback = fb != 0
	if !k.Fallback {
		if _, err := tx.Exec("DELETE FROM one_time_keys WHERE device_id=? AND key_id=?", devID, k.ID); err != nil {
			return nil, err
		}
	}
	return k, tx.Commit()
}

// ---------- приглашения ----------

// Invite — приглашение (сам токен не хранится, только хеш).
type Invite struct {
	ID        string // первые 12 символов hex хеша — для отзыва из панели
	CreatedAt int64
	ExpiresAt int64
	UsedAt    int64
	UsedBy    string
	Revoked   bool
	Note      string
}

// CreateInvite сохраняет приглашение.
func (s *Store) CreateInvite(tokenHash []byte, expires time.Time, note string) error {
	_, err := s.db.Exec("INSERT INTO invites(token_hash, created_at, expires_at, note) VALUES(?,?,?,?)", tokenHash, nowMs(), expires.UnixMilli(), note)
	return err
}

// InviteValid проверяет приглашение, не погашая его.
func (s *Store) InviteValid(tokenHash []byte) bool {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM invites WHERE token_hash=? AND used_at IS NULL AND revoked=0 AND expires_at>?", tokenHash, nowMs()).Scan(&n)
	return n == 1
}

// ListInvites — приглашения за последние 30 дней.
func (s *Store) ListInvites() ([]Invite, error) {
	rows, err := s.db.Query(`SELECT lower(hex(token_hash)), created_at, expires_at, COALESCE(used_at,0), COALESCE(used_by,''), revoked, note
		FROM invites WHERE created_at > ? ORDER BY created_at DESC`, nowMs()-30*24*3600*1000)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []Invite
	for rows.Next() {
		var inv Invite
		var hexHash string
		var revoked int
		if err := rows.Scan(&hexHash, &inv.CreatedAt, &inv.ExpiresAt, &inv.UsedAt, &inv.UsedBy, &revoked, &inv.Note); err != nil {
			return nil, err
		}
		inv.ID = hexHash[:12]
		inv.Revoked = revoked != 0
		out = append(out, inv)
	}
	return out, rows.Err()
}

// RevokeInvite отзывает неиспользованное приглашение по ID из ListInvites.
func (s *Store) RevokeInvite(id string) error {
	if len(id) != 12 {
		return ErrNotFound
	}
	res, err := s.db.Exec("UPDATE invites SET revoked=1 WHERE lower(substr(hex(token_hash),1,12))=? AND used_at IS NULL", strings.ToLower(id))
	if err != nil {
		return err
	}
	if c, _ := res.RowsAffected(); c == 0 {
		return ErrNotFound
	}
	return nil
}

// ---------- зашифрованное состояние аккаунта ----------

// MaxAccountStateBytes — предел зашифрованного состояния (контакты и политика очистки).
const MaxAccountStateBytes = 64 * 1024

// AccountState возвращает зашифрованное состояние и его версию (0 — ещё не сохранялось).
// Сервер его не читает: оно зашифровано ключом, который есть только у устройств владельца.
func (s *Store) AccountState(uid int64) (int64, []byte, error) {
	var v int64
	var blob []byte
	err := s.db.QueryRow("SELECT version, blob FROM account_state WHERE user_id=?", uid).Scan(&v, &blob)
	if errors.Is(err, sql.ErrNoRows) {
		return 0, nil, nil
	}
	return v, blob, err
}

// PutAccountState сохраняет новое состояние, если версия совпадает с текущей —
// так изменения, сделанные одновременно на двух устройствах, не теряются молча.
func (s *Store) PutAccountState(uid int64, baseVersion int64, blob []byte) (int64, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return 0, err
	}
	defer tx.Rollback()
	var cur int64
	err = tx.QueryRow("SELECT version FROM account_state WHERE user_id=?", uid).Scan(&cur)
	if err != nil && !errors.Is(err, sql.ErrNoRows) {
		return 0, err
	}
	if cur != baseVersion {
		return cur, ErrVersionConflict
	}
	next := cur + 1
	if _, err := tx.Exec(`INSERT INTO account_state(user_id, version, blob, updated_at) VALUES(?,?,?,?)
		ON CONFLICT(user_id) DO UPDATE SET version=excluded.version, blob=excluded.blob, updated_at=excluded.updated_at`,
		uid, next, blob, nowMs()); err != nil {
		return 0, err
	}
	return next, tx.Commit()
}

// ---------- обслуживание ----------

// Cleanup удаляет сеансы, не использованные 90 дней, просроченные сеансы панели и старые
// приглашения (созданные больше 30 дней назад и уже недействительные).
func (s *Store) Cleanup(now time.Time) {
	_, _ = s.db.Exec("DELETE FROM sessions WHERE last_used<?", now.Add(-90*24*time.Hour).UnixMilli())
	_, _ = s.db.Exec("DELETE FROM admin_sessions WHERE expires_at<?", now.UnixMilli())
	_, _ = s.db.Exec("DELETE FROM invites WHERE created_at<? AND (used_at IS NOT NULL OR revoked=1 OR expires_at<?)",
		now.Add(-30*24*time.Hour).UnixMilli(), now.UnixMilli())
}

// Compact сбрасывает журнал WAL в базу с обнулением журнала и возвращает свободные
// страницы. Удалённое затирается внутри файла (secure_delete), но физическое стирание
// секторов диска SQLite не гарантирует — это сказано в модели угроз.
func (s *Store) Compact() {
	_, _ = s.db.Exec("PRAGMA wal_checkpoint(TRUNCATE)")
	_, _ = s.db.Exec("PRAGMA incremental_vacuum")
	_, _ = s.db.Exec("PRAGMA wal_checkpoint(TRUNCATE)")
}

// DBSize — размер файлов базы в байтах.
func (s *Store) DBSize() int64 {
	var total int64
	for _, suf := range []string{"", "-wal", "-shm"} {
		if st, err := os.Stat(s.path + suf); err == nil {
			total += st.Size()
		}
	}
	return total
}

// Backup делает копию для восстановления сервера: аккаунты, устройства, открытые ключи,
// подписанные списки, приглашения, настройки, администраторы. Сеансы не копируются —
// после восстановления клиенты входят заново. Переписки на сервере нет вообще.
func (s *Store) Backup(dest string) error {
	if _, err := os.Stat(dest); err == nil {
		return fmt.Errorf("файл %s уже существует", dest)
	}
	if _, err := s.db.Exec("VACUUM INTO ?", dest); err != nil {
		return err
	}
	b, err := sql.Open("sqlite", "file:"+filepath.ToSlash(dest)+"?_pragma=secure_delete(1)&_pragma=foreign_keys(1)")
	if err != nil {
		return err
	}
	defer b.Close()
	ctx := context.Background()
	for _, q := range []string{"DELETE FROM sessions", "DELETE FROM admin_sessions", "VACUUM"} {
		if _, err := b.ExecContext(ctx, q); err != nil {
			return err
		}
	}
	return os.Chmod(dest, 0o600)
}

// ---------- администраторы ----------

// Admin — учётная запись панели.
type Admin struct {
	ID         int64
	Login      string
	PassHash   string
	TOTPSecret string
}

// CreateAdmin создаёт администратора или задаёт новый пароль существующему (2FA сбрасывается).
func (s *Store) CreateAdmin(login, passHash string) error {
	_, err := s.db.Exec(`INSERT INTO admins(login, pass_hash, created_at) VALUES(?,?,?)
		ON CONFLICT(login) DO UPDATE SET pass_hash=excluded.pass_hash, totp_secret=''`, login, passHash, nowMs())
	return err
}

func (s *Store) scanAdmin(q string, arg any) (*Admin, error) {
	a := &Admin{}
	err := s.db.QueryRow(q, arg).Scan(&a.ID, &a.Login, &a.PassHash, &a.TOTPSecret)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, ErrNotFound
	}
	return a, err
}

// AdminByLogin ищет администратора по логину.
func (s *Store) AdminByLogin(login string) (*Admin, error) {
	return s.scanAdmin("SELECT id, login, pass_hash, totp_secret FROM admins WHERE login=?", login)
}

// AdminByID ищет администратора по номеру.
func (s *Store) AdminByID(id int64) (*Admin, error) {
	return s.scanAdmin("SELECT id, login, pass_hash, totp_secret FROM admins WHERE id=?", id)
}

// FirstAdminLogin — логин первого администратора (для команды admin-reset).
func (s *Store) FirstAdminLogin() string {
	var l string
	_ = s.db.QueryRow("SELECT login FROM admins ORDER BY id LIMIT 1").Scan(&l)
	return l
}

// CountAdmins — число администраторов.
func (s *Store) CountAdmins() int {
	var n int
	_ = s.db.QueryRow("SELECT COUNT(*) FROM admins").Scan(&n)
	return n
}

// SetAdminPassword меняет пароль администратора.
func (s *Store) SetAdminPassword(id int64, hash string) error {
	_, err := s.db.Exec("UPDATE admins SET pass_hash=? WHERE id=?", hash, id)
	return err
}

// SetAdminTOTP включает (secret != "") или выключает двухфакторный вход.
func (s *Store) SetAdminTOTP(id int64, secret string) error {
	_, err := s.db.Exec("UPDATE admins SET totp_secret=? WHERE id=?", secret, id)
	return err
}

// CreateAdminSession сохраняет сеанс панели.
func (s *Store) CreateAdminSession(tokenHash []byte, adminID int64, csrf string, ttl time.Duration) error {
	now := time.Now()
	_, err := s.db.Exec("INSERT INTO admin_sessions(token_hash, admin_id, csrf, created_at, expires_at) VALUES(?,?,?,?,?)",
		tokenHash, adminID, csrf, now.UnixMilli(), now.Add(ttl).UnixMilli())
	return err
}

// AdminSession возвращает администратора и CSRF-токен действующего сеанса.
func (s *Store) AdminSession(tokenHash []byte) (*Admin, string, error) {
	var id int64
	var csrf string
	err := s.db.QueryRow("SELECT admin_id, csrf FROM admin_sessions WHERE token_hash=? AND expires_at>?", tokenHash, nowMs()).Scan(&id, &csrf)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, "", ErrNotFound
	}
	if err != nil {
		return nil, "", err
	}
	a, err := s.AdminByID(id)
	return a, csrf, err
}

// DeleteAdminSession завершает сеанс панели.
func (s *Store) DeleteAdminSession(tokenHash []byte) error {
	_, err := s.db.Exec("DELETE FROM admin_sessions WHERE token_hash=?", tokenHash)
	return err
}

// DeleteAdminSessions завершает все сеансы администратора.
func (s *Store) DeleteAdminSessions(adminID int64) error {
	_, err := s.db.Exec("DELETE FROM admin_sessions WHERE admin_id=?", adminID)
	return err
}
