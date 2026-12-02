//! netlyro-peer — тестовый клиент без интерфейса.
//!
//! Нужен, чтобы в CI проверить настоящую связку: сервер-координатор, Olm, сигнализацию,
//! WebRTC напрямую и через TURN, передачу файла 1 ГБ и продолжение после обрыва.
//!
//! ```text
//! netlyro-peer register --server HOST:PORT [--fp ОТПЕЧАТОК] --data КАТАЛОГ --login ЛОГИН --password ПАРОЛЬ
//! netlyro-peer run --server HOST:PORT [--fp ОТПЕЧАТОК] --data КАТАЛОГ --password ПАРОЛЬ --peer ЛОГИН
//!     [--send-messages N] [--expect-messages N] [--send-file ПУТЬ] [--expect-file --download КАТАЛОГ]
//!     [--bind IP] [--relay-only] [--timeout СЕКУНДЫ] [--report ФАЙЛ.json]
//! ```

mod engine;
mod profile;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use netlyro_core::client::{DeviceInfo, Server};

use crate::engine::{Engine, Opts};
use crate::profile::Profile;

struct Args {
    cmd: String,
    kv: HashMap<String, String>,
}

impl Args {
    fn parse() -> Result<Self, String> {
        let mut it = std::env::args().skip(1);
        let cmd = it.next().ok_or("нет команды (register или run)")?;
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
    let server = Server::new(a.need("server")?, a.get("fp")).map_err(|e| e.to_string())?;
    let dir = PathBuf::from(a.need("data")?);
    let password = a.need("password")?.to_owned();
    match a.cmd.as_str() {
        "register" => {
            let login = a.need("login")?;
            let prof = Profile::create(&dir, &password, login).map_err(|e| e.to_string())?;
            let info = DeviceInfo::this_platform(a.get("name").unwrap_or("Тестовый клиент"));
            let s = server
                .register(login, &password, a.get("invite"), &prof.account, &prof.dev, &info)
                .await
                .map_err(|e| e.to_string())?;
            let mut prof = prof;
            prof.set_user_id(&s.user_id).map_err(|e| e.to_string())?;
            println!("зарегистрирован {} ({}), устройство {}", s.login, s.user_id, s.device_id);
            Ok(0)
        }
        "run" => {
            let prof = Profile::open(&dir, &password).map_err(|e| e.to_string())?;
            let opts = Opts {
                peer: a.need("peer")?.to_owned(),
                send_messages: a.num("send-messages", 0)? as u32,
                expect_messages: a.num("expect-messages", 0)? as u32,
                send_file: a.get("send-file").map(PathBuf::from),
                expect_file: a.get("expect-file").is_some(),
                download: a.get("download").map(PathBuf::from).unwrap_or_else(|| dir.join("download")),
                bind: a.get("bind").map(|b| b.parse().map_err(|_| "--bind: нужен IP-адрес".to_owned())).transpose()?,
                relay_only: a.get("relay-only").is_some(),
                timeout: Duration::from_secs(a.num("timeout", 600)?),
            };
            let engine = Engine::start(prof, server, &password, opts).await.map_err(|e| e.to_string())?;
            let report = engine.run().await;
            let json = serde_json::to_string_pretty(&report).unwrap_or_default();
            println!("{json}");
            if let Some(p) = a.get("report") {
                std::fs::write(p, &json).map_err(|e| e.to_string())?;
            }
            Ok(if report.ok { 0 } else { 1 })
        }
        other => Err(format!("неизвестная команда {other}")),
    }
}
