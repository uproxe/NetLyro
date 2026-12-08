//! Синхронизация своих устройств напрямую, без сервера.
//!
//! Каждое устройство ведёт журнал своих событий: `m` — сообщение (новое отправленное или
//! полученное), `st` — статус доставки, `ed` — правка, `del` — удаление, `rd` — прочитано до номера;
//! для «Избранного» — `sf` (новый файл, с ключом) и `fh` (копия на устройстве появилась или убрана),
//! для профиля — `av` (своя аватарка).
//! У события — источник (идентификатор устройства) и номер по порядку. Водяной знак — последний
//! номер каждого источника, который уже есть на устройстве.
//!
//! При открытии канала устройства обмениваются водяными знаками (`sync.hello`), и каждое
//! отправляет другому недостающее пачками (`sync.events`). Следующая пачка уходит после
//! подтверждения предыдущей, поэтому обрыв посередине ничего не теряет: после переподключения
//! передача продолжится с подтверждённого места. Применение событий идемпотентно, а удалённые
//! сообщения запоминаются, чтобы не вернулись из чужого журнала.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::db::{JEvent, Msg};
use super::{Core, tracing_log};
use crate::store::{MsgStatus, Store};
use crate::util::{now_ms, random_id};
use crate::{Error, Result};

/// Предел пачки (байт JSON); одно событие уходит всегда, даже если оно больше.
const BATCH_BYTES: usize = 24 * 1024;
/// Предел событий в пачке.
const BATCH_EVENTS: usize = 200;

#[derive(Default)]
pub(crate) struct SyncState {
    /// Источник → последний номер, который есть здесь.
    pub wm: HashMap<String, i64>,
    /// Номер последнего своего события.
    pub my_seq: i64,
    /// Что точно есть у своих устройств (по их `sync.hello` и подтверждённым пачкам).
    pub peer_seen: HashMap<String, HashMap<String, i64>>,
    /// Отправленные пачки без подтверждения: rid → (устройство, что будет у него после пачки).
    pub awaiting: HashMap<String, (String, HashMap<String, i64>)>,
    /// В журнале новое — разослать подключённым своим устройствам.
    pub dirty: bool,
}

impl SyncState {
    pub fn load(&mut self, s: &Store) -> Result<()> {
        if let Some(v) = s.kv_get("wm")? {
            self.wm = serde_json::from_slice(&v).unwrap_or_default();
        }
        self.my_seq = s.kv_get("my_seq")?.and_then(|v| String::from_utf8(v).ok()?.parse().ok()).unwrap_or(0);
        Ok(())
    }

    fn save(&self, s: &Store) -> Result<()> {
        s.kv_put("wm", &serde_json::to_vec(&self.wm)?)?;
        s.kv_put("my_seq", self.my_seq.to_string().as_bytes())
    }
}

fn merge_max(into: &mut HashMap<String, i64>, from: &HashMap<String, i64>) {
    for (s, w) in from {
        let e = into.entry(s.clone()).or_insert(0);
        if *w > *e {
            *e = *w;
        }
    }
}

/// Ключ журнала для события: удаления не привязываются к сообщению (их нельзя стереть вместе с
/// ним), отметки о прочтении — к чату.
fn journal_key(kind: &str, msg_id: &str, body: &Value) -> String {
    match kind {
        "del" => String::new(),
        "rd" => format!("rd:{}", body["chat"].as_str().unwrap_or_default()),
        _ => msg_id.to_owned(),
    }
}

impl Core {
    /// Нужно ли соединение со своим устройством ради синхронизации.
    pub fn sync_needed(&self, dev: &str) -> bool {
        match self.sync.peer_seen.get(dev) {
            // Ещё не обменивались водяными знаками.
            None => true,
            Some(seen) => self.sync.wm.iter().any(|(s, w)| seen.get(s).copied().unwrap_or(0) < *w),
        }
    }

    /// Записать событие этого устройства (без немедленной рассылки — её сделает таймер).
    pub fn journal_sync(&mut self, kind: &str, msg_id: &str, body: Value) -> Result<()> {
        let Some(a) = self.acct.as_ref() else { return Ok(()) };
        let source = a.dev.id.clone();
        self.sync.my_seq += 1;
        let seq = self.sync.my_seq;
        self.sync.wm.insert(source.clone(), seq);
        let e = JEvent { source, seq, at: now_ms(), kind: kind.into(), msg_id: journal_key(kind, msg_id, &body), body };
        self.db().journal_add(&e)?;
        self.sync.save(&self.store)?;
        self.sync.dirty = true;
        Ok(())
    }

    /// Записать событие и сразу разослать подключённым своим устройствам.
    pub async fn journal(&mut self, kind: &str, msg_id: &str, body: Value) -> Result<()> {
        self.journal_sync(kind, msg_id, body)?;
        self.sync_push_all().await;
        Ok(())
    }

    /// Таймер: разослать накопившееся.
    pub async fn sync_tick(&mut self) {
        if self.sync.dirty {
            self.sync_push_all().await;
        }
    }

    fn own_open_devices(&self) -> Vec<String> {
        let Some(a) = self.acct.as_ref() else { return vec![] };
        self.peers.conns.iter().filter(|(_, c)| c.msg_open && c.owner == a.login).map(|(d, _)| d.clone()).collect()
    }

    async fn sync_push_all(&mut self) {
        self.sync.dirty = false;
        for d in self.own_open_devices() {
            if let Err(e) = self.sync_push(&d).await {
                tracing_log(&format!("синхронизация с {d}: {e}"));
            }
        }
    }

    /// Сообщить своему устройству свои водяные знаки (оно пришлёт недостающее).
    pub async fn sync_hello(&mut self, dev: &str) -> Result<()> {
        let wm = self.sync.wm.clone();
        self.send_dc(dev, "sync.hello", json!({"wm": wm})).await
    }

    pub async fn recv_sync_hello(&mut self, dev: &str, b: &Value) -> Result<()> {
        let wm: HashMap<String, i64> = serde_json::from_value(b["wm"].clone()).unwrap_or_default();
        // Новые сведения точнее прежних; неподтверждённые пачки после подтверждения добавятся сверху.
        self.sync.peer_seen.insert(dev.to_owned(), wm);
        self.sync_push(dev).await
    }

    /// Отправить своему устройству следующую пачку, если предыдущая подтверждена.
    async fn sync_push(&mut self, dev: &str) -> Result<()> {
        if !self.peers.conns.get(dev).is_some_and(|c| c.msg_open) {
            return Ok(());
        }
        if self.sync.awaiting.values().any(|(d, _)| d == dev) {
            return Ok(());
        }
        let Some(seen) = self.sync.peer_seen.get(dev).cloned() else { return Ok(()) };
        if !self.sync_needed(dev) {
            return Ok(());
        }
        let left = self.db().journal_count_after(&seen)?;
        let mut batch = vec![];
        let mut size = 0usize;
        for e in self.db().journal_after(&seen, BATCH_EVENTS)? {
            let n = serde_json::to_string(&e)?.len();
            if !batch.is_empty() && size + n > BATCH_BYTES {
                break;
            }
            size += n;
            batch.push(e);
        }
        let more = batch.len() < left;
        let after = if more {
            let mut s = seen.clone();
            for e in &batch {
                let w = s.entry(e.source.clone()).or_insert(0);
                *w = (*w).max(e.seq);
            }
            s
        } else {
            let mut s = seen.clone();
            merge_max(&mut s, &self.sync.wm);
            s
        };
        let rid = random_id(12);
        let mut body = json!({"events": batch, "more": more, "left": left - batch.len(), "rid": rid});
        if !more {
            // Всё отдано: у получателя будут и номера, события которых удалены.
            body["wm"] = json!(self.sync.wm);
        }
        self.send_dc(dev, "sync.events", body).await?;
        self.sync.awaiting.insert(rid, (dev.to_owned(), after));
        Ok(())
    }

    /// Пачка подтверждена.
    pub async fn sync_acked(&mut self, dev: &str, rid: &str) -> Result<()> {
        let Some((d, after)) = self.sync.awaiting.remove(rid) else { return Ok(()) };
        if d != dev {
            return Ok(());
        }
        merge_max(self.sync.peer_seen.entry(d).or_default(), &after);
        self.sync_push(dev).await
    }

    /// Соединение закрылось: неподтверждённые пачки уйдут заново.
    pub fn sync_conn_closed(&mut self, dev: &str) {
        self.sync.awaiting.retain(|_, (d, _)| d != dev);
    }

    pub async fn recv_sync_events(&mut self, dev: &str, b: &Value) -> Result<()> {
        let events: Vec<JEvent> = serde_json::from_value(b["events"].clone())?;
        let me = self.acct()?.dev.id.clone();
        let mut applied = 0usize;
        // Что точно есть у отправителя: присланное им самим.
        let mut theirs: HashMap<String, i64> = HashMap::new();
        for e in &events {
            if e.source.is_empty() || e.seq <= 0 {
                continue;
            }
            let t = theirs.entry(e.source.clone()).or_insert(0);
            *t = (*t).max(e.seq);
            if e.source != me && self.sync.wm.get(&e.source).is_none_or(|w| e.seq > *w) {
                match self.apply_event(e) {
                    Ok(true) => applied += 1,
                    Ok(false) => {}
                    Err(err) => tracing_log(&format!("событие {} {}/{}: {err}", e.kind, e.source, e.seq)),
                }
                let w = self.sync.wm.entry(e.source.clone()).or_insert(0);
                *w = (*w).max(e.seq);
            }
        }
        if b["more"] == false
            && let Ok(wm) = serde_json::from_value::<HashMap<String, i64>>(b["wm"].clone())
        {
            merge_max(&mut self.sync.wm, &wm);
            merge_max(&mut theirs, &wm);
        }
        // Свои номера здесь знают точнее всех.
        self.sync.wm.insert(me, self.sync.my_seq);
        if let Some(seen) = self.sync.peer_seen.get_mut(dev) {
            merge_max(seen, &theirs);
        }
        self.sync.save(&self.store)?;
        let left = b["left"].as_u64().unwrap_or(0);
        self.emit("sync", json!({"device": dev, "received": events.len(), "left": left}));
        if applied > 0 {
            self.emit("chats", json!({}));
            // Полученное от одного своего устройства — другим подключённым.
            self.sync.dirty = true;
        }
        Ok(())
    }

    /// Применить событие другого своего устройства; `true` — что-то изменилось.
    fn apply_event(&mut self, e: &JEvent) -> Result<bool> {
        let b = &e.body;
        let s = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        let changed = match e.kind.as_str() {
            "m" => {
                let m: Msg = serde_json::from_value(b.clone())?;
                if m.id.is_empty() || m.chat.is_empty() || m.id.len() > 64 {
                    return Err(Error::Invalid("сообщение без идентификатора".into()));
                }
                if self.db().is_tombstoned(&m.id)? {
                    return Ok(false);
                }
                self.see_lamport(m.lamport)?;
                let changed = if self.db().msg_insert(&m)? {
                    self.replay_for(&m)?;
                    true
                } else {
                    self.merge_msg(&m)?
                };
                if changed {
                    self.emit_msg_id(&m.id);
                }
                changed
            }
            "st" => {
                let id = s("id");
                let st = b["status"].as_i64().unwrap_or(0);
                let ok = (1..=3).contains(&st)
                    && self.db().msg_status(&id, MsgStatus::from_i64(st), b["at"].as_i64().unwrap_or_else(now_ms))?;
                if ok {
                    self.emit_msg_id(&id);
                }
                ok
            }
            "ed" => {
                let id = s("id");
                let text: String = s("text").chars().take(super::chat::MAX_TEXT).collect();
                let ok = self.db().msg_edit(&id, &text, b["at"].as_i64().unwrap_or_else(now_ms))?;
                if ok {
                    self.emit_msg_id(&id);
                }
                ok
            }
            "del" => {
                let id = s("id");
                let m = self.db().msg_get(&id)?;
                if let Some(m) = &m {
                    self.file_forget(m)?;
                }
                self.db().msg_delete(&id, now_ms())?;
                if let Some(m) = m {
                    self.emit("deleted", json!({"id": id, "chat": m.chat}));
                }
                true
            }
            "sf" => self.saved_offer_applied(b)?,
            "fh" => self.saved_holder_applied(b)?,
            "av" => self.avatar_applied(e)?,
            "rd" => {
                let ids = self.db().mark_read_upto(
                    &s("chat"),
                    b["upto"].as_i64().unwrap_or(0),
                    b["at"].as_i64().unwrap_or_else(now_ms),
                )?;
                !ids.is_empty()
            }
            other => {
                tracing_log(&format!("неизвестное событие журнала {other}"));
                false
            }
        };
        // Удалённое не храним (его сообщение уже стёрто); остальное — для пересылки третьим устройствам.
        if e.kind != "m" || !self.db().is_tombstoned(&e.msg_id)? {
            self.db().journal_add(e)?;
        }
        Ok(changed)
    }

    /// Сообщение пришло позже связанных с ним событий — применить их.
    fn replay_for(&mut self, m: &Msg) -> Result<()> {
        for e in self.db().journal_for(&m.id)? {
            match e.kind.as_str() {
                "st" => {
                    let st = e.body["status"].as_i64().unwrap_or(0);
                    if (1..=3).contains(&st) {
                        self.db().msg_status(&m.id, MsgStatus::from_i64(st), e.body["at"].as_i64().unwrap_or(e.at))?;
                    }
                }
                "ed" => {
                    let text = e.body["text"].as_str().unwrap_or_default();
                    self.db().msg_edit(&m.id, text, e.body["at"].as_i64().unwrap_or(e.at))?;
                }
                _ => {}
            }
        }
        if !m.outgoing {
            for e in self.db().journal_for(&format!("rd:{}", m.chat))? {
                if e.body["upto"].as_i64().unwrap_or(0) >= m.lamport {
                    self.db().msg_read_one(&m.id, e.body["at"].as_i64().unwrap_or(e.at))?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// То же сообщение уже есть: взять более новое состояние.
    fn merge_msg(&mut self, m: &Msg) -> Result<bool> {
        let Some(cur) = self.db().msg_get(&m.id)? else { return Ok(false) };
        let mut changed = false;
        if (1..=3).contains(&m.status) && m.status > cur.status {
            let at = m.read_at.or(m.delivered_at).unwrap_or_else(now_ms);
            changed |= self.db().msg_status(&m.id, MsgStatus::from_i64(m.status), at)?;
        }
        if !m.outgoing
            && let Some(at) = m.read_at
        {
            changed |= self.db().msg_read_one(&m.id, at)?;
        }
        if let Some(at) = m.edited_at
            && cur.edited_at.is_none_or(|c| at > c)
        {
            changed |= self.db().msg_edit(&m.id, &m.body, at)?;
        }
        Ok(changed)
    }
}
