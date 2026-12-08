//! Файлы «Избранного»: копия на устройстве ([`crate::vault`]) и передача между своими устройствами.
//!
//! Запись о файле (предложение с ключом) и отметки «у какого устройства есть копия» идут по журналу
//! своих устройств: `sf` — новый файл, `fh` — копия появилась или убрана. Сами куски — напрямую по
//! каналу `file-<id>`, как файлы собеседникам, но копия хранится зашифрованной и отдаётся как лежит.
//! Устройство просит `file.accept`/`file.resume` у того своего, где копия есть; если там её уже нет —
//! получает `file.cancel` и пробует другое. Сервер файлов не видит и не хранит.
//!
//! Состояние файла на этом устройстве: `done` — копия здесь; `elsewhere` — копии здесь нет (скачается
//! сама, если включено автоскачивание); `removed` — убрана отсюда вручную или очисткой (сама не
//! скачается); `accepted`/`transferring` — скачивается; `failed` — не скачалась.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::db::{FileRow, Msg};
use super::{Core, Input, Internal, tracing_log};
use crate::files::{FileOffer, MAX_FILE_SIZE};
use crate::p2p::{FileControl, file_kind};
use crate::store::{MsgStatus, SAVED_CHAT};
use crate::util::{now_ms, random_id};
use crate::{Error, Result, vault};

/// Как часто проверять, что скачать.
const SAVED_CHECK: Duration = Duration::from_secs(5);
const HOLDERS: &str = "holders:";

/// Размер файлов в папке (без вложенных), только подходящие под `keep`.
fn dir_bytes(dir: &Path, keep: impl Fn(&str) -> bool) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.filter_map(|e| e.ok())
        .filter(|e| keep(&e.file_name().to_string_lossy()))
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// Размер папки со всем содержимым.
fn tree_bytes(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.filter_map(|e| e.ok())
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => tree_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

impl Core {
    /// Копии файлов «Избранного».
    pub(crate) fn vault_dir(&self) -> PathBuf {
        self.cfg.data_dir.join("saved")
    }

    /// Расшифрованные для открытия копии: очищается при запуске и «Очистить данные».
    pub(crate) fn open_dir(&self) -> PathBuf {
        self.cfg.data_dir.join("open")
    }

    fn holders(&self, id: &str) -> Vec<String> {
        self.store
            .kv_get(&format!("{HOLDERS}{id}"))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    fn holders_put(&self, id: &str, devs: &[String]) -> Result<()> {
        if devs.is_empty() {
            self.store.kv_delete(&format!("{HOLDERS}{id}"))
        } else {
            self.store.kv_put(&format!("{HOLDERS}{id}"), &serde_json::to_vec(devs)?)
        }
    }

    /// Копия у устройства `dev` появилась или убрана.
    fn holder_set(&self, id: &str, dev: &str, has: bool) -> Result<()> {
        let mut h = self.holders(id);
        h.retain(|d| d != dev);
        if has {
            h.push(dev.to_owned());
        }
        self.holders_put(id, &h)
    }

    /// Своя отметка о копии — себе и своим устройствам.
    async fn holder_announce(&mut self, id: &str, msg_id: &str, has: bool) -> Result<()> {
        let me = self.acct()?.dev.id.clone();
        self.holder_set(id, &me, has)?;
        self.journal("fh", msg_id, json!({"id": id, "dev": me, "has": has})).await
    }

    /// Свои устройства с копией (кроме этого и отозванных), сначала те, что в сети.
    fn saved_sources(&self, id: &str) -> Vec<String> {
        let Some(a) = self.acct.as_ref() else { return vec![] };
        let mut v: Vec<String> =
            self.holders(id).into_iter().filter(|d| *d != a.dev.id && a.own.device(d).is_some()).collect();
        v.sort_by_key(|d| !self.dev_online(d));
        v
    }

    /// Для интерфейса: есть ли копия здесь и на скольких своих устройствах ещё; если скачивается — в сети
    /// ли устройство, с которого скачиваем, и есть ли с ним соединение.
    pub(crate) fn saved_file_json(&self, row: &FileRow, v: &mut Value) {
        let src = self.saved_sources(&row.id);
        v["saved"] = json!(true);
        v["here"] = json!(row.state == "done");
        v["holders"] = json!(src.len());
        v["holders_online"] = json!(src.iter().filter(|d| self.dev_online(d)).count());
        if let Some(d) = self.xfer.wanted.get(&row.id) {
            v["source_online"] = json!(self.dev_online(d));
            v["source_connected"] = json!(self.peers.conns.get(d).is_some_and(|c| c.msg_open));
        }
    }

    /// Соединение со своим устройством появилось или пропало: обновить состояние скачиваемых с него файлов.
    pub(crate) fn saved_touch(&mut self, dev: &str) {
        let ids: Vec<String> = self.xfer.wanted.iter().filter(|(_, d)| *d == dev).map(|(f, _)| f.clone()).collect();
        for id in ids {
            if let Ok(Some(r)) = self.db().file_get(&id)
                && r.chat == SAVED_CHAT
            {
                self.emit_msg_id(&r.msg_id);
            }
        }
    }

    /// Файл, который это устройство сейчас отдаёт своему (его состояние не меняется).
    pub(crate) fn saved_serving(&self, id: &str) -> bool {
        self.db().file_get(id).ok().flatten().is_some_and(|r| r.chat == SAVED_CHAT && r.state == "done")
    }

    // ---------- добавление ----------

    /// Положить файл в «Избранное» (с диска или скачанный из переписки — тогда `sender` — его автор).
    /// Копия шифруется в отдельном потоке; исходный файл не меняется.
    pub(crate) fn saved_add(&mut self, path: PathBuf, sender: String) -> Result<Value> {
        self.acct()?;
        let meta = std::fs::metadata(&path).map_err(|_| Error::Invalid("файл не найден".into()))?;
        if !meta.is_file() {
            return Err(Error::Invalid("это не файл".into()));
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err(Error::Invalid("файл больше 1 ГБ".into()));
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("файл").to_owned();
        let (tx, dir, mime) = (self.tx.clone(), self.vault_dir(), super::xfer::guess_mime(&path));
        tokio::task::spawn_blocking(move || {
            let result = vault::store(&path, &dir, mime);
            let _ = tx.send(Input::Internal(Internal::SavedStored { sender, result: Box::new(result) }));
        });
        self.emit("file.preparing", json!({"chat": SAVED_CHAT, "name": name, "size": meta.len()}));
        Ok(json!({"preparing": true, "name": name}))
    }

    pub(crate) async fn saved_stored(&mut self, sender: &str, result: Result<FileOffer>) -> Result<()> {
        let offer = match result {
            Ok(o) => o,
            Err(e) => {
                self.emit("file.error", json!({"chat": SAVED_CHAT, "name": "", "message": e.to_string()}));
                return Ok(());
            }
        };
        let (login, me) = {
            let a = self.acct()?;
            (a.login.clone(), a.dev.id.clone())
        };
        let lamport = self.next_lamport()?;
        let now = now_ms();
        let msg_id = random_id(16);
        self.db().file_put(&FileRow {
            id: offer.id.clone(),
            chat: SAVED_CHAT.into(),
            msg_id: msg_id.clone(),
            outgoing: false,
            offer: serde_json::to_string(&offer)?,
            peer: String::new(),
            path: vault::path(&self.vault_dir(), &offer.id).display().to_string(),
            stamp: String::new(),
            state: "done".into(),
            bytes: offer.size as i64,
            error: String::new(),
            updated_at: now,
        })?;
        let m = Msg {
            id: msg_id.clone(),
            chat: SAVED_CHAT.into(),
            sender: if sender.is_empty() { login } else { sender.to_owned() },
            sender_device: me.clone(),
            outgoing: true,
            ts: now,
            received_at: now,
            kind: "file".into(),
            body: json!({"id": offer.id, "name": offer.name, "size": offer.size, "mime": offer.mime}).to_string(),
            status: MsgStatus::Delivered as i64,
            delivered_at: Some(now),
            read_at: None,
            lamport,
            edited_at: None,
        };
        self.db().msg_insert(&m)?;
        // Свои устройства применят в этом порядке: предложение (с ключом), сообщение, «копия здесь».
        self.journal_sync("sf", &msg_id, json!({"offer": &offer, "msg_id": &msg_id}))?;
        self.journal_sync("m", &msg_id, serde_json::to_value(&m)?)?;
        self.holder_announce(&offer.id, &msg_id, true).await?;
        self.emit_msg(&m);
        self.emit("chats", json!({}));
        tracing_log(&format!("в Избранное: файл {} ({} байт)", offer.id, offer.size));
        Ok(())
    }

    // ---------- журнал своих устройств ----------

    /// `sf`: новый файл «Избранного» на другом своём устройстве.
    pub(crate) fn saved_offer_applied(&mut self, b: &Value) -> Result<bool> {
        let offer: FileOffer = serde_json::from_value(b["offer"].clone())?;
        offer.cipher()?;
        let msg_id = b["msg_id"].as_str().unwrap_or_default();
        if msg_id.is_empty() || msg_id.len() > 64 || self.db().is_tombstoned(msg_id)? {
            return Ok(false);
        }
        if self.db().file_get(&offer.id)?.is_some() {
            return Ok(false);
        }
        self.db().file_put(&FileRow {
            id: offer.id.clone(),
            chat: SAVED_CHAT.into(),
            msg_id: msg_id.to_owned(),
            outgoing: false,
            offer: serde_json::to_string(&offer)?,
            peer: String::new(),
            path: String::new(),
            stamp: String::new(),
            state: "elsewhere".into(),
            bytes: 0,
            error: String::new(),
            updated_at: now_ms(),
        })?;
        self.xfer.saved_check = None;
        Ok(true)
    }

    /// `fh`: копия на своём устройстве появилась или убрана.
    pub(crate) fn saved_holder_applied(&mut self, b: &Value) -> Result<bool> {
        let (id, dev) = (b["id"].as_str().unwrap_or_default(), b["dev"].as_str().unwrap_or_default());
        if id.is_empty() || dev.is_empty() || id.len() > 64 || dev.len() > 64 {
            return Ok(false);
        }
        // Запись о файле могла ещё не прийти — отметку храним и без неё.
        self.holder_set(id, dev, b["has"].as_bool().unwrap_or(false))?;
        if let Some(r) = self.db().file_get(id)? {
            self.emit_msg_id(&r.msg_id);
        }
        self.xfer.saved_check = None;
        Ok(true)
    }

    /// Заметка с файлом удалена: копию, недокачанное и записи — тоже.
    pub(crate) fn saved_forget(&mut self, id: &str) -> Result<()> {
        vault::remove(&self.vault_dir(), id);
        self.db().file_del(id)?;
        self.holders_put(id, &[])
    }

    // ---------- скачивание со своего устройства ----------

    /// Скачать с другого своего устройства (по кнопке или само).
    pub(crate) async fn saved_want(&mut self, id: &str) -> Result<Value> {
        let mut row = self.file_row(id)?;
        if row.state == "done" {
            return Ok(json!({"path": row.path}));
        }
        let Some(dev) = self.saved_sources(id).into_iter().next() else {
            return Err(Error::Invalid("копии этого файла нет ни на одном другом вашем устройстве".into()));
        };
        let connected = self.peers.conns.get(&dev).is_some_and(|c| c.msg_open);
        tracing_log(&format!(
            "файл Избранного {id}: скачиваю со своего устройства {dev} (в сети: {}, соединение: {connected})",
            self.dev_online(&dev)
        ));
        row.peer = dev.clone();
        row.state = "accepted".into();
        row.error.clear();
        row.updated_at = now_ms();
        self.db().file_put(&row)?;
        self.emit_msg_id(&row.msg_id);
        self.xfer.wanted.insert(id.to_owned(), dev);
        self.ensure_progress(id);
        self.file_request(id).await?;
        Ok(json!({}))
    }

    /// Скачивание отменено: недокачанное удаляется, само больше не скачается.
    pub(crate) async fn saved_cancel(&mut self, row: &FileRow) -> Result<Value> {
        if row.state == "done" {
            return Ok(json!({}));
        }
        let dev = self.xfer.wanted.get(&row.id).cloned();
        self.drop_incoming(&row.id);
        if let Some(d) = dev {
            self.close_file_channel(&d, &row.id).await;
            let _ = self.send_dc(&d, file_kind::CANCEL, json!({"id": row.id, "reason": "отменено"})).await;
        }
        self.file_state(&row.id, "removed", "")?;
        Ok(json!({}))
    }

    /// Скачано: сообщить своим устройствам, что копия теперь и здесь.
    pub(crate) async fn saved_received(&mut self, row: &FileRow) -> Result<()> {
        self.holder_announce(&row.id, &row.msg_id, true).await
    }

    /// Убрать копию с этого устройства; запись остаётся, скачать снова можно со своего устройства, где
    /// копия есть. Единственную копию — только с `force`.
    pub(crate) async fn saved_drop(&mut self, id: &str, force: bool) -> Result<Value> {
        let row = self.file_row(id)?;
        if row.chat != SAVED_CHAT {
            return Err(Error::Invalid("это не файл Избранного".into()));
        }
        if row.state != "done" {
            return self.saved_cancel(&row).await;
        }
        if !force && self.saved_sources(id).is_empty() {
            return Err(Error::Invalid("это единственная копия файла — после удаления он пропадёт совсем".into()));
        }
        let freed = self.saved_drop_copy(&row, "removed").await?;
        Ok(json!({"freed": freed}))
    }

    async fn saved_drop_copy(&mut self, row: &FileRow, state: &str) -> Result<u64> {
        for d in self.abort_sending(&row.id, None) {
            self.close_file_channel(&d, &row.id).await;
        }
        let freed = vault::remove(&self.vault_dir(), &row.id);
        let mut r = row.clone();
        r.state = state.into();
        r.path.clear();
        r.bytes = 0;
        r.error.clear();
        r.updated_at = now_ms();
        self.db().file_put(&r)?;
        self.holder_announce(&row.id, &row.msg_id, false).await?;
        self.emit_msg_id(&row.msg_id);
        Ok(freed)
    }

    /// Таймер: скачать нужное (автоскачивание), сменить источник, если он ушёл из сети, а копия есть у
    /// другого; при запуске — проверить, что копии на месте.
    pub(crate) async fn saved_tick(&mut self) {
        if self.xfer.saved_check.is_some_and(|t| t.elapsed() < SAVED_CHECK) {
            return;
        }
        self.xfer.saved_check = Some(Instant::now());
        let Ok(rows) = self.db().files_in_chat(SAVED_CHAT) else { return };
        let first = !self.xfer.saved_verified;
        self.xfer.saved_verified = true;
        let dir = self.vault_dir();
        for r in rows {
            match r.state.as_str() {
                "done" if first => {
                    let ok = serde_json::from_str::<FileOffer>(&r.offer).is_ok_and(|o| vault::present(&dir, &o));
                    if !ok {
                        tracing_log(&format!("файл Избранного {}: копии на месте нет", r.id));
                        if let Err(e) = self.saved_drop_copy(&r, "elsewhere").await {
                            tracing_log(&format!("файл {}: {e}", r.id));
                        }
                    }
                }
                "elsewhere" if self.settings.saved_auto => {
                    if !self.saved_sources(&r.id).is_empty()
                        && let Err(e) = self.saved_want(&r.id).await
                    {
                        tracing_log(&format!("файл {}: {e}", r.id));
                    }
                }
                "accepted" | "transferring" => {
                    let Some(cur) = self.xfer.wanted.get(&r.id).cloned() else { continue };
                    if self.dev_online(&cur) || self.peers.conns.contains_key(&cur) {
                        continue;
                    }
                    // Куски у всех копий одинаковые — продолжить можно с любого своего устройства.
                    if let Some(alt) = self.saved_sources(&r.id).into_iter().find(|d| self.dev_online(d)) {
                        tracing_log(&format!("файл {}: продолжаю с другого своего устройства", r.id));
                        self.xfer.wanted.insert(r.id.clone(), alt.clone());
                        let mut row = r.clone();
                        row.peer = alt;
                        let _ = self.db().file_put(&row);
                    }
                }
                _ => {}
            }
        }
    }

    // ---------- отдача своему устройству ----------

    /// Управление передачей от своего устройства.
    pub(crate) async fn recv_saved_control(&mut self, dev: &str, kind: &str, b: &Value) -> Result<()> {
        let c: FileControl = serde_json::from_value(b.clone())?;
        let row = self.db().file_get(&c.id)?.filter(|r| r.chat == SAVED_CHAT);
        match kind {
            file_kind::ACCEPT | file_kind::RESUME => {
                tracing_log(&format!(
                    "файл Избранного {}: своё устройство {dev} просит с куска {}",
                    c.id,
                    c.from.unwrap_or(0)
                ));
                let dir = self.vault_dir();
                let offer = row
                    .as_ref()
                    .filter(|r| r.state == "done")
                    .and_then(|r| serde_json::from_str::<FileOffer>(&r.offer).ok())
                    .filter(|o| vault::present(&dir, o));
                match offer {
                    Some(o) => self.saved_serve(dev, &o, c.from.unwrap_or(0)).await?,
                    None => {
                        tracing_log(&format!("файл Избранного {}: копии здесь нет — отказываю {dev}", c.id));
                        self.send_dc(
                            dev,
                            file_kind::CANCEL,
                            json!({"id": c.id, "reason": "на этом устройстве копии нет"}),
                        )
                        .await?
                    }
                }
            }
            file_kind::READY => {
                if let Some(n) = self.xfer.ready.get(&(c.id.clone(), dev.to_owned())) {
                    n.notify_one();
                }
            }
            file_kind::DONE => {
                self.abort_sending(&c.id, Some(dev));
                self.close_file_channel(dev, &c.id).await;
            }
            file_kind::CANCEL => {
                self.abort_sending(&c.id, Some(dev));
                // Скачивали отсюда, а копии там нет: забыть это устройство как источник, попробовать другое.
                if self.xfer.wanted.get(&c.id).is_some_and(|d| d == dev) {
                    self.close_file_channel(dev, &c.id).await;
                    self.xfer.wanted.remove(&c.id);
                    self.xfer.receiving.remove(&c.id);
                    self.xfer.last_chunk.remove(&c.id);
                    self.holder_set(&c.id, dev, false)?;
                    if row.is_some() {
                        self.file_state(&c.id, "elsewhere", c.reason.as_deref().unwrap_or_default())?;
                    }
                    self.xfer.saved_check = None;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn saved_serve(&mut self, dev: &str, offer: &FileOffer, from: u64) -> Result<()> {
        let key = (offer.id.clone(), dev.to_owned());
        if let Some(h) = self.xfer.sending.remove(&key) {
            h.abort();
        }
        let Some(conn) = self.peers.conns.get(dev).filter(|c| c.msg_open).map(|c| c.id.clone()) else {
            tracing_log(&format!(
                "файл Избранного {}: соединения с {dev} уже нет — отдам, когда попросит снова",
                offer.id
            ));
            return Ok(());
        };
        let reader = match vault::SealedReader::open(&self.vault_dir(), offer, from) {
            Ok(r) => r,
            Err(e) => {
                return self.send_dc(dev, file_kind::CANCEL, json!({"id": offer.id, "reason": e.to_string()})).await;
            }
        };
        tracing_log(&format!("файл Избранного {}: отдаю своему устройству {dev} с куска {from}", offer.id));
        self.spawn_send(dev, conn, &offer.id, Box::new(reader), offer.size, from);
        Ok(())
    }

    // ---------- открыть, сохранить ----------

    /// Расшифровать копию: `open` — во временную папку (открыть приложением системы), `save` — в загрузки.
    /// Ответ — событием `file.exported` (или `file.error`).
    pub(crate) fn saved_export(&mut self, id: &str, purpose: &str) -> Result<Value> {
        let row = self.file_row(id)?;
        if row.chat != SAVED_CHAT || row.state != "done" {
            return Err(Error::Invalid("файла нет на этом устройстве — сначала скачайте его".into()));
        }
        let offer: FileOffer = serde_json::from_str(&row.offer)?;
        let open = purpose == "open";
        let to = if open { self.open_dir().join(&offer.id) } else { PathBuf::from(&self.settings.download_dir) };
        // Уже открывали — та же копия.
        let ready = to.join(crate::files::sanitize_name(&offer.name));
        if open && std::fs::metadata(&ready).is_ok_and(|m| m.len() == offer.size) {
            self.emit("file.exported", json!({"id": id, "purpose": purpose, "path": ready.display().to_string()}));
            return Ok(json!({"exporting": false}));
        }
        let (tx, dir, id_owned, purpose_owned) = (self.tx.clone(), self.vault_dir(), id.to_owned(), purpose.to_owned());
        tokio::task::spawn_blocking(move || {
            let result = vault::export(&dir, &offer, &to);
            let _ = tx.send(Input::Internal(Internal::SavedExported {
                id: id_owned,
                purpose: purpose_owned,
                result: Box::new(result),
            }));
        });
        Ok(json!({"exporting": true}))
    }

    pub(crate) fn saved_exported(&mut self, id: &str, purpose: &str, result: Result<PathBuf>) {
        match result {
            Ok(p) => self.emit("file.exported", json!({"id": id, "purpose": purpose, "path": p.display().to_string()})),
            Err(e) => {
                let name = self
                    .db()
                    .file_get(id)
                    .ok()
                    .flatten()
                    .and_then(|r| serde_json::from_str::<FileOffer>(&r.offer).ok())
                    .map(|o| o.name)
                    .unwrap_or_default();
                self.emit("file.error", json!({"chat": SAVED_CHAT, "id": id, "name": name, "message": e.to_string()}))
            }
        }
    }

    // ---------- хранилище ----------

    /// Сколько места занимает «Избранное» на этом устройстве.
    pub(crate) fn storage_info(&self) -> Result<Value> {
        let (mut files, mut bytes, mut unique, mut unique_bytes) = (0u64, 0u64, 0u64, 0u64);
        for r in self.db().files_in_chat(SAVED_CHAT)?.iter().filter(|r| r.state == "done") {
            let size = std::fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
            files += 1;
            bytes += size;
            if self.saved_sources(&r.id).is_empty() {
                unique += 1;
                unique_bytes += size;
            }
        }
        let temp = tree_bytes(&self.open_dir()) + dir_bytes(&self.vault_dir(), |n| n.ends_with(".part"));
        Ok(json!({
            "saved_files": files, "saved_bytes": bytes, "unique_files": unique, "unique_bytes": unique_bytes,
            "temp_bytes": temp, "auto": self.settings.saved_auto,
        }))
    }

    /// «Очистить данные»: копии файлов «Избранного», которые есть на других своих устройствах (с
    /// `unique` — и единственные), недокачанное и временное. Переписка и заметки остаются; убранное
    /// само не скачается.
    pub(crate) async fn storage_clear(&mut self, unique: bool) -> Result<Value> {
        let (mut freed, mut kept) = (0u64, 0u64);
        let rows = self.db().files_in_chat(SAVED_CHAT)?;
        for r in rows {
            match r.state.as_str() {
                "done" if unique || !self.saved_sources(&r.id).is_empty() => {
                    freed += self.saved_drop_copy(&r, "removed").await?;
                }
                "done" => kept += 1,
                "accepted" | "transferring" | "failed" => {
                    freed +=
                        std::fs::metadata(vault::part_path(&self.vault_dir(), &r.id)).map(|m| m.len()).unwrap_or(0);
                    self.saved_cancel(&r).await?;
                }
                _ => {}
            }
        }
        let open = self.open_dir();
        freed += tree_bytes(&open);
        let _ = std::fs::remove_dir_all(&open);
        // Недокачанное, которое уже никому не нужно.
        if let Ok(rd) = std::fs::read_dir(self.vault_dir()) {
            for e in rd.filter_map(|e| e.ok()) {
                let name = e.file_name().to_string_lossy().into_owned();
                let id = name.trim_end_matches(".nlv.part");
                if name.ends_with(".nlv.part") && !self.xfer.wanted.contains_key(id) {
                    freed += e.metadata().map(|m| m.len()).unwrap_or(0);
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        tracing_log(&format!("очистка данных: освобождено {freed} байт, единственных копий оставлено {kept}"));
        Ok(json!({"freed": freed, "kept_unique": kept}))
    }
}
