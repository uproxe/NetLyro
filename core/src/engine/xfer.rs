//! Передача файлов.
//!
//! Отправитель готовит файл (SHA-256, случайный ключ) и отправляет сообщение-предложение; сам файл
//! никуда не уходит, пока получатель не согласится. Получатель просит `file.accept`/`file.resume`
//! с номером куска — отправитель открывает канал `file-<id>` и шлёт куски. После обрыва получатель
//! снова просит продолжить с первого недостающего куска (по длине `.part`), в том числе после
//! перезапуска приложения. Сервер файлы не видит и не хранит.
//!
//! Файлы «Избранного» между своими устройствами идут по тем же каналам — см. [`super::saved`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use super::db::{FileRow, Msg};
use super::host::RtcHost;
use super::{Core, Input, Internal, tracing_log};
use crate::files::{CHUNK_SIZE, FileOffer, MAX_FILE_SIZE, TAG_SIZE};
use crate::p2p::{FileControl, decode_chunk_frame, encode_chunk_frame, file_channel_label, file_kind};
use crate::store::{MsgStatus, SAVED_CHAT};
use crate::transfer::{ChunkSource, IncomingFile, OutgoingFile};
use crate::util::{now_ms, random_id};
use crate::{Error, Result};

/// Как часто сообщать интерфейсу о ходе передачи.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// Как часто записывать ход передачи в базу.
const SAVE_EVERY: Duration = Duration::from_secs(3);
/// Нет кусков дольше этого — попросить продолжить заново.
const STALL: Duration = Duration::from_secs(20);
/// После стольких просьб без ответа соединение открывается заново.
const STALL_RECONNECT: u32 = 3;

#[derive(Default)]
pub(crate) struct Transfers {
    /// Принимаемые файлы (открытый `.part`).
    pub incoming: HashMap<String, IncomingFile>,
    /// Входящие, которые открываются (подсчёт SHA-256 уже принятого).
    pub opening: HashSet<String>,
    /// Входящие, которые ждут отправителя: файл → его устройство.
    pub wanted: HashMap<String, String>,
    pub loaded: bool,
    /// Отправка: (файл, устройство) → задача.
    pub sending: HashMap<(String, String), JoinHandle<()>>,
    pub progress: HashMap<String, Progress>,
    /// Когда пришёл последний кусок или ушла последняя просьба.
    pub last_chunk: HashMap<String, Instant>,
    /// Входящие, куски которых идут сейчас (состояние «передаётся» уже записано).
    pub receiving: HashSet<String>,
    /// Отправка: (файл, устройство) → «получатель готов» (`file.ready`).
    pub ready: HashMap<(String, String), Arc<Notify>>,
    /// «Избранное»: когда последний раз проверяли, что скачать.
    pub saved_check: Option<Instant>,
    /// «Избранное»: копии на месте — проверено после запуска.
    pub saved_verified: bool,
    /// Сколько раз подряд просили продолжить, а куски так и не пошли.
    pub stalls: HashMap<String, u32>,
}

/// Сколько ждать `file.ready` от получателя. Версии до 0.5 его не присылают — тогда отправка
/// начинается по истечении этого времени.
const READY_WAIT: Duration = Duration::from_secs(5);

pub(crate) struct Progress {
    bytes: u64,
    size: u64,
    chat: String,
    msg_id: String,
    emitted: Option<Instant>,
    saved: Option<Instant>,
    dirty: bool,
}

/// Тип файла по расширению (для показа картинок и значков).
pub(crate) fn guess_mime(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "ogg" | "opus" => "audio/ogg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "tar" => "application/x-tar",
        "gz" => "application/gzip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "apk" => "application/vnd.android.package-archive",
        _ => "application/octet-stream",
    }
}

/// Отправка кусков в канал. Ошибка `file:…` — с файлом (изменён, удалён), `net:…` — с соединением.
#[allow(clippy::too_many_arguments)]
async fn send_chunks(
    host: Arc<dyn RtcHost>,
    conn: &str,
    label: &str,
    mut reader: Box<dyn ChunkSource>,
    size: u64,
    from: u64,
    tx: &mpsc::UnboundedSender<Input>,
    id: &str,
    ready: Arc<Notify>,
) -> std::result::Result<u64, String> {
    host.open_channel(conn, label).await.map_err(|e| format!("net:{e}"))?;
    if tokio::time::timeout(READY_WAIT, ready.notified()).await.is_err() {
        tracing_log(&format!("файл {id}: получатель не сообщил о готовности — начинаю без этого"));
    }
    let mut sent = (from * CHUNK_SIZE as u64).min(size);
    let mut last = Instant::now();
    while let Some((i, sealed)) = reader.next_chunk().map_err(|e| format!("file:{e}"))? {
        let n = (sealed.len() - TAG_SIZE) as u64;
        host.send_binary(conn, label, &encode_chunk_frame(i, &sealed)).await.map_err(|e| format!("net:{e}"))?;
        sent += n;
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            let _ = tx.send(Input::Internal(Internal::FileSendProgress { id: id.to_owned(), bytes: sent }));
        }
    }
    let _ = tx.send(Input::Internal(Internal::FileSendProgress { id: id.to_owned(), bytes: sent }));
    Ok(sent)
}

impl Core {
    pub(crate) fn file_row(&self, id: &str) -> Result<FileRow> {
        self.db().file_get(id)?.ok_or_else(|| Error::Invalid("нет такого файла".into()))
    }

    /// Изменить состояние файла и показать это в сообщении.
    pub(crate) fn file_state(&mut self, id: &str, state: &str, error: &str) -> Result<()> {
        let Some(mut row) = self.db().file_get(id)? else { return Ok(()) };
        if row.state == state && row.error == error {
            return Ok(());
        }
        row.state = state.to_owned();
        row.error = error.to_owned();
        if state == "done" {
            let offer: FileOffer = serde_json::from_str(&row.offer)?;
            row.bytes = offer.size as i64;
        }
        row.updated_at = now_ms();
        self.db().file_put(&row)?;
        self.emit_msg_id(&row.msg_id);
        Ok(())
    }

    // ---------- отправка ----------

    /// Отправить файл: сначала подсчёт SHA-256 (в отдельном потоке), потом сообщение-предложение.
    pub fn file_send(&mut self, chat: &str, path: PathBuf) -> Result<Value> {
        if chat == SAVED_CHAT {
            return self.saved_add(path, String::new());
        }
        self.contact_for_send(chat)?;
        let meta = std::fs::metadata(&path).map_err(|_| Error::Invalid("файл не найден".into()))?;
        if !meta.is_file() {
            return Err(Error::Invalid("это не файл".into()));
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err(Error::Invalid("файл больше 1 ГБ".into()));
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("файл").to_owned();
        let tx = self.tx.clone();
        let chat_owned = chat.to_owned();
        let mime = guess_mime(&path);
        tokio::task::spawn_blocking(move || {
            let result = OutgoingFile::prepare(&path, mime);
            let _ =
                tx.send(Input::Internal(Internal::FilePrepared { chat: chat_owned, path, result: Box::new(result) }));
        });
        self.emit("file.preparing", json!({"chat": chat, "name": name, "size": meta.len()}));
        Ok(json!({"preparing": true, "name": name}))
    }

    pub async fn file_prepared(&mut self, chat: &str, path: PathBuf, result: Result<OutgoingFile>) -> Result<()> {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("файл").to_owned();
        let of = match result.and_then(|of| self.contact_for_send(chat).map(|_| of)) {
            Ok(of) => of,
            Err(e) => {
                self.emit("file.error", json!({"chat": chat, "name": name, "message": e.to_string()}));
                return Ok(());
            }
        };
        let lamport = self.next_lamport()?;
        let now = now_ms();
        let msg_id = random_id(16);
        self.db().file_put(&FileRow {
            id: of.offer.id.clone(),
            chat: chat.to_owned(),
            msg_id: msg_id.clone(),
            outgoing: true,
            offer: serde_json::to_string(&of.offer)?,
            peer: String::new(),
            path: of.path.display().to_string(),
            stamp: serde_json::to_string(&of.stamp)?,
            state: "offered".into(),
            bytes: 0,
            error: String::new(),
            updated_at: now,
        })?;
        let a = self.acct()?;
        let m = Msg {
            id: msg_id,
            chat: chat.to_owned(),
            sender: a.login.clone(),
            sender_device: a.dev.id.clone(),
            outgoing: true,
            ts: now,
            received_at: now,
            kind: "file".into(),
            body: json!({"id": of.offer.id, "name": of.offer.name, "size": of.offer.size, "mime": of.offer.mime})
                .to_string(),
            status: MsgStatus::Queued as i64,
            delivered_at: None,
            read_at: None,
            lamport,
            edited_at: None,
        };
        self.deliver_new(m).await?;
        Ok(())
    }

    /// Получатель попросил файл (с начала или с куска `from`).
    async fn start_send(&mut self, dev: &str, row: &FileRow, from: u64) -> Result<()> {
        let key = (row.id.clone(), dev.to_owned());
        if let Some(h) = self.xfer.sending.remove(&key) {
            h.abort();
        }
        let Some(conn) = self.peers.conns.get(dev).filter(|c| c.msg_open).map(|c| c.id.clone()) else { return Ok(()) };
        let of = OutgoingFile {
            path: PathBuf::from(&row.path),
            stamp: serde_json::from_str(&row.stamp)?,
            offer: serde_json::from_str(&row.offer)?,
        };
        if !of.unchanged() {
            let reason = "файл изменён или удалён у отправителя";
            self.file_state(&row.id, "failed", reason)?;
            self.send_dc(dev, file_kind::CANCEL, json!({"id": row.id, "reason": reason})).await?;
            return Ok(());
        }
        let reader = match of.reader(from) {
            Ok(r) => r,
            Err(e) => {
                let reason = e.to_string();
                self.file_state(&row.id, "failed", &reason)?;
                self.send_dc(dev, file_kind::CANCEL, json!({"id": row.id, "reason": reason})).await?;
                return Ok(());
            }
        };
        tracing_log(&format!("файл {}: отправка на {dev} с куска {from}", row.id));
        self.file_state(&row.id, "transferring", "")?;
        self.ensure_progress(&row.id);
        self.spawn_send(dev, conn, &row.id, Box::new(reader), of.offer.size, from);
        Ok(())
    }

    /// Отправка кусков в отдельной задаче; конец — `FileSendEnded`.
    pub(crate) fn spawn_send(
        &mut self,
        dev: &str,
        conn: String,
        id: &str,
        reader: Box<dyn ChunkSource>,
        size: u64,
        from: u64,
    ) {
        let key = (id.to_owned(), dev.to_owned());
        let (host, tx, id, dev_owned) = (self.host.clone(), self.tx.clone(), id.to_owned(), dev.to_owned());
        let label = file_channel_label(&id);
        let ready = Arc::new(Notify::new());
        self.xfer.ready.insert(key.clone(), ready.clone());
        let h = tokio::spawn(async move {
            let result = send_chunks(host, &conn, &label, reader, size, from, &tx, &id, ready).await;
            let _ = tx.send(Input::Internal(Internal::FileSendEnded { id, dev: dev_owned, result }));
        });
        self.xfer.sending.insert(key, h);
    }

    pub async fn file_send_ended(
        &mut self,
        id: &str,
        dev: &str,
        result: std::result::Result<u64, String>,
    ) -> Result<()> {
        let key = (id.to_owned(), dev.to_owned());
        // Задачу могли уже заменить новой (получатель попросил продолжить заново).
        if self.xfer.sending.get(&key).is_some_and(|h| h.is_finished()) {
            self.xfer.sending.remove(&key);
            self.xfer.ready.remove(&key);
        }
        // Отдавали своему устройству файл «Избранного»: у этой копии состояние не меняется.
        if self.saved_serving(id) {
            match result {
                Ok(n) => tracing_log(&format!("файл Избранного {id}: отдано {n} байт на {dev}")),
                Err(e) => {
                    tracing_log(&format!("файл Избранного {id}: отдача на {dev} прервана ({e})"));
                    if let Some(reason) = e.strip_prefix("file:") {
                        let _ = self.send_dc(dev, file_kind::CANCEL, json!({"id": id, "reason": reason})).await;
                    }
                }
            }
            return Ok(());
        }
        match result {
            Ok(n) => tracing_log(&format!("файл {id}: отправлено {n} байт на {dev}, жду подтверждения")),
            Err(e) if e.starts_with("file:") => {
                let reason = e.trim_start_matches("file:").to_owned();
                self.file_state(id, "failed", &reason)?;
                let _ = self.send_dc(dev, file_kind::CANCEL, json!({"id": id, "reason": reason})).await;
            }
            Err(e) => {
                tracing_log(&format!("файл {id}: отправка на {dev} прервана ({e}), получатель попросит продолжить"));
                self.file_state(id, "accepted", "")?;
            }
        }
        Ok(())
    }

    pub(crate) fn abort_sending(&mut self, id: &str, dev: Option<&str>) -> Vec<String> {
        let keys: Vec<(String, String)> =
            self.xfer.sending.keys().filter(|(f, d)| f == id && dev.is_none_or(|x| x == d)).cloned().collect();
        let mut devs = vec![];
        for k in keys {
            if let Some(h) = self.xfer.sending.remove(&k) {
                h.abort();
            }
            self.xfer.ready.remove(&k);
            devs.push(k.1);
        }
        devs
    }

    pub(crate) async fn close_file_channel(&self, dev: &str, id: &str) {
        if let Some(c) = self.peers.conns.get(dev) {
            self.host.close_channel(&c.id, &file_channel_label(id)).await;
        }
    }

    // ---------- приём ----------

    /// Пришло сообщение с файлом — запомнить предложение (ключ хранится только в локальной базе).
    pub fn file_offered(&mut self, owner: &str, dev: &str, msg_id: &str, offer: &FileOffer) -> Result<()> {
        if self.db().file_get(&offer.id)?.is_some() {
            return Ok(());
        }
        self.db().file_put(&FileRow {
            id: offer.id.clone(),
            chat: owner.to_owned(),
            msg_id: msg_id.to_owned(),
            outgoing: false,
            offer: serde_json::to_string(offer)?,
            peer: dev.to_owned(),
            path: String::new(),
            stamp: String::new(),
            state: "offered".into(),
            bytes: 0,
            error: String::new(),
            updated_at: now_ms(),
        })
    }

    pub async fn file_accept(&mut self, id: &str) -> Result<Value> {
        let row = self.file_row(id)?;
        if row.chat == SAVED_CHAT {
            return self.saved_want(id).await;
        }
        if row.outgoing {
            return Err(Error::Invalid("это ваш файл".into()));
        }
        match row.state.as_str() {
            "done" => return Ok(json!({"path": row.path})),
            "offered" | "failed" | "accepted" | "transferring" => {}
            "cancelled" => return Err(Error::Invalid("передача отменена".into())),
            _ => return Err(Error::Invalid("файл недоступен".into())),
        }
        self.xfer.wanted.insert(id.to_owned(), row.peer.clone());
        self.file_state(id, "accepted", "")?;
        self.ensure_progress(id);
        self.file_request(id).await?;
        Ok(json!({}))
    }

    /// Открыть `.part` (если ещё не открыт) и попросить отправителя продолжить.
    pub(crate) async fn file_request(&mut self, id: &str) -> Result<()> {
        let Some(dev) = self.xfer.wanted.get(id).cloned() else { return Ok(()) };
        let Some(inc) = self.xfer.incoming.get(id) else {
            if self.xfer.opening.insert(id.to_owned()) {
                let row = self.file_row(id)?;
                let offer: FileOffer = serde_json::from_str(&row.offer)?;
                // «Избранное» — в своё хранилище, зашифрованным; файлы собеседников — в загрузки.
                let saved = row.chat == SAVED_CHAT;
                let dir = if saved { self.vault_dir() } else { PathBuf::from(&self.settings.download_dir) };
                let (tx, id) = (self.tx.clone(), id.to_owned());
                tokio::task::spawn_blocking(move || {
                    let result =
                        if saved { IncomingFile::open_sealed(&dir, &offer) } else { IncomingFile::open(&dir, &offer) };
                    let _ = tx.send(Input::Internal(Internal::IncomingOpened { id, result: Box::new(result) }));
                });
            }
            return Ok(());
        };
        let from = inc.next_index();
        if !self.peers.conns.get(&dev).is_some_and(|c| c.msg_open) {
            // Соединения нет — оно откроется (файл ждёт этого устройства), тогда и попросим.
            tracing_log(&format!(
                "файл {id}: жду соединения с {dev} (в сети: {}, соединение: {})",
                self.dev_online(&dev),
                if self.peers.conns.contains_key(&dev) { "устанавливается" } else { "нет" }
            ));
            return Ok(());
        }
        let k = if from == 0 { file_kind::ACCEPT } else { file_kind::RESUME };
        self.send_dc(&dev, k, json!({"id": id, "from": from})).await?;
        self.xfer.last_chunk.insert(id.to_owned(), Instant::now());
        Ok(())
    }

    pub async fn file_opened(&mut self, id: &str, result: Result<IncomingFile>) -> Result<()> {
        self.xfer.opening.remove(id);
        match result {
            Ok(inc) => {
                if !self.xfer.wanted.contains_key(id) {
                    inc.discard();
                    return Ok(());
                }
                self.file_progress(id, inc.received_bytes(), true);
                self.xfer.incoming.insert(id.to_owned(), inc);
                self.file_request(id).await
            }
            Err(e) => {
                self.xfer.wanted.remove(id);
                self.file_state(id, "failed", &e.to_string())
            }
        }
    }

    /// Кусок файла из канала `file-<id>`.
    pub async fn file_chunk(&mut self, dev: &str, id: &str, data: &[u8]) -> Result<()> {
        if self.xfer.wanted.get(id).is_none_or(|d| d != dev) {
            return Ok(());
        }
        let r = {
            let Some(inc) = self.xfer.incoming.get_mut(id) else { return Ok(()) };
            decode_chunk_frame(data)
                .and_then(|(i, sealed)| inc.push(i, sealed))
                .map(|_| (inc.received_bytes(), inc.is_complete()))
        };
        let (bytes, complete) = match r {
            Ok(v) => v,
            Err(e) => {
                tracing_log(&format!("файл {id}: {e}"));
                self.drop_incoming(id);
                self.file_state(id, "failed", &e.to_string())?;
                self.close_file_channel(dev, id).await;
                self.send_dc(dev, file_kind::CANCEL, json!({"id": id, "reason": e.to_string()})).await?;
                return Ok(());
            }
        };
        self.xfer.last_chunk.insert(id.to_owned(), Instant::now());
        self.xfer.stalls.remove(id);
        if self.xfer.receiving.insert(id.to_owned()) {
            self.file_state(id, "transferring", "")?;
        }
        self.file_progress(id, bytes, complete);
        if complete && let Some(inc) = self.xfer.incoming.remove(id) {
            let (tx, id, dev) = (self.tx.clone(), id.to_owned(), dev.to_owned());
            tokio::task::spawn_blocking(move || {
                let result = inc.finish();
                let _ = tx.send(Input::Internal(Internal::IncomingFinished { id, dev, result }));
            });
        }
        Ok(())
    }

    pub async fn file_finished(&mut self, id: &str, dev: &str, result: Result<PathBuf>) -> Result<()> {
        self.xfer.wanted.remove(id);
        self.xfer.stalls.remove(id);
        self.xfer.receiving.remove(id);
        self.xfer.last_chunk.remove(id);
        self.close_file_channel(dev, id).await;
        match result {
            Ok(path) => {
                if let Some(mut row) = self.db().file_get(id)? {
                    row.path = path.display().to_string();
                    self.db().file_put(&row)?;
                }
                self.file_state(id, "done", "")?;
                self.xfer.progress.remove(id);
                tracing_log(&format!("файл {id} принят: {}", path.display()));
                let _ = self.send_dc(dev, file_kind::DONE, json!({"id": id, "ok": true})).await;
                if let Some(row) = self.db().file_get(id)?.filter(|r| r.chat == SAVED_CHAT) {
                    self.saved_received(&row).await?;
                }
            }
            Err(e) => {
                self.file_state(id, "failed", &e.to_string())?;
                let _ =
                    self.send_dc(dev, file_kind::DONE, json!({"id": id, "ok": false, "reason": e.to_string()})).await;
            }
        }
        Ok(())
    }

    pub async fn file_reject(&mut self, id: &str) -> Result<Value> {
        let row = self.file_row(id)?;
        if row.outgoing || row.state == "done" {
            return Err(Error::Invalid("отказаться можно только от входящего файла".into()));
        }
        self.drop_incoming(id);
        self.file_state(id, "rejected", "")?;
        self.send_reliable(&row.peer, &row.chat, file_kind::REJECT, json!({"id": id}), "").await?;
        Ok(json!({}))
    }

    /// Отмена: своего файла — для всех получателей, входящего — приёма.
    pub async fn file_cancel(&mut self, id: &str) -> Result<Value> {
        let row = self.file_row(id)?;
        if row.chat == SAVED_CHAT {
            return self.saved_cancel(&row).await;
        }
        if row.state == "done" {
            return Ok(json!({}));
        }
        if row.outgoing {
            for d in self.abort_sending(id, None) {
                self.close_file_channel(&d, id).await;
            }
            self.file_state(id, "cancelled", "")?;
            let devices: Vec<String> = self
                .contacts
                .get(&row.chat)
                .map(|c| c.trust.devices.iter().map(|d| d.id.clone()).collect())
                .unwrap_or_default();
            for d in devices {
                self.send_reliable(
                    &d,
                    &row.chat,
                    file_kind::CANCEL,
                    json!({"id": id, "reason": "отправитель отменил"}),
                    "",
                )
                .await?;
            }
        } else {
            let was_active = self.xfer.wanted.contains_key(id);
            self.drop_incoming(id);
            self.close_file_channel(&row.peer, id).await;
            self.file_state(id, "cancelled", "")?;
            if was_active {
                self.send_reliable(
                    &row.peer,
                    &row.chat,
                    file_kind::CANCEL,
                    json!({"id": id, "reason": "получатель отменил"}),
                    "",
                )
                .await?;
            }
        }
        Ok(json!({}))
    }

    pub(crate) fn drop_incoming(&mut self, id: &str) {
        self.xfer.wanted.remove(id);
        self.xfer.stalls.remove(id);
        self.xfer.receiving.remove(id);
        self.xfer.last_chunk.remove(id);
        self.xfer.progress.remove(id);
        if let Some(inc) = self.xfer.incoming.remove(id) {
            inc.discard();
        }
    }

    /// Сообщение с файлом удалено: остановить передачу (сохранённый файл в папке загрузок остаётся;
    /// копия файла «Избранного» удаляется).
    pub fn file_forget(&mut self, m: &Msg) -> Result<()> {
        if m.kind != "file" {
            return Ok(());
        }
        let meta: Value = serde_json::from_str(&m.body).unwrap_or_default();
        let id = meta["id"].as_str().unwrap_or_default().to_owned();
        if id.is_empty() {
            return Ok(());
        }
        self.abort_sending(&id, None);
        self.drop_incoming(&id);
        if m.chat == SAVED_CHAT {
            self.saved_forget(&id)?;
        }
        Ok(())
    }

    /// Управление передачей от собеседника.
    pub async fn recv_file_control(&mut self, dev: &str, owner: &str, kind: &str, b: &Value) -> Result<()> {
        let c: FileControl = serde_json::from_value(b.clone())?;
        let Some(row) = self.db().file_get(&c.id)? else { return Ok(()) };
        if row.chat != owner {
            return Ok(());
        }
        match kind {
            file_kind::ACCEPT | file_kind::RESUME if row.outgoing => {
                if matches!(row.state.as_str(), "cancelled" | "failed") {
                    let reason = if row.error.is_empty() {
                        "отправитель отменил".to_owned()
                    } else {
                        row.error.clone()
                    };
                    self.send_dc(dev, file_kind::CANCEL, json!({"id": row.id, "reason": reason})).await?;
                    return Ok(());
                }
                self.start_send(dev, &row, c.from.unwrap_or(0)).await?;
            }
            file_kind::READY if row.outgoing => {
                if let Some(n) = self.xfer.ready.get(&(row.id.clone(), dev.to_owned())) {
                    n.notify_one();
                }
            }
            file_kind::DONE if row.outgoing => {
                self.abort_sending(&row.id, Some(dev));
                self.close_file_channel(dev, &row.id).await;
                if c.ok == Some(true) {
                    self.file_state(&row.id, "done", "")?;
                    self.xfer.progress.remove(&row.id);
                } else {
                    self.file_state(
                        &row.id,
                        "failed",
                        c.reason.as_deref().unwrap_or("получатель не смог проверить файл"),
                    )?;
                }
            }
            file_kind::REJECT if row.outgoing => {
                self.abort_sending(&row.id, Some(dev));
                if row.state != "done" {
                    self.file_state(&row.id, "rejected", "")?;
                }
            }
            file_kind::CANCEL => {
                let reason = c.reason.unwrap_or_default();
                if row.outgoing {
                    self.abort_sending(&row.id, Some(dev));
                    self.close_file_channel(dev, &row.id).await;
                    let others = self.xfer.sending.keys().any(|(f, _)| *f == row.id);
                    if row.state != "done" && !others {
                        self.file_state(&row.id, "cancelled", &reason)?;
                    }
                } else if row.peer == dev && row.state != "done" {
                    self.drop_incoming(&row.id);
                    self.file_state(&row.id, "cancelled", &reason)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    // ---------- соединения ----------

    /// Канал файла открыт (у получателя — отправителем).
    pub async fn file_channel_open(&mut self, dev: &str, id: &str) {
        if self.xfer.wanted.get(id).is_some_and(|d| d == dev) {
            self.xfer.last_chunk.insert(id.to_owned(), Instant::now());
            // Канал открыт, и интерфейс его уже слушает, — отправитель может слать куски.
            if let Err(e) = self.send_dc(dev, file_kind::READY, json!({"id": id})).await {
                tracing_log(&format!("файл {id}: file.ready не ушёл: {e}"));
            }
        }
    }

    pub fn file_channel_closed(&mut self, dev: &str, id: &str) {
        if self.xfer.wanted.get(id).is_some_and(|d| d == dev) {
            tracing_log(&format!("канал файла {id} закрыт до конца передачи — продолжим после переподключения"));
        }
    }

    /// Есть входящий файл, который ждёт это устройство.
    pub fn files_need_peer(&self, dev: &str) -> bool {
        self.xfer.wanted.values().any(|d| d == dev)
    }

    /// Идёт передача с устройством (соединение не закрывать за простоем).
    pub fn xfer_active_with(&self, dev: &str) -> bool {
        self.xfer.sending.keys().any(|(_, d)| d == dev)
            || self
                .xfer
                .wanted
                .iter()
                .any(|(id, d)| d == dev && self.xfer.last_chunk.get(id).is_some_and(|t| t.elapsed() < STALL))
    }

    /// Соединение закрыто: отправка остановлена, приём продолжится при следующем соединении.
    pub fn xfer_conn_closed(&mut self, dev: &str) {
        let ids: Vec<String> = self.xfer.sending.keys().filter(|(_, d)| d == dev).map(|(f, _)| f.clone()).collect();
        for id in ids {
            self.abort_sending(&id, Some(dev));
            if !self.xfer.sending.keys().any(|(f, _)| *f == id) && !self.saved_serving(&id) {
                let _ = self.file_state(&id, "accepted", "");
            }
        }
        let incoming: Vec<String> =
            self.xfer.wanted.iter().filter(|(_, d)| *d == dev).map(|(f, _)| f.clone()).collect();
        for id in incoming {
            self.xfer.last_chunk.remove(&id);
            if self.xfer.receiving.remove(&id) {
                let _ = self.file_state(&id, "accepted", "");
            }
        }
        self.saved_touch(dev);
    }

    /// Канал `msg` с устройством открыт — попросить продолжить принимаемые с него файлы.
    pub async fn files_on_connect(&mut self, dev: &str) -> Result<()> {
        let ids: Vec<String> = self.xfer.wanted.iter().filter(|(_, d)| *d == dev).map(|(f, _)| f.clone()).collect();
        for id in ids {
            if let Err(e) = self.file_request(&id).await {
                tracing_log(&format!("файл {id}: {e}"));
            }
        }
        self.saved_touch(dev);
        Ok(())
    }

    // ---------- ход передачи ----------

    pub(crate) fn ensure_progress(&mut self, id: &str) {
        if self.xfer.progress.contains_key(id) {
            return;
        }
        let Ok(Some(row)) = self.db().file_get(id) else { return };
        let size = serde_json::from_str::<FileOffer>(&row.offer).map(|o| o.size).unwrap_or(0);
        self.xfer.progress.insert(
            id.to_owned(),
            Progress {
                bytes: row.bytes.max(0) as u64,
                size,
                chat: row.chat,
                msg_id: row.msg_id,
                emitted: None,
                saved: Some(Instant::now()),
                dirty: false,
            },
        );
    }

    pub fn file_progress(&mut self, id: &str, bytes: u64, force: bool) {
        self.ensure_progress(id);
        let Some(p) = self.xfer.progress.get_mut(id) else { return };
        p.bytes = bytes;
        p.dirty = true;
        let emit = force || p.emitted.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY);
        let save = force || p.saved.is_none_or(|t| t.elapsed() >= SAVE_EVERY);
        let v = json!({"id": id, "chat": p.chat, "msg_id": p.msg_id, "bytes": bytes, "size": p.size});
        if emit {
            p.emitted = Some(Instant::now());
            p.dirty = false;
        }
        if save {
            p.saved = Some(Instant::now());
        }
        if emit {
            self.emit("file.progress", v);
        }
        if save && let Ok(Some(mut row)) = self.db().file_get(id) {
            row.bytes = bytes as i64;
            let _ = self.db().file_put(&row);
        }
    }

    /// Таймер: незаконченные передачи после запуска, отложенные сообщения о ходе, зависшие передачи.
    pub async fn files_tick(&mut self) {
        if !self.xfer.loaded {
            self.xfer.loaded = true;
            if let Ok(rows) = self.db().files_by_state(&["accepted", "transferring"]) {
                for r in rows {
                    if r.outgoing {
                        let _ = self.file_state(&r.id, "accepted", "");
                    } else {
                        self.xfer.wanted.insert(r.id.clone(), r.peer.clone());
                        let _ = self.file_state(&r.id, "accepted", "");
                    }
                }
            }
        }
        let late: Vec<String> = self
            .xfer
            .progress
            .iter()
            .filter(|(_, p)| p.dirty && p.emitted.is_none_or(|t| t.elapsed() >= PROGRESS_EVERY))
            .map(|(id, _)| id.clone())
            .collect();
        for id in late {
            let bytes = self.xfer.progress[&id].bytes;
            self.file_progress(&id, bytes, false);
        }
        let stalled: Vec<String> = self
            .xfer
            .wanted
            .iter()
            .filter(|(id, d)| {
                self.xfer.incoming.contains_key(*id)
                    && self.peers.conns.get(*d).is_some_and(|c| c.msg_open)
                    && self.xfer.last_chunk.get(*id).is_none_or(|t| t.elapsed() > STALL)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stalled {
            let n = {
                let n = self.xfer.stalls.entry(id.clone()).or_insert(0);
                *n += 1;
                *n
            };
            // Просили дважды, а кусков нет: соединение, видимо, только числится открытым (телефон сменил
            // сеть, приложение засыпало). Закрываем — откроется новое, и попросим снова.
            if n >= STALL_RECONNECT
                && let Some(dev) = self.xfer.wanted.get(&id).cloned()
                && !self.xfer_active_with(&dev)
            {
                tracing_log(&format!("файл {id}: с {dev} ничего не приходит — открываю соединение заново"));
                self.xfer.stalls.remove(&id);
                self.close_conn(&dev, "stalled").await;
                continue;
            }
            tracing_log(&format!("файл {id}: нет данных {} с — прошу продолжить", STALL.as_secs()));
            if let Err(e) = self.file_request(&id).await {
                tracing_log(&format!("файл {id}: {e}"));
            }
        }
        self.saved_tick().await;
    }
}
