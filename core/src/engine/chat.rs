//! Переписка: отправка, приём, отметки «доставлено» и «прочитано», правка, удаление; «Избранное» —
//! заметки для себя ([`SAVED_CHAT`]): хранятся в истории и уходят только на свои устройства синхронизацией.

use serde_json::{Value, json};

use super::Core;
use super::db::Msg;
use crate::envelope::Envelope;
use crate::files::FileOffer;
use crate::store::{MsgStatus, SAVED_CHAT};
use crate::util::{now_ms, random_id};
use crate::{Error, Result};

/// Предел длины текста сообщения (символов).
pub const MAX_TEXT: usize = 8000;

fn status_name(s: i64) -> &'static str {
    match s {
        0 => "queued",
        1 => "sent",
        2 => "delivered",
        3 => "read",
        _ => "failed",
    }
}

impl Core {
    /// Сообщение для интерфейса.
    pub fn msg_json(&self, m: &Msg) -> Value {
        let mut v = json!({
            "id": m.id, "chat": m.chat, "outgoing": m.outgoing, "sender": m.sender, "ts": m.ts,
            "lamport": m.lamport, "kind": m.kind, "status": status_name(m.status), "edited": m.edited_at.is_some(),
            "read": m.read_at.is_some(),
        });
        if m.kind == "file" {
            let meta: Value = serde_json::from_str(&m.body).unwrap_or_default();
            let id = meta["id"].as_str().unwrap_or_default();
            let row = self.db().file_get(id).ok().flatten();
            v["file"] = json!({
                "id": id, "name": meta["name"], "size": meta["size"],
                "state": row.as_ref().map(|r| r.state.clone()).unwrap_or_else(|| "elsewhere".into()),
                "bytes": row.as_ref().map(|r| r.bytes).unwrap_or(0),
                "path": row.as_ref().map(|r| r.path.clone()).unwrap_or_default(),
                "error": row.as_ref().map(|r| r.error.clone()).unwrap_or_default(),
            });
            if m.chat == SAVED_CHAT {
                // Путь к зашифрованной копии интерфейсу ни к чему — открывается через `files.export`.
                v["file"]["path"] = json!("");
                if let Some(r) = &row {
                    self.saved_file_json(r, &mut v["file"]);
                }
            }
        } else if m.kind == "call" {
            v["call"] = serde_json::from_str(&m.body).unwrap_or_default();
        } else {
            v["text"] = json!(m.body);
        }
        v
    }

    pub fn emit_msg(&self, m: &Msg) {
        self.emit("message", json!({"msg": self.msg_json(m)}));
    }

    pub fn emit_msg_id(&self, id: &str) {
        if let Ok(Some(m)) = self.db().msg_get(id) {
            self.emit_msg(&m);
        }
    }

    pub fn chats_json(&self) -> Result<Value> {
        let sums = self.db().chat_summaries()?;
        let mut out = vec![];
        for c in self.contacts.values() {
            let (last, unread) = sums.get(&c.trust.login).cloned().unwrap_or((None, 0));
            let mut v = self.contact_json(c);
            v["chat"] = json!(c.trust.login);
            v["unread"] = json!(unread);
            v["last"] = last.as_ref().map(|m| self.msg_json(m)).unwrap_or(Value::Null);
            v["sort"] = json!(last.as_ref().map(|m| m.ts.max(m.received_at)).unwrap_or(0));
            out.push(v);
        }
        out.sort_by(|a, b| b["sort"].as_i64().cmp(&a["sort"].as_i64()));
        // «Избранное» — всегда первым.
        let last = sums.get(SAVED_CHAT).and_then(|(m, _)| m.as_ref());
        out.insert(
            0,
            json!({
                "chat": SAVED_CHAT, "login": SAVED_CHAT, "name": "Избранное", "saved": true, "unread": 0,
                "last": last.map(|m| self.msg_json(m)).unwrap_or(Value::Null),
                "sort": last.map(|m| m.ts.max(m.received_at)).unwrap_or(0),
            }),
        );
        Ok(json!(out))
    }

    pub fn messages_json(&self, chat: &str, before: Option<i64>, limit: u32) -> Result<Value> {
        let v: Vec<Value> =
            self.db().msg_list(chat, before, limit.clamp(1, 500))?.iter().map(|m| self.msg_json(m)).collect();
        Ok(json!(v))
    }

    /// Чат открыт в интерфейсе — держим соединение с собеседником, чтобы сообщения уходили сразу.
    pub async fn chat_open(&mut self, chat: &str, open: bool) -> Result<Value> {
        if open {
            self.peers.open_chats.insert(chat.to_owned());
        } else {
            self.peers.open_chats.remove(chat);
        }
        Ok(json!({}))
    }

    pub fn contact_for_send(&self, chat: &str) -> Result<()> {
        let c = self.contacts.get(chat).ok_or_else(|| Error::Invalid("нет такого контакта".into()))?;
        if !c.trust.sending_allowed() {
            return Err(Error::AccountKeyChanged);
        }
        Ok(())
    }

    /// Тело конверта `msg` для сообщения (с ключом файла, если это файл).
    pub fn msg_envelope_body(&self, m: &Msg) -> Result<Value> {
        let mut b = json!({"id": m.id, "ts": m.ts, "lamport": m.lamport, "kind": m.kind});
        if m.kind == "file" {
            let meta: Value = serde_json::from_str(&m.body)?;
            let row = self
                .db()
                .file_get(meta["id"].as_str().unwrap_or_default())?
                .ok_or_else(|| Error::Invalid("нет файла".into()))?;
            b["file"] = serde_json::from_str(&row.offer)?;
        } else {
            b["text"] = json!(m.body);
        }
        Ok(b)
    }

    /// Новое исходящее сообщение: в историю, в журнал, в очередь каждому устройству собеседника.
    pub async fn deliver_new(&mut self, m: Msg) -> Result<Value> {
        self.db().msg_insert(&m)?;
        self.journal("m", &m.id, serde_json::to_value(&m)?).await?;
        let body = self.msg_envelope_body(&m)?;
        let devices: Vec<String> = self.contacts[&m.chat].trust.devices.iter().map(|d| d.id.clone()).collect();
        for dev in devices {
            self.send_reliable(&dev, &m.chat, "msg", body.clone(), &m.id).await?;
        }
        let m = self.db().msg_get(&m.id)?.unwrap_or(m);
        self.emit_msg(&m);
        self.emit("chats", json!({}));
        Ok(self.msg_json(&m))
    }

    pub async fn message_send(&mut self, chat: &str, text: &str) -> Result<Value> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Invalid("пустое сообщение".into()));
        }
        if text.chars().count() > MAX_TEXT {
            return Err(Error::Invalid(format!("сообщение длиннее {MAX_TEXT} символов")));
        }
        if chat == SAVED_CHAT {
            let me = self.acct()?.login.clone();
            return self.note_add(text, &me).await;
        }
        self.contact_for_send(chat)?;
        let lamport = self.next_lamport()?;
        let a = self.acct()?;
        let m = Msg {
            id: random_id(16),
            chat: chat.to_owned(),
            sender: a.login.clone(),
            sender_device: a.dev.id.clone(),
            outgoing: true,
            ts: now_ms(),
            received_at: now_ms(),
            kind: "text".into(),
            body: text.to_owned(),
            status: MsgStatus::Queued as i64,
            delivered_at: None,
            read_at: None,
            lamport,
            edited_at: None,
        };
        self.deliver_new(m).await
    }

    /// Заметка в «Избранное»: в историю и в журнал (оттуда — на свои устройства), больше никуда.
    /// `from` — чей текст: свой логин или собеседника, если сохранено из переписки с ним.
    async fn note_add(&mut self, text: &str, from: &str) -> Result<Value> {
        let lamport = self.next_lamport()?;
        let a = self.acct()?;
        let now = now_ms();
        let m = Msg {
            id: random_id(16),
            chat: SAVED_CHAT.to_owned(),
            sender: from.to_owned(),
            sender_device: a.dev.id.clone(),
            outgoing: true,
            ts: now,
            received_at: now,
            kind: "text".into(),
            body: text.to_owned(),
            // Доставлять некому: заметка сразу «на месте».
            status: MsgStatus::Delivered as i64,
            delivered_at: Some(now),
            read_at: None,
            lamport,
            edited_at: None,
        };
        self.db().msg_insert(&m)?;
        self.journal("m", &m.id, serde_json::to_value(&m)?).await?;
        self.emit_msg(&m);
        self.emit("chats", json!({}));
        Ok(self.msg_json(&m))
    }

    /// «В Избранное»: копия текста сообщения из переписки или копия файла с этого устройства (записи о
    /// звонках — нельзя).
    pub async fn message_save(&mut self, id: &str) -> Result<Value> {
        let m = self.db().msg_get(id)?.ok_or_else(|| Error::Invalid("нет такого сообщения".into()))?;
        if m.chat == SAVED_CHAT {
            return Err(Error::Invalid("сообщение уже в Избранном".into()));
        }
        match m.kind.as_str() {
            "text" => self.note_add(&m.body, &m.sender).await,
            "file" => {
                let meta: Value = serde_json::from_str(&m.body).unwrap_or_default();
                let path = self
                    .db()
                    .file_get(meta["id"].as_str().unwrap_or_default())?
                    .filter(|r| r.outgoing || r.state == "done")
                    .map(|r| std::path::PathBuf::from(r.path))
                    .filter(|p| p.is_file())
                    .ok_or_else(|| {
                        Error::Invalid("сначала скачайте файл — в Избранное кладётся копия с этого устройства".into())
                    })?;
                self.saved_add(path, m.sender.clone())
            }
            _ => Err(Error::Invalid("это сообщение в Избранное не сохранить".into())),
        }
    }

    /// Ушло по каналу хотя бы одному устройству.
    pub fn msg_sent(&mut self, id: &str) -> Result<()> {
        if self.db().msg_status(id, MsgStatus::Sent, now_ms())? {
            self.emit_msg_id(id);
        }
        Ok(())
    }

    /// Подтверждено устройством собеседника.
    pub fn msg_delivered(&mut self, id: &str) -> Result<()> {
        let at = now_ms();
        if self.db().msg_status(id, MsgStatus::Delivered, at)? {
            self.journal_sync("st", id, json!({"id": id, "status": 2, "at": at}))?;
            self.emit_msg_id(id);
        }
        Ok(())
    }

    pub async fn recv_msg(&mut self, dev: &str, owner: &str, env: &Envelope) -> Result<()> {
        let b = &env.body;
        let id = b["id"].as_str().unwrap_or_default().to_owned();
        if id.is_empty() || id.len() > 64 {
            return Err(Error::Invalid("идентификатор сообщения".into()));
        }
        let lamport = b["lamport"].as_i64().unwrap_or(0);
        self.see_lamport(lamport)?;
        let kind = if b["kind"] == "file" { "file" } else { "text" };
        let (body, offer) = if kind == "file" {
            let offer: FileOffer = serde_json::from_value(b["file"].clone())?;
            offer.cipher()?;
            let meta = json!({"id": offer.id, "name": crate::files::sanitize_name(&offer.name), "size": offer.size, "mime": offer.mime});
            (meta.to_string(), Some(offer))
        } else {
            let t: String = b["text"].as_str().unwrap_or_default().chars().take(MAX_TEXT).collect();
            (t, None)
        };
        let m = Msg {
            id: id.clone(),
            chat: owner.to_owned(),
            sender: owner.to_owned(),
            sender_device: dev.to_owned(),
            outgoing: false,
            // Время отправки — из сообщения (оно могло ждать в очереди), не из конверта.
            ts: b["ts"].as_i64().filter(|t| *t > 0).unwrap_or(env.ts),
            received_at: now_ms(),
            kind: kind.into(),
            body,
            status: MsgStatus::Delivered as i64,
            delivered_at: Some(now_ms()),
            read_at: None,
            lamport,
            edited_at: None,
        };
        if self.db().msg_insert(&m)? {
            if let Some(offer) = offer {
                self.file_offered(owner, dev, &id, &offer)?;
            }
            self.journal("m", &id, serde_json::to_value(&m)?).await?;
            self.emit_msg(&m);
            self.emit("chats", json!({}));
            self.emit("incoming", json!({"chat": owner, "msg": self.msg_json(&m)}));
        }
        Ok(())
    }

    /// Пользователь прочитал чат.
    pub async fn chat_read(&mut self, chat: &str) -> Result<Value> {
        let at = now_ms();
        let upto = self.lamport.max(self.db().max_lamport()?);
        let mut ids = self.db().mark_read_upto(chat, upto, at)?;
        if ids.is_empty() {
            return Ok(json!({"read": 0}));
        }
        self.journal("rd", "", json!({"chat": chat, "upto": upto, "at": at})).await?;
        // Записи о звонках у каждого свои — собеседнику об их прочтении знать незачем.
        ids.retain(|id| self.db().msg_get(id).ok().flatten().is_none_or(|m| m.kind != "call"));
        if ids.is_empty() {
            self.emit("chats", json!({}));
            return Ok(json!({"read": 0}));
        }
        if let Some(c) = self.contacts.get(chat) {
            let devices: Vec<String> = c.trust.devices.iter().map(|d| d.id.clone()).collect();
            for dev in devices {
                self.send_reliable(&dev, chat, "read", json!({"ids": ids}), "").await?;
            }
        }
        self.emit("chats", json!({}));
        Ok(json!({"read": ids.len()}))
    }

    pub fn recv_read(&mut self, owner: &str, b: &Value) -> Result<()> {
        let at = now_ms();
        for id in b["ids"].as_array().into_iter().flatten().filter_map(Value::as_str).take(1000) {
            let Some(m) = self.db().msg_get(id)? else { continue };
            if m.chat != owner || !m.outgoing {
                continue;
            }
            if self.db().msg_status(id, MsgStatus::Read, at)? {
                self.journal_sync("st", id, json!({"id": id, "status": 3, "at": at}))?;
                self.emit_msg_id(id);
            }
        }
        Ok(())
    }

    /// Правка своего сообщения — только пока собеседник его не прочитал; заметку в «Избранном» — всегда.
    pub async fn message_edit(&mut self, id: &str, text: &str) -> Result<Value> {
        let m = self.db().msg_get(id)?.ok_or_else(|| Error::Invalid("нет такого сообщения".into()))?;
        if !m.outgoing || m.kind != "text" {
            return Err(Error::Invalid("править можно только свои текстовые сообщения".into()));
        }
        let saved = m.chat == SAVED_CHAT;
        if !saved {
            if m.status >= MsgStatus::Read as i64 {
                return Err(Error::Invalid("сообщение уже прочитано — править нельзя".into()));
            }
            self.contact_for_send(&m.chat)?;
        }
        let text = text.trim();
        if text.is_empty() || text.chars().count() > MAX_TEXT {
            return Err(Error::Invalid("недопустимый текст".into()));
        }
        let at = now_ms();
        self.db().msg_edit(id, text, at)?;
        self.journal("ed", id, json!({"id": id, "text": text, "at": at})).await?;
        if !saved {
            let devices: Vec<String> = self.contacts[&m.chat].trust.devices.iter().map(|d| d.id.clone()).collect();
            for dev in devices {
                self.send_reliable(&dev, &m.chat, "edit", json!({"id": id, "text": text, "at": at}), "").await?;
            }
        }
        self.emit_msg_id(id);
        Ok(json!({}))
    }

    pub async fn recv_edit(&mut self, dev: &str, owner: &str, b: &Value) -> Result<()> {
        let id = b["id"].as_str().unwrap_or_default();
        let Some(m) = self.db().msg_get(id)? else { return Ok(()) };
        if m.chat != owner || m.outgoing || m.sender != owner || m.kind != "text" {
            return Ok(());
        }
        if m.read_at.is_some() {
            // Уже прочитано — правку не принимаем и сообщаем отправителю.
            self.send_dc(dev, "edit.reject", json!({"id": id})).await?;
            return Ok(());
        }
        let text: String = b["text"].as_str().unwrap_or_default().chars().take(MAX_TEXT).collect();
        let at = b["at"].as_i64().unwrap_or_else(now_ms);
        if self.db().msg_edit(id, &text, at)? {
            self.journal("ed", id, json!({"id": id, "text": text, "at": at})).await?;
            self.emit_msg_id(id);
        }
        Ok(())
    }

    /// Удалить «у меня» (на всех своих устройствах) или «у всех» (только свои сообщения).
    pub async fn message_delete(&mut self, id: &str, for_all: bool) -> Result<Value> {
        let m = self.db().msg_get(id)?.ok_or_else(|| Error::Invalid("нет такого сообщения".into()))?;
        if for_all {
            if !m.outgoing {
                return Err(Error::Invalid("удалить у всех можно только своё сообщение".into()));
            }
            if let Some(c) = self.contacts.get(&m.chat) {
                let devices: Vec<String> = c.trust.devices.iter().map(|d| d.id.clone()).collect();
                for dev in devices {
                    self.send_reliable(&dev, &m.chat, "delete", json!({"id": id}), "").await?;
                }
            }
        }
        self.file_forget(&m)?;
        self.db().msg_delete(id, now_ms())?;
        self.journal("del", id, json!({"id": id})).await?;
        self.emit("deleted", json!({"id": id, "chat": m.chat}));
        self.emit("chats", json!({}));
        Ok(json!({}))
    }

    pub fn recv_delete(&mut self, owner: &str, b: &Value) -> Result<()> {
        let id = b["id"].as_str().unwrap_or_default();
        let Some(m) = self.db().msg_get(id)? else {
            // Ещё не пришло — запомнить, чтобы не появилось позже.
            self.db().msg_delete(id, now_ms())?;
            return Ok(());
        };
        if m.chat != owner || m.sender != owner {
            return Ok(());
        }
        self.file_forget(&m)?;
        self.db().msg_delete(id, now_ms())?;
        self.journal_sync("del", id, json!({"id": id}))?;
        self.emit("deleted", json!({"id": id, "chat": owner}));
        self.emit("chats", json!({}));
        Ok(())
    }
}
