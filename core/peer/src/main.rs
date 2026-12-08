//! netlyro-peer — тестовый клиент без интерфейса на движке ядра (тот же код, что в приложениях;
//! WebRTC — webrtc-rs вместо libwebrtc).
//!
//! Нужен, чтобы в CI проверить настоящую связку: сервер-координатор, Olm, сигнализацию, WebRTC
//! напрямую и через TURN, передачу файла 1 ГБ с продолжением после обрыва, добавление устройства
//! и синхронизацию своих устройств.
//!
//! ```text
//! netlyro-peer register --server HOST:PORT [--fp ОТПЕЧАТОК] --data КАТАЛОГ --login ЛОГИН --password ПАРОЛЬ [--name ИМЯ]
//! netlyro-peer run --server HOST:PORT --data КАТАЛОГ --password ПАРОЛЬ --peer ЛОГИН [--download КАТАЛОГ]
//!     [--send-messages N [--tag МЕТКА]] [--expect-messages N [--expect-tag МЕТКА]]
//!     [--expect-own N --own-tag МЕТКА] [--send-file ПУТЬ] [--expect-file] [--expect-files-in N] [--notes N]
//!     [--saved-file ПУТЬ [--saved-delay СЕКУНДЫ]] [--expect-saved-files N] [--avatar ФАЙЛ] [--expect-peer-avatar]
//!     [--approve-qr ФАЙЛ --approve-code ФАЙЛ] [--stop-file ФАЙЛ]
//!     [--call СЕКУНДЫ] [--answer-calls | --decline-calls] [--expect-calls N [--expect-call-result ИТОГ]]
//!     [--bind IP] [--relay-only] [--timeout СЕКУНДЫ] [--report ФАЙЛ.json]
//! netlyro-peer link --server HOST:PORT [--fp ОТПЕЧАТОК] --data КАТАЛОГ --login ЛОГИН --password ПАРОЛЬ
//!     --qr-file ФАЙЛ --code-file ФАЙЛ --peer ЛОГИН [--expect-history N] [--expect-notes N]
//!     [--expect-saved-files N] [--expect-own-avatar] [--report ФАЙЛ.json]
//! ```

mod app;
mod host;

use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::time::Duration;

use netlyro_core::client::Server;
use netlyro_core::util::now_ms;

use crate::app::{Client, LinkOpts, Opts};

/// Журнал в stderr с временем.
pub fn log(s: impl AsRef<str>) {
    let ms = now_ms();
    let t = format!("{:02}:{:02}:{:02}.{:03}", (ms / 3_600_000) % 24, (ms / 60_000) % 60, (ms / 1000) % 60, ms % 1000);
    eprintln!("[{t}] {}", s.as_ref());
}

struct Args {
    cmd: String,
    kv: HashMap<String, String>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut it = std::env::args().skip(1);
        let cmd = it.next().ok_or("нет команды (register, run или link)")?;
        let mut kv = HashMap::new();
        let rest: Vec<String> = it.collect();
        let mut i = 0;
        while i < rest.len() {
            let k = rest[i].strip_prefix("--").ok_or_else(|| format!("непонятный параметр {}", rest[i]))?;
            if i + 1 < rest.len() && !rest[i + 1].starts_with("--") {
                kv.insert(k.to_owned(), rest[i + 1].clone());
                i += 2;
            } else {
                kv.insert(k.to_owned(), "1".to_owned());
                i += 1;
            }
        }
        Ok(Self { cmd, kv })
    }

    fn get(&self, k: &str) -> Option<&str> {
        self.kv.get(k).map(String::as_str)
    }

    fn need(&self, k: &str) -> Result<&str, String> {
        self.get(k).ok_or_else(|| format!("не задан --{k}"))
    }

    fn num(&self, k: &str, def: u64) -> Result<u64, String> {
        self.get(k).map(|v| v.parse().map_err(|_| format!("--{k}: нужно число"))).unwrap_or(Ok(def))
    }

    fn path(&self, k: &str) -> Option<PathBuf> {
        self.get(k).map(PathBuf::from)
    }
}

/// Локальный адрес, через который идёт трафик к серверу (сам UDP-пакет не отправляется).
fn local_ip_towards(host: &str) -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect((host, 3478)).ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

fn write_report(a: &Args, json: &str) -> Result<(), String> {
    println!("{json}");
    if let Some(p) = a.get("report") {
        std::fs::write(p, json).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let code = match real_main().await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("ошибка: {e}");
            2
        }
    };
    std::process::exit(code);
}

async fn real_main() -> Result<i32, String> {
    let a = Args::parse()?;
    let server_addr = a.need("server")?.to_owned();
    let fp = a.get("fp").unwrap_or_default().to_owned();
    let server = Server::new(&server_addr, Some(fp.as_str()).filter(|f| !f.is_empty())).map_err(|e| e.to_string())?;
    let dir = PathBuf::from(a.need("data")?);
    let password = a.need("password")?.to_owned();
    let name = a.get("name").unwrap_or("Тестовый клиент").to_owned();
    let download = a.path("download").unwrap_or_else(|| dir.join("download"));
    let bind = match a.get("bind") {
        Some(b) => b.parse().map_err(|_| "--bind: нужен IP-адрес".to_owned())?,
        None => local_ip_towards(server.host()).ok_or("не найден локальный адрес")?,
    };
    let relay_only = a.get("relay-only").is_some();
    let timeout = Duration::from_secs(a.num("timeout", 600)?);
    let client = Client::start(&dir, &download, &password, &name, bind, relay_only)?;
    match a.cmd.as_str() {
        "register" => {
            app::register(client, &server_addr, &fp, a.need("login")?, &password, &name).await?;
            Ok(0)
        }
        "run" => {
            let o = Opts {
                peer: a.need("peer")?.to_owned(),
                password: password.clone(),
                send_messages: a.num("send-messages", 0)? as u32,
                tag: a.get("tag").unwrap_or("сообщение").to_owned(),
                expect_messages: a.num("expect-messages", 0)? as u32,
                expect_tag: a.get("expect-tag").unwrap_or_default().to_owned(),
                expect_own: a.num("expect-own", 0)? as u32,
                own_tag: a.get("own-tag").unwrap_or_default().to_owned(),
                send_file: a.path("send-file"),
                expect_file: a.get("expect-file").is_some(),
                expect_files_in: a.num("expect-files-in", 0)? as u32,
                notes: a.num("notes", 0)? as u32,
                saved_file: a.path("saved-file"),
                saved_delay: Duration::from_secs(a.num("saved-delay", 0)?),
                expect_saved_files: a.num("expect-saved-files", 0)? as u32,
                avatar: a.path("avatar"),
                expect_peer_avatar: a.get("expect-peer-avatar").is_some(),
                approve_qr: a.path("approve-qr"),
                approve_code: a.path("approve-code"),
                stop_file: a.path("stop-file"),
                call_seconds: a.num("call", 0)?,
                answer_calls: a.get("answer-calls").is_some(),
                decline_calls: a.get("decline-calls").is_some(),
                expect_calls: a.num("expect-calls", if a.get("call").is_some() { 1 } else { 0 })? as u32,
                expect_call_result: a.get("expect-call-result").unwrap_or_default().to_owned(),
                timeout,
            };
            let report = app::run(client, &dir, o).await;
            write_report(&a, &serde_json::to_string_pretty(&report).unwrap_or_default())?;
            Ok(if report.ok { 0 } else { 1 })
        }
        "link" => {
            let o = LinkOpts {
                server: server_addr.clone(),
                fp,
                login: a.need("login")?.to_owned(),
                password: password.clone(),
                name,
                qr_file: a.path("qr-file").ok_or("не задан --qr-file")?,
                code_file: a.path("code-file").ok_or("не задан --code-file")?,
                peer: a.need("peer")?.to_owned(),
                expect_history: a.num("expect-history", 0)? as u32,
                expect_notes: a.num("expect-notes", 0)? as u32,
                expect_saved_files: a.num("expect-saved-files", 0)? as u32,
                expect_own_avatar: a.get("expect-own-avatar").is_some(),
                timeout,
            };
            let report = app::link(client, o).await;
            write_report(&a, &serde_json::to_string_pretty(&report).unwrap_or_default())?;
            Ok(if report.ok { 0 } else { 1 })
        }
        other => Err(format!("неизвестная команда {other}")),
    }
}
