//! Сценарии тестового клиента поверх движка ядра: регистрация, обмен сообщениями и файлами,
//! добавление устройства, синхронизация своих устройств. Вся логика — в движке (тот же код, что в
//! приложениях); здесь — только запросы, ожидание событий и отчёт для CI.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use netlyro_core::engine::{self, Config, EngineHandle, KeySource, Output};
use netlyro_core::files::CHUNK_SIZE;
use netlyro_core::store::SAVED_CHAT as SAVED;
use netlyro_core::util::b64;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::host::{AudioReport, ConnReport, Host};
use crate::log;

/// Итог запуска (пишется в JSON для CI).
#[derive(Default, Debug, serde::Serialize)]
pub struct Report {
    pub role: String,
    pub ok: bool,
    pub error: Option<String>,
    pub connections: Vec<ConnReport>,
    pub messages_sent: u32,
    pub messages_delivered: u32,
    pub messages_received: u32,
    /// Свои сообщения, отправленные с другого своего устройства (пришли синхронизацией).
    pub own_from_other_device: u32,
    pub file: Option<FileReport>,
    pub approved_device: bool,
    /// Заметок в «Избранном» (записанных этим запуском, включая сохранённое из переписки).
    pub notes: u32,
    /// Отпечаток своей аватарки и аватарки собеседника (пустой — нет).
    pub avatar: String,
    pub peer_avatar: String,
    /// Файлов «Избранного» здесь (скачанных или своих), куда расшифрован последний и за сколько секунд от
    /// запуска он скачался.
    pub saved_files: u32,
    pub saved_export: String,
    pub saved_seconds: f64,
    /// Входящих файлов принято и проверено (`--expect-files-in`).
    pub files_in: u32,
    pub calls: Vec<CallReport>,
    pub seconds: f64,
}

/// Звонок (по событию `call` с состоянием `ended`).
#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct CallReport {
    pub id: String,
    pub outgoing: bool,
    pub result: String,
    pub reason: Option<String>,
    /// От вызова (или ответа) до начала разговора.
    pub setup_ms: Option<u128>,
    /// Длительность разговора по движку.
    pub seconds: u64,
    pub relay: bool,
    /// Сколько соединений было у звонка (больше одного — восстанавливалось после разрыва).
    pub connections: u32,
    pub audio: AudioReport,
}

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct FileReport {
    pub name: String,
    pub size: u64,
    pub resumed_from_chunk: u64,
    pub bytes_this_run: u64,
    pub seconds: f64,
    pub mbit_s: f64,
    pub verified: bool,
    pub path: Option<String>,
}

/// Что делать в этом запуске.
#[derive(Default)]
pub struct Opts {
    pub peer: String,
    pub password: String,
    pub send_messages: u32,
    pub tag: String,
    pub expect_messages: u32,
    pub expect_tag: String,
    pub expect_own: u32,
    pub own_tag: String,
    pub send_file: Option<PathBuf>,
    pub expect_file: bool,
    /// Принимать все входящие файлы и дождаться стольких проверенных (собеседник шлёт сам, например
    /// приложение в сквозной проверке).
    pub expect_files_in: u32,
    /// Записать столько заметок в «Избранное» (первую — изменить) и сохранить туда одно сообщение переписки.
    pub notes: u32,
    /// Положить этот файл в «Избранное» (через столько секунд после запуска — когда свои устройства уже
    /// на связи).
    pub saved_file: Option<PathBuf>,
    pub saved_delay: Duration,
    /// Дождаться стольких файлов «Избранного» здесь и расшифровать последний.
    pub expect_saved_files: u32,
    /// Поставить себе аватарку из этого файла.
    pub avatar: Option<PathBuf>,
    /// Дождаться аватарки собеседника.
    pub expect_peer_avatar: bool,
    pub approve_qr: Option<PathBuf>,
    pub approve_code: Option<PathBuf>,
    pub stop_file: Option<PathBuf>,
    /// Позвонить собеседнику и говорить столько секунд (0 — не звонить).
    pub call_seconds: u64,
    /// Входящие: ответить, отклонить или только «звонить» (ответит другое своё устройство).
    pub answer_calls: bool,
    pub decline_calls: bool,
    /// Сколько звонков должно завершиться и с каким итогом (`answered`, `declined`, `elsewhere`…).
    pub expect_calls: u32,
    pub expect_call_result: String,
    pub timeout: Duration,
}

struct Out(mpsc::UnboundedSender<Value>);

impl Output for Out {
    fn emit(&self, v: Value) {
        let _ = self.0.send(v);
    }
}

/// Движок с хозяином WebRTC и очередью событий.
pub struct Client {
    pub h: EngineHandle,
    pub host: Arc<Host>,
    rx: mpsc::UnboundedReceiver<Value>,
    /// События, пришедшие, пока ждали другого.
    early: VecDeque<Value>,
}

impl Client {
    pub fn start(
        data: &Path,
        download: &Path,
        password: &str,
        name: &str,
        bind: IpAddr,
        relay_only: bool,
    ) -> Result<Self, String> {
        let host = Host::new(bind);
        let (tx, rx) = mpsc::unbounded_channel();
        let cfg = Config {
            data_dir: data.to_owned(),
            download_dir: download.to_owned(),
            device_name: name.to_owned(),
            platform: "linux".into(),
            key: KeySource::Passphrase(Zeroizing::new(password.to_owned())),
            relay_only,
        };
        let h = engine::start(cfg, host.clone(), Arc::new(Out(tx))).map_err(|e| e.to_string())?;
        host.attach(h.clone());
        Ok(Self { h, host, rx, early: VecDeque::new() })
    }

    pub async fn req(&self, op: &str, body: Value) -> Result<Value, String> {
        self.h.request(op, body).await.map_err(|e| format!("{op}: {e}"))
    }

    /// Следующее событие движка (или `None` по истечении времени).
    async fn next(&mut self, d: Duration) -> Option<Value> {
        if let Some(v) = self.early.pop_front() {
            return Some(v);
        }
        tokio::time::timeout(d, self.rx.recv()).await.ok().flatten()
    }

    /// Дождаться связи с сервером (при недействительном сеансе — вход заново по паролю).
    pub async fn wait_connected(&mut self, password: &str, limit: Duration) -> Result<(), String> {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let st = self.req("state", json!({})).await?;
            if st["account"].is_null() {
                return Err("на этом устройстве нет аккаунта".into());
            }
            if st["connected"] == true {
                return Ok(());
            }
            if st["need_password"] == true {
                log("сеанс недействителен — вход по паролю");
                self.req("account.relogin", json!({"password": password})).await?;
            }
            // События не теряем — они понадобятся потом (например, запрос на привязку устройства).
            if let Ok(Some(v)) = tokio::time::timeout(Duration::from_millis(200), self.rx.recv()).await {
                self.early.push_back(v);
            }
        }
        Err("нет связи с сервером".into())
    }

    pub async fn stop(self) -> Vec<ConnReport> {
        self.host.refresh_pairs().await;
        let reports = self.host.reports();
        let h = self.h.clone();
        let _ = tokio::task::spawn_blocking(move || h.shutdown_wait(Duration::from_secs(5))).await;
        self.host.close_all().await;
        reports
    }
}

/// Ход передачи файла по событиям `file.progress`.
#[derive(Default)]
struct Track {
    initial: Option<u64>,
    base: Option<(u64, Instant)>,
    done_at: Option<Instant>,
}

fn write_atomic(p: &Path, s: &str) -> Result<(), String> {
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, s).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())
}

fn role(o: &Opts) -> String {
    let send = o.send_file.is_some() || o.send_messages > 0;
    let recv = o.expect_file || o.expect_messages > 0 || o.expect_own > 0;
    let mut r = match (send, recv) {
        (true, true) => "отправитель и получатель",
        (true, false) => "отправитель",
        (false, true) => "получатель",
        _ => "наблюдатель",
    }
    .to_owned();
    if o.approve_qr.is_some() {
        r.push_str(", подтверждает новое устройство");
    }
    r
}

/// Отметки о созданной работе — чтобы после перезапуска не отправить то же самое снова.
fn work_marks(data: &Path) -> HashMap<String, bool> {
    std::fs::read(data.join("work.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_marks(data: &Path, m: &HashMap<String, bool>) -> Result<(), String> {
    std::fs::write(data.join("work.json"), serde_json::to_vec(m).unwrap_or_default()).map_err(|e| e.to_string())
}

/// «Избранное»: заметки (первая — с правкой) и одно сообщение переписки, сохранённое туда.
async fn notes(c: &Client, o: &Opts, rep: &mut Report) -> Result<(), String> {
    let mut first = String::new();
    for i in 1..=o.notes {
        let m = c.req("messages.send", json!({"chat": SAVED, "text": format!("заметка {i}")})).await?;
        if m["status"] != "delivered" || m["chat"] != SAVED {
            return Err(format!("заметка не сохранилась как надо: {m}"));
        }
        if i == 1 {
            first = m["id"].as_str().unwrap_or_default().to_owned();
        }
        rep.notes += 1;
    }
    c.req("messages.edit", json!({"id": first, "text": "заметка 1 (изменена)"})).await?;
    // Из переписки — первое текстовое сообщение, если оно есть.
    let msgs = c.req("messages.list", json!({"chat": o.peer, "limit": 50})).await?;
    if let Some(id) = msgs.as_array().into_iter().flatten().find(|m| m["kind"] == "text").and_then(|m| m["id"].as_str())
    {
        let m = c.req("messages.save", json!({"id": id})).await?;
        if m["chat"] != SAVED {
            return Err(format!("сохранённое не попало в Избранное: {m}"));
        }
        rep.notes += 1;
    }
    let chats = c.req("chats.list", json!({})).await?;
    if chats[0]["saved"] != true {
        return Err(format!("Избранное не первое в списке чатов: {}", chats[0]));
    }
    log(format!("в Избранном заметок: {}", rep.notes));
    Ok(())
}

/// Обычный запуск: связь, контакт, работа, ожидание результата.
pub async fn run(mut c: Client, data: &Path, o: Opts) -> Report {
    let started = Instant::now();
    let mut rep = Report { role: role(&o), ..Default::default() };
    let r = run_inner(&mut c, data, &o, &mut rep, started).await;
    if let Err(e) = r {
        log(format!("ошибка: {e}"));
        rep.error = Some(e);
        rep.ok = false;
    }
    rep.connections = c.stop().await;
    rep.seconds = started.elapsed().as_secs_f64();
    rep
}

async fn run_inner(c: &mut Client, data: &Path, o: &Opts, rep: &mut Report, started: Instant) -> Result<(), String> {
    c.wait_connected(&o.password, Duration::from_secs(120)).await?;
    log("связь с сервером есть");
    c.req("contacts.add", json!({"login": o.peer})).await?;

    let mut marks = work_marks(data);
    let key = format!("messages:{}", o.tag);
    if o.send_messages > 0 && !marks.get(&key).copied().unwrap_or(false) {
        for i in 1..=o.send_messages {
            c.req("messages.send", json!({"chat": o.peer, "text": format!("{} {i}", o.tag)})).await?;
        }
        marks.insert(key, true);
        save_marks(data, &marks)?;
        log(format!("поставлено в очередь сообщений: {}", o.send_messages));
    }
    if o.notes > 0 && !marks.get("notes").copied().unwrap_or(false) {
        notes(c, o, rep).await?;
        marks.insert("notes".into(), true);
        save_marks(data, &marks)?;
    }
    if let Some(p) = &o.avatar
        && !marks.get("avatar").copied().unwrap_or(false)
    {
        let img = std::fs::read(p).map_err(|e| format!("аватарка {}: {e}", p.display()))?;
        c.req("profile.avatar", json!({"data": b64(img)})).await?;
        marks.insert("avatar".into(), true);
        save_marks(data, &marks)?;
        log("аватарка поставлена");
    }
    let st = c.req("state", json!({})).await?;
    rep.avatar = st["account"]["avatar"].as_str().unwrap_or_default().to_owned();
    if let Some(p) = &o.saved_file {
        let key = format!("saved:{}", p.display());
        if !marks.get(&key).copied().unwrap_or(false) {
            if !o.saved_delay.is_zero() {
                log(format!("через {} с кладу файл в Избранное", o.saved_delay.as_secs()));
                tokio::time::sleep(o.saved_delay).await;
            }
            c.req("files.send", json!({"chat": SAVED, "path": p.display().to_string()})).await?;
            marks.insert(key, true);
            save_marks(data, &marks)?;
            log(format!("файл {} кладётся в Избранное", p.display()));
        }
    }
    if let Some(p) = &o.send_file {
        let key = format!("file:{}", p.display());
        if !marks.get(&key).copied().unwrap_or(false) {
            c.req("files.send", json!({"chat": o.peer, "path": p.display().to_string()})).await?;
            marks.insert(key, true);
            save_marks(data, &marks)?;
            log(format!("файл {} готовится к отправке", p.display()));
        }
    }

    let deadline = started + o.timeout;
    let mut calls = CallState::default();
    let mut tracks: HashMap<String, Track> = HashMap::new();
    let mut link_id: Option<String> = None;
    let mut link_accepted = false;
    let mut done_at: Option<Instant> = None;
    let mut last_check = Instant::now() - Duration::from_secs(1);
    let mut export_asked = false;
    let mut accepted: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        if Instant::now() > deadline {
            return Err("тайм-аут".into());
        }
        if let Some(ev) = c.next(Duration::from_millis(200)).await {
            match ev["e"].as_str().unwrap_or_default() {
                "file.progress" => {
                    let id = ev["id"].as_str().unwrap_or_default().to_owned();
                    let bytes = ev["bytes"].as_u64().unwrap_or(0);
                    let t = tracks.entry(id).or_default();
                    if t.initial.is_none() {
                        t.initial = Some(bytes);
                    } else if t.base.is_none() && bytes > t.initial.unwrap_or(0) {
                        t.base = Some((bytes, Instant::now()));
                    }
                }
                "message" => {
                    let f = &ev["msg"]["file"];
                    if f["state"] == "done"
                        && let Some(id) = f["id"].as_str()
                    {
                        tracks.entry(id.to_owned()).or_default().done_at.get_or_insert_with(Instant::now);
                    }
                }
                "auth.required" => {
                    c.req("account.relogin", json!({"password": o.password})).await?;
                }
                "link.request" => {
                    link_id = ev["link_id"].as_str().map(str::to_owned);
                    log(format!("запрос на добавление устройства {}", ev["name"]));
                }
                "link.confirm" => {
                    let id = ev["link_id"].as_str().unwrap_or_default().to_owned();
                    log(format!("новое устройство подтвердило код — добавляю {}", ev["name"]));
                    c.req("link.approve", json!({"link_id": id})).await?;
                }
                "link.done" => {
                    log("устройство добавлено");
                    rep.approved_device = true;
                }
                "link.error" => return Err(format!("привязка: {}", ev["message"])),
                "file.exported" => rep.saved_export = ev["path"].as_str().unwrap_or_default().to_owned(),
                "file.error" if ev["id"].is_string() => return Err(format!("файл Избранного: {}", ev["message"])),
                "call" => calls.on_event(c, o, rep, &ev["call"]).await?,
                "closed" | "revoked" => log(format!("событие {}: {ev}", ev["e"])),
                _ => {}
            }
        }
        // Подтверждение нового устройства: QR-код от него — в файле, 2 цифры — в ответный файл.
        if let (Some(qr_file), Some(code_file), Some(id), false) =
            (&o.approve_qr, &o.approve_code, &link_id, link_accepted)
            && let Ok(qr) = std::fs::read_to_string(qr_file)
        {
            // Сразу после обрыва связи с сервером (его устраивает испытание) движок ещё переподключается.
            match c.req("link.accept", json!({"link_id": id, "code": qr.trim()})).await {
                Ok(r) => {
                    let code = r["check_code"].as_str().unwrap_or_default();
                    write_atomic(code_file, code)?;
                    log(format!("QR-код принят, проверочный код {code}"));
                    link_accepted = true;
                }
                Err(e) => {
                    log(format!("QR-код пока не принят: {e} — повторю"));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
        calls.tick(c, o).await;
        if last_check.elapsed() < Duration::from_millis(500) {
            continue;
        }
        last_check = Instant::now();

        let msgs = c.req("messages.list", json!({"chat": o.peer, "limit": 500})).await?;
        let msgs = msgs.as_array().cloned().unwrap_or_default();
        let text = |m: &Value| m["text"].as_str().unwrap_or_default().to_owned();
        let tagged = |m: &Value, tag: &str| m["kind"] == "text" && text(m).starts_with(tag);
        rep.messages_sent = msgs.iter().filter(|m| m["outgoing"] == true && tagged(m, &o.tag)).count() as u32;
        rep.messages_delivered = msgs
            .iter()
            .filter(|m| {
                m["outgoing"] == true && tagged(m, &o.tag) && matches!(m["status"].as_str(), Some("delivered" | "read"))
            })
            .count() as u32;
        rep.messages_received =
            msgs.iter().filter(|m| m["outgoing"] == false && tagged(m, &o.expect_tag)).count() as u32;
        rep.own_from_other_device = if o.own_tag.is_empty() {
            0
        } else {
            msgs.iter().filter(|m| m["outgoing"] == true && tagged(m, &o.own_tag)).count() as u32
        };

        // Все входящие файлы (их шлёт собеседник сам): принять и дождаться проверки.
        if o.expect_files_in > 0 {
            let incoming = msgs.iter().filter(|m| m["kind"] == "file" && m["outgoing"] == false);
            let mut done = 0;
            for m in incoming {
                let f = &m["file"];
                let id = f["id"].as_str().unwrap_or_default().to_owned();
                match f["state"].as_str().unwrap_or_default() {
                    "offered" if accepted.insert(id.clone()) => {
                        log(format!("принимаю входящий файл {} ({} байт)", f["name"], f["size"]));
                        c.req("files.accept", json!({"id": id})).await?;
                    }
                    "done" => done += 1,
                    s @ ("failed" | "cancelled") => {
                        return Err(format!("входящий файл {}: {s} {}", f["name"], f["error"]));
                    }
                    _ => {}
                }
            }
            if done > rep.files_in {
                log(format!("входящих файлов принято и проверено: {done}"));
            }
            rep.files_in = done;
        }

        // Файлы: входящий — принять; отчёт — по последнему нужному.
        let mut file_ok = true;
        let want_out = o.send_file.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned());
        let relevant = msgs.iter().rev().find(|m| {
            m["kind"] == "file"
                && if m["outgoing"] == true {
                    want_out.as_deref().is_some_and(|n| m["file"]["name"] == n)
                } else {
                    o.expect_file
                }
        });
        if o.send_file.is_some() || o.expect_file {
            file_ok = false;
            if let Some(m) = relevant {
                let f = &m["file"];
                let id = f["id"].as_str().unwrap_or_default().to_owned();
                let state = f["state"].as_str().unwrap_or_default();
                if m["outgoing"] == false && state == "offered" {
                    log(format!("принимаю файл {} ({} байт)", f["name"], f["size"]));
                    c.req("files.accept", json!({"id": id})).await?;
                }
                if matches!(state, "failed" | "cancelled" | "rejected") {
                    return Err(format!("файл: {state} {}", f["error"]));
                }
                let t = tracks.entry(id).or_default();
                if state == "done" {
                    t.done_at.get_or_insert_with(Instant::now);
                }
                let size = f["size"].as_u64().unwrap_or(0);
                let initial = if m["outgoing"] == true { 0 } else { t.initial.unwrap_or(0) };
                let (base, since) = t.base.unwrap_or((initial, Instant::now()));
                let secs = t.done_at.map(|d| d.duration_since(since).as_secs_f64()).unwrap_or(0.0);
                rep.file = Some(FileReport {
                    name: f["name"].as_str().unwrap_or_default().to_owned(),
                    size,
                    resumed_from_chunk: initial / CHUNK_SIZE as u64,
                    bytes_this_run: size.saturating_sub(initial),
                    seconds: secs,
                    mbit_s: if secs > 0.0 { size.saturating_sub(base) as f64 * 8.0 / 1e6 / secs } else { 0.0 },
                    verified: state == "done",
                    path: f["path"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
                });
                file_ok = state == "done";
            }
        }

        if o.expect_peer_avatar && rep.peer_avatar.is_empty() {
            let cs = c.req("contacts.list", json!({})).await?;
            rep.peer_avatar = cs
                .as_array()
                .into_iter()
                .flatten()
                .find(|x| x["login"] == o.peer.as_str())
                .and_then(|x| x["avatar"].as_str())
                .unwrap_or_default()
                .to_owned();
            if !rep.peer_avatar.is_empty() {
                log(format!("аватарка {} получена", o.peer));
            }
        }

        // Файлы «Избранного»: скачались со своего устройства сами; последний — расшифровать и сверить.
        if o.expect_saved_files > 0 && rep.saved_export.is_empty() {
            let notes = c.req("messages.list", json!({"chat": SAVED, "limit": 500})).await?;
            let done: Vec<(i64, String)> = notes
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["kind"] == "file" && m["file"]["state"] == "done")
                .filter_map(|m| Some((m["ts"].as_i64().unwrap_or(0), m["file"]["id"].as_str()?.to_owned())))
                .collect();
            rep.saved_files = done.len() as u32;
            if rep.saved_files >= o.expect_saved_files
                && !export_asked
                && let Some((_, id)) = done.iter().max()
            {
                rep.saved_seconds = started.elapsed().as_secs_f64();
                log(format!("файлов Избранного здесь: {}, расшифровываю последний", rep.saved_files));
                c.req("files.export", json!({"id": id, "purpose": "save"})).await?;
                export_asked = true;
            }
        }
        let saved_ok = o.expect_saved_files == 0 || !rep.saved_export.is_empty();

        let calls_ok =
            rep.calls.iter().filter(|r| o.expect_call_result.is_empty() || r.result == o.expect_call_result).count()
                as u32
                >= o.expect_calls;
        let finished = calls_ok
            && saved_ok
            && rep.files_in >= o.expect_files_in
            && (!o.expect_peer_avatar || !rep.peer_avatar.is_empty())
            && rep.messages_delivered >= o.send_messages
            && rep.messages_received >= o.expect_messages
            && rep.own_from_other_device >= o.expect_own
            && file_ok
            && (o.approve_qr.is_none() || rep.approved_device)
            && o.stop_file.as_ref().is_none_or(|f| f.exists());
        if finished {
            // Даём собеседнику получить последние подтверждения.
            let at = *done_at.get_or_insert_with(Instant::now);
            if at.elapsed() > Duration::from_secs(3) {
                rep.ok = true;
                return Ok(());
            }
        }
    }
}

/// Звонки в сценарии тестового клиента.
#[derive(Default)]
struct CallState {
    started: bool,
    last_try: Option<Instant>,
    /// Когда начали вызов или ответили — для времени установления.
    t0: Option<Instant>,
    active_at: Option<Instant>,
    id: String,
    hung_up: bool,
    conns: Vec<String>,
}

impl CallState {
    async fn on_event(&mut self, c: &Client, o: &Opts, rep: &mut Report, v: &Value) -> Result<(), String> {
        let id = v["id"].as_str().unwrap_or_default().to_owned();
        if let Some(conn) = v["conn"].as_str()
            && !self.conns.iter().any(|x| x == conn)
        {
            self.conns.push(conn.to_owned());
        }
        match v["state"].as_str().unwrap_or_default() {
            "incoming" => {
                log(format!("входящий звонок {id} от {}", v["peer"]));
                self.conns.clear();
                if o.answer_calls {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    self.t0 = Some(Instant::now());
                    c.req("call.accept", json!({"id": id})).await?;
                    log("ответил");
                } else if o.decline_calls {
                    c.req("call.reject", json!({"id": id})).await?;
                    log("отклонил");
                }
            }
            "active" => {
                if self.active_at.is_none() {
                    self.active_at = Some(Instant::now());
                    self.id = id;
                    log(format!("разговор начался, через сервер: {}", v["relay"]));
                }
            }
            "ended" => {
                let setup_ms = match (self.t0, self.active_at) {
                    (Some(t0), Some(a)) => Some(a.duration_since(t0).as_millis()),
                    _ => None,
                };
                let mut audio = AudioReport::default();
                for conn in &self.conns {
                    if let Some(a) = c.host.audio_report(conn) {
                        audio.tx_packets += a.tx_packets;
                        audio.rx_packets += a.rx_packets;
                        audio.rx_bytes += a.rx_bytes;
                    }
                }
                let r = CallReport {
                    id,
                    outgoing: v["outgoing"] == true,
                    result: v["result"].as_str().unwrap_or_default().to_owned(),
                    reason: v["reason"].as_str().map(str::to_owned),
                    setup_ms,
                    seconds: v["seconds"].as_u64().unwrap_or(0),
                    relay: v["relay"] == true,
                    connections: self.conns.len() as u32,
                    audio,
                };
                log(format!(
                    "звонок завершён: {} ({:?}), {} с, соединений {}, звук: отправлено {} пакетов, получено {} ({} байт)",
                    r.result,
                    r.reason,
                    r.seconds,
                    r.connections,
                    r.audio.tx_packets,
                    r.audio.rx_packets,
                    r.audio.rx_bytes
                ));
                rep.calls.push(r);
                self.active_at = None;
                self.t0 = None;
                self.conns.clear();
            }
            _ => {}
        }
        Ok(())
    }

    /// Начать вызов (когда собеседник в сети) и положить трубку через заданное время.
    async fn tick(&mut self, c: &Client, o: &Opts) {
        if o.call_seconds > 0 && !self.started && self.last_try.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            self.last_try = Some(Instant::now());
            match c.req("call.start", json!({"chat": o.peer})).await {
                Ok(v) => {
                    self.started = true;
                    self.t0 = Some(Instant::now());
                    self.conns.clear();
                    log(format!("звоню {}: {}", o.peer, v["id"]));
                }
                Err(e) => log(format!("позвонить пока нельзя: {e}")),
            }
        }
        if o.call_seconds > 0
            && !self.hung_up
            && self.active_at.is_some_and(|t| t.elapsed() > Duration::from_secs(o.call_seconds))
        {
            self.hung_up = true;
            log("кладу трубку");
            if let Err(e) = c.req("call.hangup", json!({"id": self.id})).await {
                log(format!("call.hangup: {e}"));
            }
        }
    }
}

/// Итог привязки нового устройства.
#[derive(Default, Debug, serde::Serialize)]
pub struct LinkReport {
    pub ok: bool,
    pub error: Option<String>,
    pub linked: bool,
    pub contacts_synced: bool,
    pub history: u32,
    /// Заметок «Избранного», пришедших от своего устройства, и есть ли среди них изменённая.
    pub notes: u32,
    pub notes_edited: bool,
    /// Файлов «Избранного», скачанных со своего устройства, и куда расшифрован первый.
    pub saved_files: u32,
    pub saved_export: String,
    /// Отпечаток своей аватарки, пришедшей от своего устройства.
    pub own_avatar: String,
    pub link_seconds: f64,
    pub history_seconds: f64,
    /// Сколько раз во время привязки связь с сервером обрывалась и восстанавливалась.
    pub link_reconnects: u32,
    pub connections: Vec<ConnReport>,
}

pub struct LinkOpts {
    pub server: String,
    pub fp: String,
    pub login: String,
    pub password: String,
    pub name: String,
    pub qr_file: PathBuf,
    pub code_file: PathBuf,
    pub peer: String,
    pub expect_history: u32,
    /// Сколько заметок «Избранного» должно прийти (одна из них — изменённая).
    pub expect_notes: u32,
    /// Сколько файлов «Избранного» должно скачаться со своего устройства (первый — расшифровать в загрузки).
    pub expect_saved_files: u32,
    /// Дождаться своей аватарки от своего устройства.
    pub expect_own_avatar: bool,
    pub timeout: Duration,
}

/// Новое устройство: запрос, QR-код в файл, код из файла, ключи аккаунта, затем история.
pub async fn link(mut c: Client, o: LinkOpts) -> LinkReport {
    let started = Instant::now();
    let mut rep = LinkReport::default();
    if let Err(e) = link_inner(&mut c, &o, &mut rep, started).await {
        log(format!("ошибка: {e}"));
        rep.error = Some(e);
    }
    rep.connections = c.stop().await;
    rep
}

async fn link_inner(c: &mut Client, o: &LinkOpts, rep: &mut LinkReport, started: Instant) -> Result<(), String> {
    let deadline = started + o.timeout;
    let r = c
        .req(
            "link.start",
            json!({"server": o.server, "fp": o.fp, "login": o.login, "password": o.password, "device_name": o.name}),
        )
        .await?;
    write_atomic(&o.qr_file, r["qr"].as_str().unwrap_or_default())?;
    log(format!("QR-код записан, ручной код {}", r["code"]));
    let mut code_sent = false;
    let mut need_code = false;
    while !rep.linked {
        if Instant::now() > deadline {
            return Err("тайм-аут привязки".into());
        }
        if let Some(ev) = c.next(Duration::from_millis(200)).await {
            match ev["e"].as_str().unwrap_or_default() {
                "link.need_code" => need_code = true,
                "link.done" => rep.linked = true,
                "link.net" if ev["online"] == false => log("связь с сервером прервалась — движок переподключается"),
                "link.net" => {
                    rep.link_reconnects += 1;
                    log("снова на связи с сервером, привязка продолжается");
                }
                "link.error" | "link.rejected" => return Err(format!("привязка: {}", ev["message"])),
                _ => {}
            }
        }
        if need_code
            && !code_sent
            && let Ok(code) = std::fs::read_to_string(&o.code_file)
        {
            log(format!("ввожу проверочный код {}", code.trim()));
            c.req("link.code", json!({"code": code.trim()})).await?;
            code_sent = true;
        }
    }
    rep.link_seconds = started.elapsed().as_secs_f64();
    log(format!("устройство привязано за {:.1} с", rep.link_seconds));
    c.wait_connected(&o.password, Duration::from_secs(60)).await?;

    // Контакты — из зашифрованного состояния аккаунта на сервере; история — от своих устройств.
    let t0 = Instant::now();
    let mut export_asked = false;
    while Instant::now() < deadline {
        if !rep.contacts_synced {
            let cs = c.req("contacts.list", json!({})).await?;
            rep.contacts_synced = cs.as_array().is_some_and(|a| a.iter().any(|x| x["login"] == o.peer.as_str()));
        }
        if rep.contacts_synced {
            let msgs = c.req("messages.list", json!({"chat": o.peer, "limit": 500})).await?;
            rep.history = msgs.as_array().map(|a| a.len()).unwrap_or(0) as u32;
            let notes = c.req("messages.list", json!({"chat": SAVED, "limit": 500})).await?;
            let notes = notes.as_array().cloned().unwrap_or_default();
            rep.notes = notes.len() as u32;
            rep.notes_edited = notes.iter().any(|m| m["edited"] == true && m["text"] == "заметка 1 (изменена)");
            let notes_ok = o.expect_notes == 0 || (rep.notes >= o.expect_notes && rep.notes_edited);
            // Файлы «Избранного»: скачались со своего устройства сами (автоскачивание включено сразу).
            let done: Vec<String> = notes
                .iter()
                .filter(|m| m["kind"] == "file" && m["file"]["state"] == "done")
                .filter_map(|m| m["file"]["id"].as_str().map(str::to_owned))
                .collect();
            rep.saved_files = done.len() as u32;
            if o.expect_saved_files > 0 && rep.saved_files >= o.expect_saved_files && !export_asked {
                log(format!("файлов Избранного скачано: {}, расшифровываю первый", rep.saved_files));
                c.req("files.export", json!({"id": done[0], "purpose": "save"})).await?;
                export_asked = true;
            }
            let saved_ok = o.expect_saved_files == 0 || !rep.saved_export.is_empty();
            if o.expect_own_avatar && rep.own_avatar.is_empty() {
                let st = c.req("state", json!({})).await?;
                rep.own_avatar = st["account"]["avatar"].as_str().unwrap_or_default().to_owned();
            }
            let avatar_ok = !o.expect_own_avatar || !rep.own_avatar.is_empty();
            if rep.history >= o.expect_history && notes_ok && saved_ok && avatar_ok {
                rep.history_seconds = t0.elapsed().as_secs_f64();
                log(format!("история получена: {} сообщений за {:.1} с", rep.history, rep.history_seconds));
                // Даём подтвердить последнюю пачку.
                tokio::time::sleep(Duration::from_secs(2)).await;
                rep.ok = true;
                return Ok(());
            }
        }
        while let Some(ev) = c.next(Duration::from_millis(300)).await {
            match ev["e"].as_str().unwrap_or_default() {
                "file.exported" => rep.saved_export = ev["path"].as_str().unwrap_or_default().to_owned(),
                "file.error" => return Err(format!("файл Избранного: {}", ev["message"])),
                _ => {}
            }
        }
    }
    Err(format!(
        "тайм-аут: контакты {}, история {} из {}, заметки {} из {} (изменённая: {}), файлов Избранного {} из {}, \
         своя аватарка: {}",
        rep.contacts_synced,
        rep.history,
        o.expect_history,
        rep.notes,
        o.expect_notes,
        rep.notes_edited,
        rep.saved_files,
        o.expect_saved_files,
        if rep.own_avatar.is_empty() { "нет" } else { "есть" }
    ))
}

/// Регистрация аккаунта с этим устройством.
pub async fn register(
    c: Client,
    server: &str,
    fp: &str,
    login: &str,
    password: &str,
    name: &str,
) -> Result<(), String> {
    let st = c
        .req(
            "account.create",
            json!({"server": server, "fp": fp, "login": login, "password": password, "device_name": name}),
        )
        .await?;
    println!(
        "зарегистрирован {} ({}), устройство {}",
        st["account"]["login"], st["account"]["user_id"], st["account"]["device_id"]
    );
    c.stop().await;
    Ok(())
}
