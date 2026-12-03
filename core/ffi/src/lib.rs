//! Мост между движком ядра и приложением Flutter (dart:ffi).
//!
//! Обмен — кадрами байтов в обе стороны. Первый байт — тип кадра:
//! - `0` — JSON (UTF-8);
//! - `1` — двоичный: `u32` (little-endian) длина заголовка, заголовок JSON, затем данные.
//!
//! Из Rust в Dart (функция обратного вызова; кадр живёт, пока Dart не вызовет [`nl_free`]):
//! - `{"t":"reply","id",…}` — ответ на запрос интерфейса;
//! - `{"t":"event","e",…}` — событие движка;
//! - `{"t":"rtc","id",op,…}` — команда WebRTC (выполняет flutter_webrtc, отвечает `rtc.reply`);
//!   `send_binary` — двоичный кадр с данными.
//!
//! Из Dart в Rust ([`nl_post`]):
//! - `{"t":"req","id","op","body"}` — запрос интерфейса;
//! - `{"t":"rtc.reply","id","ok"|"error"}` — ответ на команду WebRTC;
//! - `{"t":"rtc.event","ev",conn,…}` — событие WebRTC; `binary` — двоичный кадр с данными.
//!
//! Функция обратного вызова может вызываться из любого потока (в Dart — `NativeCallable.listener`).

use std::collections::HashMap;
use std::ffi::c_char;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use netlyro_core::client::IceServer;
use netlyro_core::engine::{self, Config, ConnState, EngineHandle, KeySource, Output, RtcEvent, RtcHost, error_json};
use netlyro_core::p2p::IceCandidate;
use netlyro_core::util::b64_decode_array;
use netlyro_core::{Error, Result};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use zeroize::Zeroizing;

/// Сколько кусков файла может быть в пути к flutter_webrtc без подтверждения (по 16 КиБ — 1 МиБ).
const SEND_CREDITS: usize = 64;

/// Функция обратного вызова Dart: указатель и длина кадра.
pub type Callback = extern "C" fn(*mut u8, usize);

fn frame_json(v: &Value) -> Vec<u8> {
    let s = v.to_string();
    let mut f = Vec::with_capacity(1 + s.len());
    f.push(0);
    f.extend_from_slice(s.as_bytes());
    f
}

fn frame_binary(header: &Value, data: &[u8]) -> Vec<u8> {
    let h = header.to_string();
    let mut f = Vec::with_capacity(5 + h.len() + data.len());
    f.push(1);
    f.extend_from_slice(&(h.len() as u32).to_le_bytes());
    f.extend_from_slice(h.as_bytes());
    f.extend_from_slice(data);
    f
}

/// Разбор кадра: (заголовок, данные).
pub fn parse_frame(f: &[u8]) -> Result<(Value, &[u8])> {
    match f.first() {
        Some(0) => Ok((serde_json::from_slice(&f[1..])?, &[])),
        Some(1) if f.len() >= 5 => {
            let n = u32::from_le_bytes([f[1], f[2], f[3], f[4]]) as usize;
            let end = 5usize.checked_add(n).filter(|e| *e <= f.len()).ok_or_else(|| Error::Invalid("кадр".into()))?;
            Ok((serde_json::from_slice(&f[5..end])?, &f[end..]))
        }
        _ => Err(Error::Invalid("неизвестный кадр".into())),
    }
}

/// Куда отдавать кадры: функция Dart.
struct Sink {
    cb: Callback,
}

impl Sink {
    fn send(&self, f: Vec<u8>) {
        let b = f.into_boxed_slice();
        let len = b.len();
        let ptr = Box::into_raw(b) as *mut u8;
        (self.cb)(ptr, len);
    }
}

impl Output for Sink {
    fn emit(&self, v: Value) {
        self.send(frame_json(&v));
    }
}

enum Waiter {
    Reply(oneshot::Sender<Result<Value>>),
    /// Кусок файла передан в flutter_webrtc — вернуть место в очереди канала.
    Credit(String, OwnedSemaphorePermit),
}

/// Канал для двоичных данных: очередь без ожидания ответа на каждый кусок.
struct Lane {
    sem: Arc<Semaphore>,
    error: Option<String>,
}

/// Хозяин WebRTC — приложение: команды уходят в Dart, ответы приходят через `nl_post`.
struct DartHost {
    sink: Arc<Sink>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, Waiter>>,
    lanes: Mutex<HashMap<String, Lane>>,
}

fn lane_key(conn: &str, label: &str) -> String {
    format!("{conn}\n{label}")
}

impl DartHost {
    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }

    async fn call(&self, op: &str, mut v: Value, limit: Duration) -> Result<Value> {
        let id = self.id();
        v["t"] = json!("rtc");
        v["id"] = json!(id);
        v["op"] = json!(op);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, Waiter::Reply(tx));
        self.sink.send(frame_json(&v));
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(Error::Net("мост WebRTC закрыт".into())),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(Error::Net(format!("WebRTC не ответил на {op}")))
            }
        }
    }

    fn on_reply(&self, v: &Value) {
        let Some(id) = v["id"].as_u64() else { return };
        let Some(w) = self.pending.lock().unwrap().remove(&id) else { return };
        let err = v
            .get("error")
            .filter(|e| !e.is_null())
            .map(|e| e.as_str().map(str::to_owned).unwrap_or_else(|| e.to_string()));
        match w {
            Waiter::Reply(tx) => {
                let _ = tx.send(match err {
                    Some(e) => Err(Error::Net(e)),
                    None => Ok(v["ok"].clone()),
                });
            }
            Waiter::Credit(key, permit) => {
                if let Some(e) = err
                    && let Some(l) = self.lanes.lock().unwrap().get_mut(&key)
                {
                    if l.error.is_none() {
                        l.error = Some(e);
                    }
                    l.sem.close();
                }
                drop(permit);
            }
        }
    }

    fn close_lanes(&self, conn: &str, label: Option<&str>) {
        let mut lanes = self.lanes.lock().unwrap();
        let keys: Vec<String> = lanes
            .keys()
            .filter(|k| match label {
                Some(l) => **k == lane_key(conn, l),
                None => k.starts_with(&format!("{conn}\n")),
            })
            .cloned()
            .collect();
        for k in keys {
            if let Some(l) = lanes.remove(&k) {
                l.sem.close();
            }
        }
    }
}

const T_SHORT: Duration = Duration::from_secs(15);

#[async_trait]
impl RtcHost for DartHost {
    async fn create(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()> {
        self.call("create", json!({"conn": conn, "ice": ice, "relay_only": relay_only}), T_SHORT).await.map(|_| ())
    }

    async fn offer(&self, conn: &str) -> Result<String> {
        let v = self.call("offer", json!({"conn": conn}), T_SHORT).await?;
        Ok(v["sdp"].as_str().unwrap_or_default().to_owned())
    }

    async fn answer(&self, conn: &str, offer_sdp: &str) -> Result<String> {
        let v = self.call("answer", json!({"conn": conn, "sdp": offer_sdp}), T_SHORT).await?;
        Ok(v["sdp"].as_str().unwrap_or_default().to_owned())
    }

    async fn set_answer(&self, conn: &str, sdp: &str) -> Result<()> {
        self.call("set_answer", json!({"conn": conn, "sdp": sdp}), T_SHORT).await.map(|_| ())
    }

    async fn add_candidate(&self, conn: &str, candidate: &IceCandidate) -> Result<()> {
        self.call("add_candidate", json!({"conn": conn, "candidate": candidate}), T_SHORT).await.map(|_| ())
    }

    async fn open_channel(&self, conn: &str, label: &str) -> Result<()> {
        self.call("open_channel", json!({"conn": conn, "label": label}), Duration::from_secs(25)).await.map(|_| ())
    }

    async fn send_text(&self, conn: &str, label: &str, text: &str) -> Result<()> {
        self.call("send_text", json!({"conn": conn, "label": label, "text": text}), T_SHORT).await.map(|_| ())
    }

    async fn send_binary(&self, conn: &str, label: &str, data: &[u8]) -> Result<()> {
        let key = lane_key(conn, label);
        let sem = {
            let mut lanes = self.lanes.lock().unwrap();
            let l = lanes
                .entry(key.clone())
                .or_insert_with(|| Lane { sem: Arc::new(Semaphore::new(SEND_CREDITS)), error: None });
            if let Some(e) = &l.error {
                return Err(Error::Net(e.clone()));
            }
            l.sem.clone()
        };
        let permit = tokio::time::timeout(Duration::from_secs(60), sem.acquire_owned())
            .await
            .map_err(|_| Error::Net("канал не принимает данные".into()))?
            .map_err(|_| {
                let e = self.lanes.lock().unwrap().get(&key).and_then(|l| l.error.clone());
                Error::Net(e.unwrap_or_else(|| "канал закрыт".into()))
            })?;
        let id = self.id();
        self.pending.lock().unwrap().insert(id, Waiter::Credit(key, permit));
        self.sink.send(frame_binary(
            &json!({"t": "rtc", "id": id, "op": "send_binary", "conn": conn, "label": label}),
            data,
        ));
        Ok(())
    }

    async fn close_channel(&self, conn: &str, label: &str) {
        self.close_lanes(conn, Some(label));
        let _ = self.call("close_channel", json!({"conn": conn, "label": label}), T_SHORT).await;
    }

    async fn close(&self, conn: &str) {
        self.close_lanes(conn, None);
        let _ = self.call("close", json!({"conn": conn}), T_SHORT).await;
    }

    async fn create_call(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()> {
        // Включение микрофона и звука на некоторых системах занимает несколько секунд.
        self.call("create_call", json!({"conn": conn, "ice": ice, "relay_only": relay_only}), Duration::from_secs(30))
            .await
            .map(|_| ())
    }

    async fn set_muted(&self, conn: &str, muted: bool) -> Result<()> {
        self.call("set_muted", json!({"conn": conn, "muted": muted}), T_SHORT).await.map(|_| ())
    }
}

struct Bridge {
    h: EngineHandle,
    host: Arc<DartHost>,
}

static BRIDGE: Mutex<Option<Bridge>> = Mutex::new(None);

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_owned()
}

fn config_from(v: &Value) -> Result<Config> {
    let key = match v["key"]["type"].as_str().unwrap_or("platform") {
        "platform" => KeySource::Platform,
        "passphrase" => KeySource::Passphrase(Zeroizing::new(s(&v["key"], "value"))),
        "provided" => KeySource::Provided(Zeroizing::new(b64_decode_array::<32>(&s(&v["key"], "value"))?)),
        other => return Err(Error::Invalid(format!("тип ключа {other}"))),
    };
    Ok(Config {
        data_dir: PathBuf::from(s(v, "data_dir")),
        download_dir: PathBuf::from(s(v, "download_dir")),
        device_name: s(v, "device_name"),
        platform: s(v, "platform"),
        key,
        relay_only: v["relay_only"].as_bool().unwrap_or(false),
    })
}

/// Кадр-результат для синхронных функций: Dart читает и освобождает через [`nl_free`].
fn result_frame(r: Result<Value>, out_len: *mut usize) -> *mut u8 {
    let v = match r {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"error": error_json(&e)}),
    };
    let b = frame_json(&v).into_boxed_slice();
    // SAFETY: Dart передаёт указатель на свою переменную длины.
    unsafe {
        if !out_len.is_null() {
            *out_len = b.len();
        }
    }
    Box::into_raw(b) as *mut u8
}

fn start(cfg: &[u8], cb: Callback) -> Result<Value> {
    let mut g = BRIDGE.lock().unwrap();
    if let Some(b) = g.take() {
        // Новый движок откроет ту же базу — прежний должен сначала её закрыть.
        b.h.shutdown_wait(Duration::from_secs(5));
    }
    let v: Value = serde_json::from_slice(cfg)?;
    let cfg = config_from(&v)?;
    let sink = Arc::new(Sink { cb });
    let host = Arc::new(DartHost {
        sink: sink.clone(),
        next: AtomicU64::new(0),
        pending: Mutex::new(HashMap::new()),
        lanes: Mutex::new(HashMap::new()),
    });
    let h = engine::start(cfg, host.clone(), sink)?;
    *g = Some(Bridge { h, host });
    Ok(json!({"version": env!("CARGO_PKG_VERSION")}))
}

/// Запустить движок. `config` — JSON: `data_dir`, `download_dir`, `device_name`, `platform`,
/// `key: {type: platform|passphrase|provided, value}`, `relay_only`. Возвращает кадр
/// `{"ok":…}` или `{"error":{code,message}}` (освободить через [`nl_free`]).
///
/// # Safety
/// `config` — `len` байт, доступных для чтения; `out_len` — указатель на `usize` или null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nl_start(config: *const u8, len: usize, cb: Callback, out_len: *mut usize) -> *mut u8 {
    let r = std::panic::catch_unwind(|| {
        // SAFETY: по контракту функции.
        let cfg = unsafe { std::slice::from_raw_parts(config, len) };
        start(cfg, cb)
    })
    .unwrap_or_else(|_| Err(Error::Invalid("сбой при запуске движка".into())));
    result_frame(r, out_len)
}

fn post(f: &[u8]) -> Result<()> {
    let (v, data) = parse_frame(f)?;
    let g = BRIDGE.lock().unwrap();
    let b = g.as_ref().ok_or_else(|| Error::Invalid("движок не запущен".into()))?;
    match v["t"].as_str().unwrap_or_default() {
        "req" => b.h.request_with_id(&s(&v, "op"), v["body"].clone(), v["id"].clone()),
        "rtc.reply" => b.host.on_reply(&v),
        "rtc.event" => {
            let conn = s(&v, "conn");
            let label = s(&v, "label");
            let ev = match v["ev"].as_str().unwrap_or_default() {
                "candidate" => RtcEvent::Candidate { conn, candidate: serde_json::from_value(v["candidate"].clone())? },
                "state" => RtcEvent::State {
                    conn,
                    state: match v["state"].as_str().unwrap_or_default() {
                        "connected" => ConnState::Connected,
                        "disconnected" => ConnState::Disconnected,
                        "failed" => ConnState::Failed,
                        "closed" => ConnState::Closed,
                        _ => ConnState::Connecting,
                    },
                },
                "open" => RtcEvent::ChannelOpen { conn, label },
                "closed" => {
                    b.host.close_lanes(&conn, Some(&label));
                    RtcEvent::ChannelClosed { conn, label }
                }
                "text" => RtcEvent::Text { conn, label, text: s(&v, "text") },
                "binary" => RtcEvent::Binary { conn, label, data: data.to_vec() },
                "pair" => RtcEvent::Pair { conn, local: s(&v, "local"), remote: s(&v, "remote") },
                other => return Err(Error::Invalid(format!("событие WebRTC {other}"))),
            };
            b.h.rtc_event(ev);
        }
        other => return Err(Error::Invalid(format!("кадр {other}"))),
    }
    Ok(())
}

/// Кадр от Dart (запрос, ответ на команду WebRTC, событие WebRTC). Возвращает 0 или −1 (ошибка
/// пишется в журнал движка).
///
/// # Safety
/// `data` — `len` байт, доступных для чтения.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nl_post(data: *const u8, len: usize) -> i32 {
    let r = std::panic::catch_unwind(|| {
        // SAFETY: по контракту функции.
        let f = unsafe { std::slice::from_raw_parts(data, len) };
        post(f)
    });
    match r {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => {
            engine::tracing_log(&format!("мост: {e}"));
            -1
        }
        Err(_) => -1,
    }
}

/// Освободить кадр, переданный в Dart.
///
/// # Safety
/// `ptr` и `len` — ровно те, что пришли из Rust, и только один раз.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nl_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() {
        // SAFETY: кадр создан из Box<[u8]> этой длины.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) });
    }
}

/// Остановить движок (сессии сохраняются).
#[unsafe(no_mangle)]
pub extern "C" fn nl_stop() {
    if let Some(b) = BRIDGE.lock().unwrap().take() {
        b.h.shutdown_wait(Duration::from_secs(3));
    }
}

/// Хранилище ключей ОС доступно (иначе нужен пароль базы). `dir` — каталог данных (UTF-8).
///
/// # Safety
/// `dir` — `len` байт, доступных для чтения.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nl_keystore_available(dir: *const u8, len: usize) -> i32 {
    // SAFETY: по контракту функции.
    let d = unsafe { std::slice::from_raw_parts(dir, len) };
    let d = PathBuf::from(String::from_utf8_lossy(d).into_owned());
    i32::from(engine::platform_keystore_available(&d))
}

/// Версия моста (строка C, статическая).
#[unsafe(no_mangle)]
pub extern "C" fn nl_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr() as *const c_char
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn кадры() {
        let j = frame_json(&json!({"t": "req", "id": 1}));
        let (v, d) = parse_frame(&j).unwrap();
        assert_eq!(v["t"], "req");
        assert!(d.is_empty());
        let b = frame_binary(&json!({"t": "rtc.event", "ev": "binary"}), &[1, 2, 3]);
        let (v, d) = parse_frame(&b).unwrap();
        assert_eq!(v["ev"], "binary");
        assert_eq!(d, &[1, 2, 3]);
        assert!(parse_frame(&[1, 255, 255, 255, 255, b'{']).is_err(), "длина заголовка за концом кадра");
        assert!(parse_frame(&[7]).is_err());
        assert!(parse_frame(&[]).is_err());
    }

    #[test]
    fn конфигурация() {
        let c = config_from(&json!({"data_dir": "/d", "download_dir": "/dl", "device_name": "ноутбук",
            "platform": "linux", "key": {"type": "passphrase", "value": "пароль"}}))
        .unwrap();
        assert!(matches!(c.key, KeySource::Passphrase(_)));
        assert!(config_from(&json!({"key": {"type": "provided", "value": "короткий"}})).is_err());
        assert!(config_from(&json!({"key": {"type": "что-то"}})).is_err());
    }
}
