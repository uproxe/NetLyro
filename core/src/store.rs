//! Локальная база устройства — SQLCipher (AES-256) с «сырым» 32-байтным ключом.
//! Ключ базы хранится обёрнутым хранилищем ОС (см. [`crate::keystore`]).
//!
//! В базе: настройки и ключи (таблица `kv`), контакты и доверие, сессии Olm, история,
//! очередь неотправленного и идентификаторы уже принятых конвертов (защита от повторов
//! после перезапуска).

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::trust::ContactTrust;
use crate::{Error, Result};

/// Политика автоочистки — общая для устройств аккаунта.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CleanupPolicy {
    /// Удалять прочитанные через 24 часа после прочтения.
    pub read_after_24h: bool,
    /// Удалять непрочитанные через 72 часа после доставки.
    pub unread_after_72h: bool,
}

const H: i64 = 3_600_000;

/// Чат «Избранное» — заметки для себя. Логин собеседника не может начинаться с `@`, поэтому с чатом
/// контакта не совпадёт. Сообщения этого чата никуда не отправляются (только на свои устройства
/// синхронизацией) и автоочисткой не удаляются.
pub const SAVED_CHAT: &str = "@saved";

/// Состояние сообщения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i64)]
pub enum MsgStatus {
    /// Ждёт, пока собеседник появится в сети.
    Queued = 0,
    /// Отправлено хотя бы одному устройству.
    Sent = 1,
    Delivered = 2,
    Read = 3,
    Failed = 4,
}

impl MsgStatus {
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Sent,
            2 => Self::Delivered,
            3 => Self::Read,
            4 => Self::Failed,
            _ => Self::Queued,
        }
    }
}

/// Сообщение в истории.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredMessage {
    /// Идентификатор конверта (одинаковый на всех устройствах).
    pub id: String,
    /// Логин собеседника (чат).
    pub chat: String,
    pub sender: String,
    pub sender_device: String,
    pub outgoing: bool,
    /// Время отправителя, мс.
    pub ts: i64,
    /// Когда сообщение появилось на этом устройстве.
    pub received_at: i64,
    pub kind: String,
    pub body: String,
    pub status: MsgStatus,
    pub delivered_at: Option<i64>,
    pub read_at: Option<i64>,
}

/// Зашифрованная локальная база.
pub struct Store {
    conn: Connection,
}

fn key_pragma(key: &[u8; 32]) -> Zeroizing<String> {
    let mut hex = Zeroizing::new(String::with_capacity(64));
    for b in key {
        hex.push_str(&format!("{b:02x}"));
    }
    Zeroizing::new(format!("\"x'{}'\"", hex.as_str()))
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv(
  k TEXT PRIMARY KEY,
  v BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS contacts(
  login TEXT PRIMARY KEY,
  trust TEXT NOT NULL,
  name TEXT NOT NULL DEFAULT '',
  added_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS olm_sessions(
  peer TEXT PRIMARY KEY,
  data TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages(
  id TEXT PRIMARY KEY,
  chat TEXT NOT NULL,
  sender TEXT NOT NULL,
  sender_device TEXT NOT NULL,
  outgoing INTEGER NOT NULL,
  ts INTEGER NOT NULL,
  received_at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  status INTEGER NOT NULL DEFAULT 0,
  delivered_at INTEGER,
  read_at INTEGER
);
CREATE INDEX IF NOT EXISTS messages_chat ON messages(chat, ts);
CREATE TABLE IF NOT EXISTS outbox(
  msg_id TEXT NOT NULL,
  to_device TEXT NOT NULL,
  to_user TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(msg_id, to_device)
);
CREATE TABLE IF NOT EXISTS seen_envelopes(
  id TEXT PRIMARY KEY,
  at INTEGER NOT NULL
);
";

impl Store {
    /// Открыть или создать базу. Неверный ключ — [`Error::DbKey`].
    pub fn open(path: &Path, key: &[u8; 32]) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn, key, true)
    }

    /// База в памяти (для тестов).
    pub fn open_in_memory(key: &[u8; 32]) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn, key, false)
    }

    fn init(conn: Connection, key: &[u8; 32], wal: bool) -> Result<Self> {
        conn.execute_batch(&Zeroizing::new(format!("PRAGMA key = {};", key_pragma(key).as_str())))?;
        // Проверка ключа: с неверным ключом SQLCipher не может прочитать первую страницу.
        if conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)).is_err() {
            return Err(Error::DbKey);
        }
        let version: String = conn.query_row("PRAGMA cipher_version", [], |r| r.get(0)).map_err(|_| Error::DbKey)?;
        if version.is_empty() {
            return Err(Error::Db("сборка без SQLCipher".into()));
        }
        conn.execute_batch("PRAGMA secure_delete = ON; PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY;")?;
        if wal {
            conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        }
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    /// Соединение с базой — для запросов движка (`crate::engine`).
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Сменить ключ базы (например, при переходе на другое хранилище ключей).
    pub fn rekey(&self, new_key: &[u8; 32]) -> Result<()> {
        // SQLCipher меняет ключ только вне режима WAL.
        let mode: String = self.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let wal = mode.eq_ignore_ascii_case("wal");
        if wal {
            self.conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
        }
        self.conn.execute_batch(&Zeroizing::new(format!("PRAGMA rekey = {};", key_pragma(new_key).as_str())))?;
        if wal {
            self.conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        }
        Ok(())
    }

    // ---------- настройки и ключи ----------

    pub fn kv_put(&self, k: &str, v: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![k, v],
        )?;
        Ok(())
    }

    pub fn kv_get(&self, k: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.conn.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).optional()?)
    }

    pub fn kv_delete(&self, k: &str) -> Result<()> {
        self.conn.execute("DELETE FROM kv WHERE k = ?1", [k])?;
        Ok(())
    }

    // ---------- контакты ----------

    pub fn save_contact(&self, c: &ContactTrust, name: &str, now: i64) -> Result<()> {
        let trust = serde_json::to_string(c)?;
        self.conn.execute(
            "INSERT INTO contacts(login, trust, name, added_at) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(login) DO UPDATE SET trust = excluded.trust, name = excluded.name",
            params![c.login, trust, name, now],
        )?;
        Ok(())
    }

    pub fn contact(&self, login: &str) -> Result<Option<ContactTrust>> {
        let s: Option<String> =
            self.conn.query_row("SELECT trust FROM contacts WHERE login = ?1", [login], |r| r.get(0)).optional()?;
        s.map(|s| serde_json::from_str(&s).map_err(Error::from)).transpose()
    }

    pub fn contacts(&self) -> Result<Vec<(ContactTrust, String)>> {
        let mut st = self.conn.prepare("SELECT trust, name FROM contacts ORDER BY login")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (t, n) = row?;
            out.push((serde_json::from_str(&t)?, n));
        }
        Ok(out)
    }

    pub fn delete_contact(&self, login: &str) -> Result<()> {
        self.conn.execute("DELETE FROM contacts WHERE login = ?1", [login])?;
        Ok(())
    }

    // ---------- сессии Olm ----------

    /// Записать сессии (из [`crate::sessions::SessionStore::pickle`]) целиком, одной транзакцией.
    pub fn save_sessions(&mut self, rows: &[(String, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM olm_sessions", [])?;
        {
            let mut st = tx.prepare("INSERT INTO olm_sessions(peer, data) VALUES(?1, ?2)")?;
            for (p, d) in rows {
                st.execute(params![p, d])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn load_sessions(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare("SELECT peer, data FROM olm_sessions")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    // ---------- история ----------

    /// Добавить сообщение. `false` — такое уже есть (повтор или пришло с другого своего устройства).
    pub fn insert_message(&self, m: &StoredMessage) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO messages(id, chat, sender, sender_device, outgoing, ts, received_at, kind, body, status, delivered_at, read_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                m.id,
                m.chat,
                m.sender,
                m.sender_device,
                m.outgoing,
                m.ts,
                m.received_at,
                m.kind,
                m.body,
                m.status as i64,
                m.delivered_at,
                m.read_at
            ],
        )?;
        Ok(n == 1)
    }

    /// Отметка «доставлено» (статус только растёт).
    pub fn mark_delivered(&self, id: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET delivered_at = COALESCE(delivered_at, ?2), status = MAX(status, 2) WHERE id = ?1 AND status < 4",
            params![id, at],
        )?;
        Ok(())
    }

    /// Отметка «прочитано».
    pub fn mark_read(&self, id: &str, at: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET delivered_at = COALESCE(delivered_at, ?2), read_at = COALESCE(read_at, ?2), status = 3 WHERE id = ?1 AND status < 4",
            params![id, at],
        )?;
        Ok(())
    }

    pub fn set_status(&self, id: &str, status: MsgStatus) -> Result<()> {
        self.conn.execute("UPDATE messages SET status = ?2 WHERE id = ?1", params![id, status as i64])?;
        Ok(())
    }

    pub fn message(&self, id: &str) -> Result<Option<StoredMessage>> {
        Ok(self.conn.query_row(&format!("{SELECT_MSG} WHERE id = ?1"), [id], row_to_msg).optional()?)
    }

    /// Последние `limit` сообщений чата раньше `before` (мс), по возрастанию времени.
    pub fn messages(&self, chat: &str, before: Option<i64>, limit: u32) -> Result<Vec<StoredMessage>> {
        let mut st = self
            .conn
            .prepare(&format!("{SELECT_MSG} WHERE chat = ?1 AND ts < ?2 ORDER BY ts DESC, id DESC LIMIT ?3"))?;
        let rows = st.query_map(params![chat, before.unwrap_or(i64::MAX), limit], row_to_msg)?;
        let mut v = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        v.reverse();
        Ok(v)
    }

    pub fn delete_message(&self, id: &str) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE msg_id = ?1", [id])?;
        self.conn.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        Ok(())
    }

    // ---------- очередь неотправленного ----------

    pub fn outbox_add(&self, msg_id: &str, to_user: &str, to_device: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO outbox(msg_id, to_device, to_user, created_at) VALUES(?1, ?2, ?3, ?4)",
            params![msg_id, to_device, to_user, now],
        )?;
        Ok(())
    }

    /// Что ждёт отправки устройству: идентификаторы сообщений по порядку.
    pub fn outbox_for(&self, to_device: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT msg_id FROM outbox WHERE to_device = ?1 ORDER BY created_at, msg_id")?;
        let rows = st.query_map([to_device], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn outbox_done(&self, msg_id: &str, to_device: &str) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE msg_id = ?1 AND to_device = ?2", params![msg_id, to_device])?;
        Ok(())
    }

    /// Устройство отозвано — ему больше не отправляем.
    pub fn outbox_drop_device(&self, to_device: &str) -> Result<()> {
        self.conn.execute("DELETE FROM outbox WHERE to_device = ?1", [to_device])?;
        Ok(())
    }

    // ---------- защита от повторов ----------

    /// Запомнить конверт; `false` — уже был.
    pub fn mark_seen(&self, id: &str, at: i64) -> Result<bool> {
        Ok(self.conn.execute("INSERT OR IGNORE INTO seen_envelopes(id, at) VALUES(?1, ?2)", params![id, at])? == 1)
    }

    // ---------- автоочистка ----------

    /// Применить политику: удалить истёкшие сообщения (кроме «Избранного») и очистить свободные страницы
    /// (`VACUUM`).
    /// Возвращает число удалённых сообщений.
    pub fn apply_cleanup(&self, policy: CleanupPolicy, now: i64) -> Result<usize> {
        let mut n = 0;
        if policy.read_after_24h {
            n += self.conn.execute(
                "DELETE FROM messages WHERE read_at IS NOT NULL AND read_at <= ?1 AND chat != ?2",
                params![now - 24 * H, SAVED_CHAT],
            )?;
        }
        if policy.unread_after_72h {
            n += self.conn.execute(
                "DELETE FROM messages WHERE read_at IS NULL AND COALESCE(delivered_at, CASE WHEN outgoing = 0 THEN received_at END) <= ?1 AND chat != ?2",
                params![now - 72 * H, SAVED_CHAT],
            )?;
        }
        // Записи о принятых конвертах старше 30 дней больше не нужны.
        self.conn.execute("DELETE FROM seen_envelopes WHERE at <= ?1", [now - 30 * 24 * H])?;
        self.conn.execute("DELETE FROM outbox WHERE msg_id NOT IN (SELECT id FROM messages)", [])?;
        if n > 0 {
            self.conn.execute_batch("VACUUM;")?;
        }
        Ok(n)
    }

    /// Проверка целостности (для диагностики).
    pub fn integrity_ok(&self) -> Result<bool> {
        let s: String = self.conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        Ok(s == "ok")
    }
}

/// Версии схемы. 1 — исходная (этап 3), 2 — движок мессенджера (этап 5).
const SCHEMA_VERSION: i64 = 2;

const MIGRATE_V2: &str = "
ALTER TABLE contacts ADD COLUMN user_id TEXT NOT NULL DEFAULT '';
ALTER TABLE messages ADD COLUMN lamport INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN edited_at INTEGER;
CREATE INDEX IF NOT EXISTS messages_order ON messages(chat, lamport, ts);
CREATE TABLE IF NOT EXISTS journal(
  source TEXT NOT NULL,
  seq INTEGER NOT NULL,
  at INTEGER NOT NULL,
  kind TEXT NOT NULL,
  msg_id TEXT NOT NULL DEFAULT '',
  body TEXT NOT NULL,
  PRIMARY KEY(source, seq)
);
CREATE INDEX IF NOT EXISTS journal_msg ON journal(msg_id);
CREATE TABLE IF NOT EXISTS pending(
  rid TEXT PRIMARY KEY,
  to_user TEXT NOT NULL,
  to_device TEXT NOT NULL,
  kind TEXT NOT NULL,
  body TEXT NOT NULL,
  msg_id TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pending_device ON pending(to_device, created_at);
CREATE TABLE IF NOT EXISTS files(
  id TEXT PRIMARY KEY,
  chat TEXT NOT NULL,
  msg_id TEXT NOT NULL,
  outgoing INTEGER NOT NULL,
  offer TEXT NOT NULL,
  peer TEXT NOT NULL DEFAULT '',
  path TEXT NOT NULL DEFAULT '',
  stamp TEXT NOT NULL DEFAULT '',
  state TEXT NOT NULL,
  bytes INTEGER NOT NULL DEFAULT 0,
  error TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tombstones(
  id TEXT PRIMARY KEY,
  at INTEGER NOT NULL
);
";

fn migrate(conn: &Connection) -> Result<()> {
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v >= SCHEMA_VERSION {
        return Ok(());
    }
    if v < 2 {
        // Новая база: столбцы могли уже появиться — добавляем только недостающие.
        let has = |table: &str, col: &str| -> Result<bool> {
            let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let names = st.query_map([], |r| r.get::<_, String>(1))?.collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(names.iter().any(|n| n == col))
        };
        for stmt in MIGRATE_V2.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(rest) = stmt.strip_prefix("ALTER TABLE ") {
                let mut w = rest.split_whitespace();
                let table = w.next().unwrap_or_default();
                let col = w.nth(2).unwrap_or_default();
                if has(table, col)? {
                    continue;
                }
            }
            conn.execute_batch(stmt)?;
        }
    }
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    Ok(())
}

const SELECT_MSG: &str = "SELECT id, chat, sender, sender_device, outgoing, ts, received_at, kind, body, status, delivered_at, read_at FROM messages";

fn row_to_msg(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        id: r.get(0)?,
        chat: r.get(1)?,
        sender: r.get(2)?,
        sender_device: r.get(3)?,
        outgoing: r.get(4)?,
        ts: r.get(5)?,
        received_at: r.get(6)?,
        kind: r.get(7)?,
        body: r.get(8)?,
        status: MsgStatus::from_i64(r.get(9)?),
        delivered_at: r.get(10)?,
        read_at: r.get(11)?,
    })
}
