//! Запросы движка к локальной базе (схема версии 2).

use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::store::{MsgStatus, SAVED_CHAT, Store};
use crate::trust::ContactTrust;

/// Сообщение в истории.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Msg {
    pub id: String,
    /// Логин собеседника.
    pub chat: String,
    pub sender: String,
    pub sender_device: String,
    pub outgoing: bool,
    /// Время отправителя, мс.
    pub ts: i64,
    pub received_at: i64,
    /// `text` или `file`.
    pub kind: String,
    /// Текст или описание файла (JSON без ключа).
    pub body: String,
    pub status: i64,
    pub delivered_at: Option<i64>,
    pub read_at: Option<i64>,
    pub lamport: i64,
    pub edited_at: Option<i64>,
}

const SELECT: &str = "SELECT id, chat, sender, sender_device, outgoing, ts, received_at, kind, body, status, \
                      delivered_at, read_at, lamport, edited_at FROM messages";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Msg> {
    Ok(Msg {
        id: r.get(0)?,
        chat: r.get(1)?,
        sender: r.get(2)?,
        sender_device: r.get(3)?,
        outgoing: r.get(4)?,
        ts: r.get(5)?,
        received_at: r.get(6)?,
        kind: r.get(7)?,
        body: r.get(8)?,
        status: r.get(9)?,
        delivered_at: r.get(10)?,
        read_at: r.get(11)?,
        lamport: r.get(12)?,
        edited_at: r.get(13)?,
    })
}

/// Событие журнала синхронизации.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JEvent {
    pub source: String,
    pub seq: i64,
    pub at: i64,
    pub kind: String,
    #[serde(default)]
    pub msg_id: String,
    pub body: serde_json::Value,
}

/// Строка таблицы файлов.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRow {
    pub id: String,
    pub chat: String,
    pub msg_id: String,
    pub outgoing: bool,
    /// Предложение (JSON [`crate::files::FileOffer`], с ключом).
    pub offer: String,
    /// Устройство собеседника, с которого пришло предложение (для входящих).
    pub peer: String,
    pub path: String,
    pub stamp: String,
    /// offered, accepted, transferring, done, failed, rejected, cancelled, elsewhere.
    pub state: String,
    pub bytes: i64,
    pub error: String,
    pub updated_at: i64,
}

pub struct Db<'a>(pub &'a Store);

impl Db<'_> {
    fn c(&self) -> &rusqlite::Connection {
        self.0.conn()
    }

    // ---------- сообщения ----------

    /// Добавить; `false` — уже есть или удалено раньше.
    pub fn msg_insert(&self, m: &Msg) -> Result<bool> {
        if self.is_tombstoned(&m.id)? {
            return Ok(false);
        }
        let n = self.c().execute(
            "INSERT OR IGNORE INTO messages(id, chat, sender, sender_device, outgoing, ts, received_at, kind, body, status,
               delivered_at, read_at, lamport, edited_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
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
                m.status,
                m.delivered_at,
                m.read_at,
                m.lamport,
                m.edited_at
            ],
        )?;
        Ok(n == 1)
    }

    pub fn msg_get(&self, id: &str) -> Result<Option<Msg>> {
        Ok(self.c().query_row(&format!("{SELECT} WHERE id = ?1"), [id], row).optional()?)
    }

    /// Сообщения чата по порядку; `before` — номер Лэмпорта, раньше которого брать.
    pub fn msg_list(&self, chat: &str, before: Option<i64>, limit: u32) -> Result<Vec<Msg>> {
        let mut st = self.c().prepare(&format!(
            "{SELECT} WHERE chat = ?1 AND lamport < ?2 ORDER BY lamport DESC, ts DESC, id DESC LIMIT ?3"
        ))?;
        let mut v = st
            .query_map(params![chat, before.unwrap_or(i64::MAX), limit], row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        v.reverse();
        Ok(v)
    }

    /// Статус только растёт; время доставки и прочтения не перезаписывается.
    pub fn msg_status(&self, id: &str, status: MsgStatus, at: i64) -> Result<bool> {
        let s = status as i64;
        let n = self.c().execute(
            "UPDATE messages SET status = MAX(status, ?2),
               delivered_at = CASE WHEN ?2 >= 2 THEN COALESCE(delivered_at, ?3) ELSE delivered_at END,
               read_at = CASE WHEN ?2 >= 3 THEN COALESCE(read_at, ?3) ELSE read_at END
             WHERE id = ?1 AND status < 4 AND (status < ?2 OR (?2 >= 2 AND delivered_at IS NULL) OR (?2 >= 3 AND read_at IS NULL))",
            params![id, s, at],
        )?;
        Ok(n > 0)
    }

    pub fn msg_failed(&self, id: &str) -> Result<()> {
        self.c().execute("UPDATE messages SET status = 4 WHERE id = ?1 AND status < 2", [id])?;
        Ok(())
    }

    pub fn msg_edit(&self, id: &str, text: &str, at: i64) -> Result<bool> {
        let n = self.c().execute(
            "UPDATE messages SET body = ?2, edited_at = ?3 WHERE id = ?1 AND kind = 'text' AND COALESCE(edited_at, 0) < ?3",
            params![id, text, at],
        )?;
        Ok(n > 0)
    }

    /// Удалить сообщение вместе со следами: журнал, очередь, файл, отметка «удалено».
    pub fn msg_delete(&self, id: &str, at: i64) -> Result<bool> {
        self.c().execute("INSERT OR IGNORE INTO tombstones(id, at) VALUES(?1, ?2)", params![id, at])?;
        self.c().execute("DELETE FROM journal WHERE msg_id = ?1", [id])?;
        self.c().execute("DELETE FROM pending WHERE msg_id = ?1", [id])?;
        self.c().execute("DELETE FROM files WHERE msg_id = ?1", [id])?;
        Ok(self.c().execute("DELETE FROM messages WHERE id = ?1", [id])? > 0)
    }

    pub fn is_tombstoned(&self, id: &str) -> Result<bool> {
        Ok(self.c().query_row("SELECT 1 FROM tombstones WHERE id = ?1", [id], |_| Ok(())).optional()?.is_some())
    }

    /// Непрочитанные входящие чата.
    pub fn unread(&self, chat: &str) -> Result<Vec<Msg>> {
        let mut st = self
            .c()
            .prepare(&format!("{SELECT} WHERE chat = ?1 AND outgoing = 0 AND read_at IS NULL ORDER BY lamport"))?;
        Ok(st.query_map([chat], row)?.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Отметить прочитанными входящие до номера Лэмпорта включительно; вернуть идентификаторы.
    pub fn mark_read_upto(&self, chat: &str, lamport: i64, at: i64) -> Result<Vec<String>> {
        let ids: Vec<String> = {
            let mut st = self.c().prepare(
                "SELECT id FROM messages WHERE chat = ?1 AND outgoing = 0 AND read_at IS NULL AND lamport <= ?2",
            )?;
            st.query_map(params![chat, lamport], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?
        };
        self.c().execute(
            "UPDATE messages SET read_at = ?3 WHERE chat = ?1 AND outgoing = 0 AND read_at IS NULL AND lamport <= ?2",
            params![chat, lamport, at],
        )?;
        Ok(ids)
    }

    /// Отметить прочитанным одно входящее.
    pub fn msg_read_one(&self, id: &str, at: i64) -> Result<bool> {
        Ok(self.c().execute(
            "UPDATE messages SET read_at = ?2 WHERE id = ?1 AND outgoing = 0 AND read_at IS NULL",
            params![id, at],
        )? > 0)
    }

    /// Последнее сообщение и число непрочитанных по каждому чату.
    pub fn chat_summaries(&self) -> Result<HashMap<String, (Option<Msg>, i64)>> {
        let mut out: HashMap<String, (Option<Msg>, i64)> = HashMap::new();
        let mut st = self.c().prepare(&format!(
            "{SELECT} m WHERE lamport = (SELECT MAX(lamport) FROM messages WHERE chat = m.chat) ORDER BY ts DESC"
        ))?;
        for m in st.query_map([], row)? {
            let m = m?;
            out.entry(m.chat.clone()).or_insert((None, 0)).0.get_or_insert(m);
        }
        let mut st = self
            .c()
            .prepare("SELECT chat, COUNT(*) FROM messages WHERE outgoing = 0 AND read_at IS NULL GROUP BY chat")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (chat, n) = r?;
            out.entry(chat).or_insert((None, 0)).1 = n;
        }
        Ok(out)
    }

    pub fn max_lamport(&self) -> Result<i64> {
        Ok(self.c().query_row("SELECT COALESCE(MAX(lamport), 0) FROM messages", [], |r| r.get(0))?)
    }

    // ---------- очередь доставки ----------

    #[allow(clippy::too_many_arguments)]
    pub fn pending_add(
        &self,
        rid: &str,
        to_user: &str,
        to_device: &str,
        kind: &str,
        body: &serde_json::Value,
        msg_id: &str,
        now: i64,
    ) -> Result<()> {
        self.c().execute(
            "INSERT OR IGNORE INTO pending(rid, to_user, to_device, kind, body, msg_id, created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![rid, to_user, to_device, kind, body.to_string(), msg_id, now],
        )?;
        Ok(())
    }

    /// Что ждёт отправки устройству: (rid, kind, body).
    pub fn pending_for(&self, dev: &str) -> Result<Vec<(String, String, serde_json::Value)>> {
        let mut st =
            self.c().prepare("SELECT rid, kind, body FROM pending WHERE to_device = ?1 ORDER BY created_at, rid")?;
        let rows =
            st.query_map([dev], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
        let mut out = vec![];
        for r in rows {
            let (rid, kind, body) = r?;
            out.push((rid, kind, serde_json::from_str(&body)?));
        }
        Ok(out)
    }

    pub fn pending_count(&self, dev: &str) -> Result<i64> {
        Ok(self.c().query_row("SELECT COUNT(*) FROM pending WHERE to_device = ?1", [dev], |r| r.get(0))?)
    }

    /// Подтверждено: (kind, msg_id) удалённой записи.
    pub fn pending_done(&self, rid: &str, dev: &str) -> Result<Option<(String, String)>> {
        let r = self
            .c()
            .query_row("SELECT kind, msg_id FROM pending WHERE rid = ?1 AND to_device = ?2", params![rid, dev], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?;
        self.c().execute("DELETE FROM pending WHERE rid = ?1 AND to_device = ?2", params![rid, dev])?;
        Ok(r)
    }

    pub fn pending_drop_device(&self, dev: &str) -> Result<()> {
        self.c().execute("DELETE FROM pending WHERE to_device = ?1", [dev])?;
        Ok(())
    }

    /// Осталось ли что-то недоставленное по сообщению.
    pub fn pending_for_msg(&self, msg_id: &str) -> Result<i64> {
        Ok(self
            .c()
            .query_row("SELECT COUNT(*) FROM pending WHERE msg_id = ?1 AND kind = 'msg'", [msg_id], |r| r.get(0))?)
    }

    // ---------- журнал синхронизации ----------

    /// Добавить событие; `false` — такое уже есть.
    pub fn journal_add(&self, e: &JEvent) -> Result<bool> {
        Ok(self.c().execute(
            "INSERT OR IGNORE INTO journal(source, seq, at, kind, msg_id, body) VALUES(?1,?2,?3,?4,?5,?6)",
            params![e.source, e.seq, e.at, e.kind, e.msg_id, e.body.to_string()],
        )? == 1)
    }

    /// События, которых нет у собеседника (по его водяным знакам): по источникам, внутри — по номерам.
    pub fn journal_after(&self, wm: &HashMap<String, i64>, limit: usize) -> Result<Vec<JEvent>> {
        let sources: Vec<String> = {
            let mut st = self.c().prepare("SELECT DISTINCT source FROM journal ORDER BY source")?;
            st.query_map([], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut out = vec![];
        for source in sources {
            if out.len() >= limit {
                break;
            }
            let w = wm.get(&source).copied().unwrap_or(0);
            let mut st = self.c().prepare(
                "SELECT source, seq, at, kind, msg_id, body FROM journal WHERE source = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
            )?;
            let rows = st.query_map(params![source, w, (limit - out.len()) as i64], j_row)?;
            for r in rows {
                let (source, seq, at, kind, msg_id, body) = r?;
                out.push(JEvent { source, seq, at, kind, msg_id, body: serde_json::from_str(&body)? });
            }
        }
        Ok(out)
    }

    /// События журнала по сообщению (или по ключу `rd:<чат>` для отметок о прочтении).
    pub fn journal_for(&self, msg_id: &str) -> Result<Vec<JEvent>> {
        let mut st = self.c().prepare(
            "SELECT source, seq, at, kind, msg_id, body FROM journal WHERE msg_id = ?1 ORDER BY at, source, seq",
        )?;
        let mut out = vec![];
        for r in st.query_map([msg_id], j_row)? {
            let (source, seq, at, kind, msg_id, body) = r?;
            out.push(JEvent { source, seq, at, kind, msg_id, body: serde_json::from_str(&body)? });
        }
        Ok(out)
    }

    /// События вида `kind` старше `before` (их заменило более новое — например, своя аватарка).
    pub fn journal_prune_kind(&self, kind: &str, before: i64) -> Result<usize> {
        Ok(self.c().execute("DELETE FROM journal WHERE kind = ?1 AND at < ?2", params![kind, before])?)
    }

    /// Убрать события этого вида, кроме одного (`source`, `seq`) — только что записанного.
    pub fn journal_prune_kind_except(&self, kind: &str, source: &str, seq: i64) -> Result<usize> {
        Ok(self.c().execute(
            "DELETE FROM journal WHERE kind = ?1 AND NOT (source = ?2 AND seq = ?3)",
            params![kind, source, seq],
        )?)
    }

    /// Удаления старше срока хранения отметок «удалено» (90 дней) больше не нужны.
    pub fn journal_prune(&self, before: i64) -> Result<usize> {
        Ok(self.c().execute("DELETE FROM journal WHERE kind = 'del' AND at < ?1", [before])?)
    }

    pub fn journal_count_after(&self, wm: &HashMap<String, i64>) -> Result<usize> {
        let mut st = self.c().prepare("SELECT source, MAX(seq), COUNT(*) FROM journal GROUP BY source")?;
        let mut n = 0usize;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
            let (source, max, _) = r?;
            let w = wm.get(&source).copied().unwrap_or(0);
            if max > w {
                let c: i64 = self.c().query_row(
                    "SELECT COUNT(*) FROM journal WHERE source = ?1 AND seq > ?2",
                    params![source, w],
                    |r| r.get(0),
                )?;
                n += c as usize;
            }
        }
        Ok(n)
    }

    // ---------- файлы ----------

    pub fn file_put(&self, f: &FileRow) -> Result<()> {
        self.c().execute(
            "INSERT INTO files(id, chat, msg_id, outgoing, offer, peer, path, stamp, state, bytes, error, updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(id) DO UPDATE SET peer = excluded.peer, path = excluded.path, stamp = excluded.stamp,
               state = excluded.state, bytes = excluded.bytes, error = excluded.error, updated_at = excluded.updated_at",
            params![
                f.id,
                f.chat,
                f.msg_id,
                f.outgoing,
                f.offer,
                f.peer,
                f.path,
                f.stamp,
                f.state,
                f.bytes,
                f.error,
                f.updated_at
            ],
        )?;
        Ok(())
    }

    pub fn file_get(&self, id: &str) -> Result<Option<FileRow>> {
        Ok(self
            .c()
            .query_row(
                "SELECT id, chat, msg_id, outgoing, offer, peer, path, stamp, state, bytes, error, updated_at FROM files WHERE id = ?1",
                [id],
                file_row,
            )
            .optional()?)
    }

    /// Файлы одного чата (для «Избранного»).
    pub fn files_in_chat(&self, chat: &str) -> Result<Vec<FileRow>> {
        let mut st = self.c().prepare(
            "SELECT id, chat, msg_id, outgoing, offer, peer, path, stamp, state, bytes, error, updated_at FROM files WHERE chat = ?1",
        )?;
        Ok(st.query_map([chat], file_row)?.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn file_del(&self, id: &str) -> Result<()> {
        self.c().execute("DELETE FROM files WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn files_by_state(&self, states: &[&str]) -> Result<Vec<FileRow>> {
        let mut st = self.c().prepare(
            "SELECT id, chat, msg_id, outgoing, offer, peer, path, stamp, state, bytes, error, updated_at FROM files",
        )?;
        let all = st.query_map([], file_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(all.into_iter().filter(|f| states.contains(&f.state.as_str())).collect())
    }

    // ---------- контакты ----------

    pub fn contact_save(&self, t: &ContactTrust, user_id: &str, name: &str, now: i64) -> Result<()> {
        self.c().execute(
            "INSERT INTO contacts(login, trust, name, added_at, user_id) VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(login) DO UPDATE SET trust = excluded.trust, name = excluded.name, user_id = excluded.user_id",
            params![t.login, serde_json::to_string(t)?, name, now, user_id],
        )?;
        Ok(())
    }

    /// (доверие, user_id, имя, когда добавлен)
    pub fn contacts(&self) -> Result<Vec<(ContactTrust, String, String, i64)>> {
        let mut st = self.c().prepare("SELECT trust, user_id, name, added_at FROM contacts ORDER BY login")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
        })?;
        let mut out = vec![];
        for r in rows {
            let (t, u, n, a) = r?;
            out.push((serde_json::from_str(&t)?, u, n, a));
        }
        Ok(out)
    }

    pub fn contact_delete(&self, login: &str) -> Result<()> {
        self.c().execute("DELETE FROM contacts WHERE login = ?1", [login])?;
        Ok(())
    }

    /// Удалить переписку с собеседником.
    pub fn chat_clear(&self, chat: &str, now: i64) -> Result<usize> {
        let ids: Vec<String> = {
            let mut st = self.c().prepare("SELECT id FROM messages WHERE chat = ?1")?;
            st.query_map([chat], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?
        };
        for id in &ids {
            self.msg_delete(id, now)?;
        }
        Ok(ids.len())
    }

    /// Автоочистка по политике (те же правила, что в [`Store::apply_cleanup`]; «Избранное» не трогает) — со
    /// следами в журнале.
    pub fn cleanup(&self, read_after_24h: bool, unread_after_72h: bool, now: i64) -> Result<usize> {
        const H: i64 = 3_600_000;
        let mut ids: Vec<String> = vec![];
        if read_after_24h {
            let mut st = self
                .c()
                .prepare("SELECT id FROM messages WHERE read_at IS NOT NULL AND read_at <= ?1 AND chat != ?2")?;
            ids.extend(
                st.query_map(params![now - 24 * H, SAVED_CHAT], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()),
            );
        }
        if unread_after_72h {
            let mut st = self.c().prepare(
                "SELECT id FROM messages WHERE read_at IS NULL AND COALESCE(delivered_at, CASE WHEN outgoing = 0 THEN received_at END) <= ?1 AND chat != ?2",
            )?;
            ids.extend(
                st.query_map(params![now - 72 * H, SAVED_CHAT], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()),
            );
        }
        ids.sort();
        ids.dedup();
        for id in &ids {
            self.msg_delete(id, now)?;
        }
        self.c().execute("DELETE FROM tombstones WHERE at <= ?1", [now - 90 * 24 * H])?;
        self.journal_prune(now - 90 * 24 * H)?;
        if !ids.is_empty() {
            self.c().execute_batch("VACUUM;")?;
        }
        Ok(ids.len())
    }
}

type JRow = (String, i64, i64, String, String, String);

fn j_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<JRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
}

fn file_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        chat: r.get(1)?,
        msg_id: r.get(2)?,
        outgoing: r.get(3)?,
        offer: r.get(4)?,
        peer: r.get(5)?,
        path: r.get(6)?,
        stamp: r.get(7)?,
        state: r.get(8)?,
        bytes: r.get(9)?,
        error: r.get(10)?,
        updated_at: r.get(11)?,
    })
}
