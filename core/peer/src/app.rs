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
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::host::{ConnReport, Host};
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
    pub seconds: f64,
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
    pub approve_qr: Option<PathBuf>,
    pub approve_code: Option<PathBuf>,
    pub stop_file: Option<PathBuf>,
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
        self.h.shutdown();
        tokio::time::sleep(Duration::from_millis(500)).await;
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
    let mut tracks: HashMap<String, Track> = HashMap::new();
    let mut link_id: Option<String> = None;
    let mut link_accepted = false;
    let mut done_at: Option<Instant> = None;
    let mut last_check = Instant::now() - Duration::from_secs(1);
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
                "closed" | "revoked" => log(format!("событие {}: {ev}", ev["e"])),
                _ => {}
            }
        }
        // Подтверждение нового устройства: QR-код от него — в файле, 2 цифры — в ответный файл.
        if let (Some(qr_file), Some(code_file), Some(id), false) =
            (&o.approve_qr, &o.approve_code, &link_id, link_accepted)
            && let Ok(qr) = std::fs::read_to_string(qr_file)
        {
            let r = c.req("link.accept", json!({"link_id": id, "code": qr.trim()})).await?;
            let code = r["check_code"].as_str().unwrap_or_default();
            write_atomic(code_file, code)?;
            log(format!("QR-код принят, проверочный код {code}"));
            link_accepted = true;
        }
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

        let finished = rep.messages_delivered >= o.send_messages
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

/// Итог привязки нового устройства.
#[derive(Default, Debug, serde::Serialize)]
pub struct LinkReport {
    pub ok: bool,
    pub error: Option<String>,
    pub linked: bool,
    pub contacts_synced: bool,
    pub history: u32,
    pub link_seconds: f64,
    pub history_seconds: f64,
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
    while Instant::now() < deadline {
        if !rep.contacts_synced {
            let cs = c.req("contacts.list", json!({})).await?;
            rep.contacts_synced = cs.as_array().is_some_and(|a| a.iter().any(|x| x["login"] == o.peer.as_str()));
        }
        if rep.contacts_synced {
            let msgs = c.req("messages.list", json!({"chat": o.peer, "limit": 500})).await?;
            rep.history = msgs.as_array().map(|a| a.len()).unwrap_or(0) as u32;
            if rep.history >= o.expect_history {
                rep.history_seconds = t0.elapsed().as_secs_f64();
                log(format!("история получена: {} сообщений за {:.1} с", rep.history, rep.history_seconds));
                // Даём подтвердить последнюю пачку.
                tokio::time::sleep(Duration::from_secs(2)).await;
                rep.ok = true;
                return Ok(());
            }
        }
        while c.next(Duration::from_millis(300)).await.is_some() {}
    }
    Err(format!("тайм-аут: контакты {}, история {} из {}", rep.contacts_synced, rep.history, o.expect_history))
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
