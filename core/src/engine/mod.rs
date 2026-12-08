//! Движок мессенджера: всё, что делает клиент, кроме интерфейса и самих соединений WebRTC.
//!
//! Интерфейс (приложение Flutter или тестовый клиент) общается с движком запросами JSON
//! ([`EngineHandle::request`]) и получает события через [`Output`]. Соединения WebRTC выполняет
//! [`RtcHost`]. Внутри — один цикл, владеющий состоянием: база, ключи, сессии Olm, доверие,
//! соединения, передачи файлов. Долгие операции (подключение к серверу, чтение файла) идут в
//! отдельных задачах и возвращают результат в цикл.

mod call;
mod chat;
mod contacts;
pub mod db;
pub mod host;
mod link;
mod net;
mod peers;
mod profile;
mod saved;
mod sync;
mod xfer;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

use crate::account::AccountKey;
use crate::client::{IceServer, Server, Ws};
use crate::device::DeviceIdentity;
use crate::envelope::ReplayGuard;
use crate::keystore::{KeyProtector, PassphraseFile, load_or_create, platform_default};
use crate::sessions::SessionStore;
use crate::store::{CleanupPolicy, Store};
use crate::trust::ContactTrust;
use crate::util::now_ms;
use crate::{Error, Result};

pub use db::{FileRow, Msg};
pub use host::{ConnState, RtcEvent, RtcHost};

/// Куда движок отдаёт ответы и события (JSON).
pub trait Output: Send + Sync + 'static {
    fn emit(&self, v: Value);
}

/// Откуда взять ключ локальной базы.
#[derive(Clone)]
pub enum KeySource {
    /// Хранилище ОС (DPAPI, Keychain, Secret Service).
    Platform,
    /// Пароль (Linux без Secret Service).
    Passphrase(Zeroizing<String>),
    /// Готовый ключ от платформы (Android Keystore).
    Provided(Zeroizing<[u8; 32]>),
}

/// Настройки запуска.
#[derive(Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub download_dir: PathBuf,
    pub device_name: String,
    pub platform: String,
    pub key: KeySource,
    /// Только через TURN (для испытаний).
    pub relay_only: bool,
}

/// Ответ на запрос: в канал (для Rust) или событием `reply` с идентификатором (для моста).
pub enum Reply {
    Chan(oneshot::Sender<Result<Value>>),
    Id(Value),
    None,
}

pub(crate) enum Input {
    Request { op: String, body: Value, reply: Reply },
    Rtc(RtcEvent),
    Server(Value),
    LinkServer(Value),
    Internal(Internal),
    Shutdown,
}

pub(crate) enum Internal {
    WsReady {
        ws: Ws,
        auth: Value,
        events: mpsc::Receiver<Value>,
    },
    WsFailed(Error),
    FilePrepared {
        chat: String,
        path: PathBuf,
        result: Box<Result<crate::transfer::OutgoingFile>>,
    },
    FileSendEnded {
        id: String,
        dev: String,
        result: std::result::Result<u64, String>,
    },
    FileSendProgress {
        id: String,
        bytes: u64,
    },
    IncomingOpened {
        id: String,
        result: Box<Result<crate::transfer::IncomingFile>>,
    },
    IncomingFinished {
        id: String,
        dev: String,
        result: Result<PathBuf>,
    },
    /// Новое устройство переподключилось к запросу на привязку (или не смогло).
    LinkWs {
        link_id: String,
        result: Box<Result<(Ws, mpsc::Receiver<Value>)>>,
    },
    /// Файл положен в хранилище «Избранного».
    SavedStored {
        sender: String,
        result: Box<Result<crate::files::FileOffer>>,
    },
    /// Копия «Избранного» расшифрована (открыть или сохранить).
    SavedExported {
        id: String,
        purpose: String,
        result: Box<Result<PathBuf>>,
    },
}

/// Ручка движка. Клонируется.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Input>,
    /// Поток движка завершился (база закрыта).
    done: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl EngineHandle {
    /// Запрос с ожиданием ответа.
    pub async fn request(&self, op: &str, body: Value) -> Result<Value> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Input::Request { op: op.to_owned(), body, reply: Reply::Chan(tx) })
            .map_err(|_| Error::Invalid("движок остановлен".into()))?;
        rx.await.map_err(|_| Error::Invalid("движок остановлен".into()))?
    }

    /// Запрос от моста: ответ придёт событием `{"t":"reply","id":…}`.
    pub fn request_with_id(&self, op: &str, body: Value, id: Value) {
        let _ = self.tx.send(Input::Request { op: op.to_owned(), body, reply: Reply::Id(id) });
    }

    /// Событие соединения от хозяина WebRTC.
    pub fn rtc_event(&self, ev: RtcEvent) {
        let _ = self.tx.send(Input::Rtc(ev));
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(Input::Shutdown);
    }

    /// Остановить и дождаться, пока поток движка закроет соединения и базу (не дольше `limit`). Без
    /// ожидания процесс мог завершиться, пока движок ещё пишет в базу, — на macOS это падение при выходе.
    pub fn shutdown_wait(&self, limit: Duration) -> bool {
        self.shutdown();
        let (m, c) = &*self.done;
        let g = m.lock().unwrap_or_else(|e| e.into_inner());
        match c.wait_timeout_while(g, limit, |done| !*done) {
            Ok((g, _)) => *g,
            Err(e) => *e.into_inner().0,
        }
    }
}

/// Аккаунт на этом устройстве.
pub(crate) struct Acct {
    pub login: String,
    pub user_id: String,
    pub server_addr: String,
    pub fp: Option<String>,
    pub dev: DeviceIdentity,
    pub account: AccountKey,
    pub sessions: SessionStore,
    pub pickle_key: Zeroizing<[u8; 32]>,
    pub token: String,
    /// Свои устройства (подписанный список своего аккаунта).
    pub own: ContactTrust,
}

/// Контакт.
pub(crate) struct Contact {
    pub trust: ContactTrust,
    pub user_id: String,
    pub name: String,
}

pub(crate) struct Core {
    pub cfg: Config,
    pub out: Arc<dyn Output>,
    pub host: Arc<dyn RtcHost>,
    pub store: Store,
    pub tx: mpsc::UnboundedSender<Input>,
    pub acct: Option<Acct>,
    pub server: Option<Server>,
    pub ws: Option<Ws>,
    pub net: net::NetState,
    pub contacts: HashMap<String, Contact>,
    /// user_id → логин контакта.
    pub by_user: HashMap<String, String>,
    /// user_id → подключённые к серверу устройства.
    pub online: HashMap<String, Vec<String>>,
    pub ice: Vec<IceServer>,
    pub ice_at: Option<Instant>,
    pub guard: ReplayGuard,
    pub peers: peers::Peers,
    pub xfer: xfer::Transfers,
    pub sync: sync::SyncState,
    pub link: link::LinkState,
    /// Текущий звонок (один на устройство).
    pub call: Option<call::Call>,
    pub settings: Settings,
    pub lamport: i64,
    pub last_cleanup: Option<Instant>,
    pub need_password: bool,
}

/// Настройки, общие для устройств аккаунта (автоочистка) и свои (папка загрузок, автоскачивание файлов
/// «Избранного»).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub cleanup: CleanupPolicy,
    #[serde(default)]
    pub download_dir: String,
    /// Файлы «Избранного» с других своих устройств скачиваются сами.
    #[serde(default = "yes")]
    pub saved_auto: bool,
}

fn yes() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self { cleanup: CleanupPolicy::default(), download_dir: String::new(), saved_auto: true }
    }
}

/// Запустить движок в отдельном потоке со своим рантаймом tokio. Можно вызывать откуда угодно:
/// из приложения (через FFI), из теста или из другого рантайма.
pub fn start(cfg: Config, host: Arc<dyn RtcHost>, out: Arc<dyn Output>) -> Result<EngineHandle> {
    std::fs::create_dir_all(&cfg.data_dir)?;
    // Расшифрованные для открытия копии «Избранного» — только на время работы.
    let _ = std::fs::remove_dir_all(cfg.data_dir.join("open"));
    let key = open_key(&cfg)?;
    let store = Store::open(&cfg.data_dir.join("netlyro.db"), &key)?;
    let (tx, rx) = mpsc::unbounded_channel();
    let mut core = Core {
        cfg,
        out,
        host,
        store,
        tx: tx.clone(),
        acct: None,
        server: None,
        ws: None,
        net: net::NetState::default(),
        contacts: HashMap::new(),
        by_user: HashMap::new(),
        online: HashMap::new(),
        ice: vec![],
        ice_at: None,
        guard: ReplayGuard::default(),
        peers: peers::Peers::default(),
        xfer: xfer::Transfers::default(),
        sync: sync::SyncState::default(),
        link: link::LinkState::default(),
        call: None,
        settings: Settings::default(),
        lamport: 0,
        last_cleanup: None,
        need_password: false,
    };
    core.load()?;
    // Цикл движка владеет базой (соединение SQLite нельзя делить между потоками), поэтому он
    // выполняется в своём потоке через block_on; фоновые задачи (сеть, файлы) — на рабочих потоках.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("netlyro-net")
        .enable_all()
        .build()?;
    let done = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let flag = done.clone();
    std::thread::Builder::new().name("netlyro-core".into()).spawn(move || {
        rt.block_on(core.run(rx));
        rt.shutdown_timeout(Duration::from_secs(2));
        let (m, c) = &*flag;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
        c.notify_all();
    })?;
    Ok(EngineHandle { tx, done })
}

fn open_key(cfg: &Config) -> Result<Zeroizing<[u8; 32]>> {
    match &cfg.key {
        KeySource::Provided(k) => Ok(k.clone()),
        KeySource::Passphrase(p) => {
            let pf = PassphraseFile::new(cfg.data_dir.join("db.key"), p);
            load_or_create(&pf as &dyn KeyProtector)
        }
        KeySource::Platform => {
            let p =
                platform_default(&cfg.data_dir, "default").ok_or_else(|| Error::Keystore("need_passphrase".into()))?;
            load_or_create(p.as_ref())
        }
    }
}

/// Хранилище ОС для ключа базы доступно (иначе — пароль).
pub fn platform_keystore_available(data_dir: &std::path::Path) -> bool {
    platform_default(data_dir, "default").is_some()
}

impl Core {
    pub fn emit(&self, e: &str, mut v: Value) {
        if !v.is_object() {
            v = json!({});
        }
        v["t"] = json!("event");
        v["e"] = json!(e);
        self.out.emit(v);
    }

    fn reply(&self, reply: Reply, r: Result<Value>) {
        match reply {
            Reply::Chan(tx) => {
                let _ = tx.send(r);
            }
            Reply::Id(id) => {
                let v = match r {
                    Ok(v) => json!({"t": "reply", "id": id, "ok": v}),
                    Err(e) => json!({"t": "reply", "id": id, "error": error_json(&e)}),
                };
                self.out.emit(v);
            }
            Reply::None => {}
        }
    }

    pub fn acct(&self) -> Result<&Acct> {
        self.acct.as_ref().ok_or_else(|| Error::Invalid("нет аккаунта".into()))
    }

    pub fn acct_mut(&mut self) -> Result<&mut Acct> {
        self.acct.as_mut().ok_or_else(|| Error::Invalid("нет аккаунта".into()))
    }

    pub fn ws(&self) -> Result<&Ws> {
        self.ws.as_ref().filter(|w| w.is_open()).ok_or_else(|| Error::Net("нет связи с сервером".into()))
    }

    /// Загрузить аккаунт из базы.
    fn load(&mut self) -> Result<()> {
        let kv = |k: &str| self.store.kv_get(k);
        if let Some(s) = kv("settings")? {
            self.settings = serde_json::from_slice(&s).unwrap_or_default();
        }
        if self.settings.download_dir.is_empty() {
            self.settings.download_dir = self.cfg.download_dir.display().to_string();
        }
        let Some(a) = kv("acct")? else { return Ok(()) };
        let a: Value = serde_json::from_slice(&a)?;
        let mut pickle_key = Zeroizing::new([0u8; 32]);
        pickle_key.copy_from_slice(&kv("pickle_key")?.ok_or(Error::DbKey)?);
        let mut ak = Zeroizing::new([0u8; 32]);
        ak.copy_from_slice(&kv("account_key")?.ok_or(Error::DbKey)?);
        let dev = DeviceIdentity::unpickle(&String::from_utf8_lossy(&kv("device")?.ok_or(Error::DbKey)?), &pickle_key)?;
        let sessions = SessionStore::unpickle(&self.store.load_sessions()?, &pickle_key)?;
        let own: ContactTrust = serde_json::from_slice(&kv("own_trust")?.ok_or(Error::DbKey)?)?;
        let token = kv("token")?.map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
        self.acct = Some(Acct {
            login: a["login"].as_str().unwrap_or_default().to_owned(),
            user_id: a["user_id"].as_str().unwrap_or_default().to_owned(),
            server_addr: a["server"].as_str().unwrap_or_default().to_owned(),
            fp: a["fp"].as_str().filter(|s| !s.is_empty()).map(str::to_owned),
            dev,
            account: AccountKey::from_bytes(&ak),
            sessions,
            pickle_key,
            token,
            own,
        });
        self.lamport = self.store.kv_get("lamport")?.and_then(|v| String::from_utf8(v).ok()?.parse().ok()).unwrap_or(0);
        self.lamport = self.lamport.max(db::Db(&self.store).max_lamport()?);
        self.sync.load(&self.store)?;
        for (trust, user_id, name, _) in db::Db(&self.store).contacts()? {
            if !user_id.is_empty() {
                self.by_user.insert(user_id.clone(), trust.login.clone());
            }
            self.contacts.insert(trust.login.clone(), Contact { trust, user_id, name });
        }
        let acct = self.acct()?;
        self.server = Some(Server::new(&acct.server_addr, acct.fp.as_deref())?);
        Ok(())
    }

    /// Сохранить сведения об аккаунте (кроме сессий Olm).
    pub fn save_acct(&self) -> Result<()> {
        let a = self.acct()?;
        self.store.kv_put(
            "acct",
            json!({"login": a.login, "user_id": a.user_id, "server": a.server_addr, "fp": a.fp.clone().unwrap_or_default()})
                .to_string()
                .as_bytes(),
        )?;
        self.store.kv_put("pickle_key", a.pickle_key.as_slice())?;
        self.store.kv_put("account_key", a.account.to_bytes().as_slice())?;
        self.store.kv_put("device", a.dev.pickle(&a.pickle_key).as_bytes())?;
        self.store.kv_put("own_trust", &serde_json::to_vec(&a.own)?)?;
        self.store.kv_put("token", a.token.as_bytes())?;
        Ok(())
    }

    /// Сохранить устройство и сессии Olm (после каждой операции Olm).
    pub fn save_olm(&mut self) -> Result<()> {
        let Some(a) = self.acct.as_ref() else { return Ok(()) };
        let dev = a.dev.pickle(&a.pickle_key);
        let rows = a.sessions.pickle(&a.pickle_key);
        self.store.kv_put("device", dev.as_bytes())?;
        self.store.save_sessions(&rows)
    }

    pub fn save_settings(&self) -> Result<()> {
        self.store.kv_put("settings", &serde_json::to_vec(&self.settings)?)
    }

    pub fn next_lamport(&mut self) -> Result<i64> {
        self.lamport += 1;
        self.store.kv_put("lamport", self.lamport.to_string().as_bytes())?;
        Ok(self.lamport)
    }

    pub fn see_lamport(&mut self, l: i64) -> Result<()> {
        if l > self.lamport {
            self.lamport = l;
            self.store.kv_put("lamport", self.lamport.to_string().as_bytes())?;
        }
        Ok(())
    }

    pub fn db(&self) -> db::Db<'_> {
        db::Db(&self.store)
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Input>) {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        if self.acct.is_some() {
            self.net_connect_soon(Duration::ZERO);
        }
        loop {
            tokio::select! {
                input = rx.recv() => {
                    let Some(input) = input else { break };
                    match input {
                        Input::Shutdown => break,
                        Input::Request { op, body, reply } => {
                            let r = self.request(&op, body).await;
                            if let Err(e) = &r {
                                tracing_log(&format!("запрос {op}: {e}"));
                            }
                            self.reply(reply, r);
                        }
                        Input::Rtc(ev) => {
                            if let Err(e) = self.on_rtc(ev).await {
                                tracing_log(&format!("WebRTC: {e}"));
                            }
                        }
                        Input::Server(v) => {
                            if let Err(e) = self.on_server(v).await {
                                tracing_log(&format!("сервер: {e}"));
                            }
                        }
                        Input::LinkServer(v) => {
                            if let Err(e) = self.on_link_server(v).await {
                                tracing_log(&format!("привязка: {e}"));
                                self.emit("link.error", json!({"message": e.to_string()}));
                            }
                        }
                        Input::Internal(i) => {
                            if let Err(e) = self.on_internal(i).await {
                                tracing_log(&format!("внутреннее: {e}"));
                            }
                        }
                    }
                }
                _ = tick.tick() => {
                    if let Err(e) = self.on_tick().await {
                        tracing_log(&format!("таймер: {e}"));
                    }
                }
            }
        }
        self.call_shutdown().await;
        self.peers_close_all().await;
        let _ = self.save_olm();
        if let Some(ws) = &self.ws {
            ws.close().await;
        }
    }

    async fn on_internal(&mut self, i: Internal) -> Result<()> {
        match i {
            Internal::WsReady { ws, auth, events } => self.net_ready(ws, auth, events).await,
            Internal::WsFailed(e) => self.net_failed(e),
            Internal::FilePrepared { chat, path, result } => self.file_prepared(&chat, path, *result).await,
            Internal::FileSendEnded { id, dev, result } => self.file_send_ended(&id, &dev, result).await,
            Internal::FileSendProgress { id, bytes } => {
                if !self.saved_serving(&id) {
                    self.file_progress(&id, bytes, false);
                }
                Ok(())
            }
            Internal::IncomingOpened { id, result } => self.file_opened(&id, *result).await,
            Internal::IncomingFinished { id, dev, result } => self.file_finished(&id, &dev, result).await,
            Internal::SavedStored { sender, result } => self.saved_stored(&sender, *result).await,
            Internal::LinkWs { link_id, result } => {
                self.link_reconnected(&link_id, *result).await;
                Ok(())
            }
            Internal::SavedExported { id, purpose, result } => {
                self.saved_exported(&id, &purpose, *result);
                Ok(())
            }
        }
    }

    async fn on_tick(&mut self) -> Result<()> {
        self.net_tick().await?;
        if self.acct.is_none() || self.need_password || self.net.must_change_password {
            return Ok(());
        }
        self.call_tick().await;
        self.peers_tick().await?;
        self.sync_tick().await;
        self.files_tick().await;
        // Автоочистка: при запуске и раз в час.
        if self.last_cleanup.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            self.last_cleanup = Some(Instant::now());
            let p = self.settings.cleanup;
            if p.read_after_24h || p.unread_after_72h {
                let n = self.db().cleanup(p.read_after_24h, p.unread_after_72h, now_ms())?;
                if n > 0 {
                    self.emit("chats", json!({}));
                }
            }
        }
        Ok(())
    }

    /// Разбор запроса интерфейса.
    async fn request(&mut self, op: &str, b: Value) -> Result<Value> {
        let s = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
        match op {
            "state" => Ok(self.state_json()),
            "server.info" => {
                let srv = Server::new(&s("server"), b["fp"].as_str().filter(|f| !f.is_empty()))?;
                srv.info().await
            }
            "link.parse" => contacts::parse_join_link(&s("url")),
            "account.create" => self.account_create(&b).await,
            "account.relogin" => self.account_relogin(&s("password")).await,
            "account.logout" => self.account_logout().await,
            "password.change" => {
                self.ws()?.request("password.change", json!({"old": s("old"), "new": s("new")})).await?;
                if self.net.must_change_password {
                    // Теперь сервер выполнит всё остальное — подключаемся заново как обычно.
                    self.net.must_change_password = false;
                    if let Some(ws) = self.ws.take() {
                        ws.close().await;
                    }
                    self.net_connect_soon(Duration::ZERO);
                }
                Ok(json!({}))
            }
            "contacts.list" => Ok(self.contacts_json()),
            "contacts.add" => self.contact_add(&b).await,
            "contacts.rename" => self.contact_rename(&s("login"), &s("name")),
            "contacts.remove" => self.contact_remove(&s("login"), b["clear"].as_bool().unwrap_or(false)).await,
            "contacts.safety" => self.contact_safety(&s("login")),
            "contacts.verify" => self.contact_verify(&s("login"), b["key"].as_str()),
            "contacts.accept_key" => self.contact_accept_key(&s("login")).await,
            "my.link" => self.my_link(),
            "chats.list" => self.chats_json(),
            "chat.open" => self.chat_open(&s("chat"), b["open"].as_bool().unwrap_or(true)).await,
            "messages.list" => {
                self.messages_json(&s("chat"), b["before"].as_i64(), b["limit"].as_u64().unwrap_or(50) as u32)
            }
            "messages.send" => self.message_send(&s("chat"), &s("text")).await,
            "messages.edit" => self.message_edit(&s("id"), &s("text")).await,
            "messages.delete" => self.message_delete(&s("id"), b["for_all"].as_bool().unwrap_or(false)).await,
            "messages.save" => self.message_save(&s("id")).await,
            "messages.read" => self.chat_read(&s("chat")).await,
            "files.send" => self.file_send(&s("chat"), PathBuf::from(s("path"))),
            "files.accept" => self.file_accept(&s("id")).await,
            "files.reject" => self.file_reject(&s("id")).await,
            "files.cancel" => self.file_cancel(&s("id")).await,
            "profile.avatar" => self.avatar_set(&s("data")).await,
            "avatars.get" => self.avatar_json(&s("login")),
            "files.drop_local" => self.saved_drop(&s("id"), b["force"].as_bool().unwrap_or(false)).await,
            "files.export" => self.saved_export(&s("id"), &s("purpose")),
            "storage.info" => self.storage_info(),
            "log.get" => Ok(log_json()),
            // Запись приложения (например, обход ошибки libwebrtc) — в тот же журнал.
            "log.add" => {
                tracing_log(&format!("приложение: {}", s("s").chars().take(500).collect::<String>()));
                Ok(json!({}))
            }
            "storage.clear" => self.storage_clear(b["unique"].as_bool().unwrap_or(false)).await,
            "devices.list" => self.devices_list().await,
            "devices.revoke" => self.device_revoke(&s("id")).await,
            "devices.rename_self" => Ok(json!({})),
            "link.start" => self.link_start(&b).await,
            "link.code" => self.link_code(&s("code")).await,
            "link.cancel" => self.link_cancel().await,
            "link.accept" => self.link_accept(&s("link_id"), &s("code")).await,
            "link.approve" => self.link_approve(&s("link_id")).await,
            "link.reject" => self.link_reject(&s("link_id")).await,
            "settings.get" => Ok(serde_json::to_value(&self.settings)?),
            "settings.set" => self.settings_set(&b).await,
            "net.changed" => {
                self.net_changed().await;
                Ok(json!({}))
            }
            "call.start" => self.call_start(&s("chat")).await,
            "call.accept" => self.call_accept(&s("id")).await,
            "call.reject" => self.call_reject(&s("id")).await,
            "call.hangup" => self.call_hangup(&s("id")).await,
            "call.mute" => self.call_mute(&s("id"), b["muted"].as_bool().unwrap_or(false)).await,
            "call.get" => Ok(self.call_json()),
            "debug.connections" => Ok(self.peers_debug()),
            _ => Err(Error::Invalid(format!("неизвестный запрос {op}"))),
        }
    }

    fn state_json(&self) -> Value {
        let a = self.acct.as_ref().map(|a| {
            json!({"login": a.login, "user_id": a.user_id, "device_id": a.dev.id, "server": a.server_addr,
                   "fingerprint": a.dev.fingerprint(), "avatar": self.avatar_id(&a.login)})
        });
        json!({
            "account": a,
            "connected": self.ws.as_ref().is_some_and(|w| w.is_open()),
            "need_password": self.need_password,
            "must_change_password": self.net.must_change_password,
            "linking": self.link.new_device_phase(),
        })
    }

    async fn settings_set(&mut self, b: &Value) -> Result<Value> {
        if let Some(c) = b.get("cleanup") {
            self.settings.cleanup = serde_json::from_value(c.clone())?;
            self.last_cleanup = None;
            self.state_push().await;
        }
        if let Some(d) = b["download_dir"].as_str().filter(|d| !d.is_empty()) {
            std::fs::create_dir_all(d)?;
            self.settings.download_dir = d.to_owned();
        }
        if let Some(v) = b["saved_auto"].as_bool() {
            self.settings.saved_auto = v;
            self.xfer.saved_check = None;
        }
        self.save_settings()?;
        Ok(serde_json::to_value(&self.settings)?)
    }
}

/// Ошибка для интерфейса: код и понятный текст.
pub fn error_json(e: &Error) -> Value {
    let code = match e {
        Error::Api { code, .. } => code.clone(),
        Error::Net(_) => "network".into(),
        Error::DbKey => "db_key".into(),
        Error::Keystore(m) if m == "need_passphrase" => "need_passphrase".into(),
        Error::AccountKeyChanged => "key_changed".into(),
        Error::CodeMismatch => "code_mismatch".into(),
        _ => "error".into(),
    };
    json!({"code": code, "message": e.to_string()})
}

/// Последние строки журнала (для «Журнала работы» в настройках): время в миллисекундах и текст.
static LOG: std::sync::Mutex<std::collections::VecDeque<(u64, String)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
const LOG_LINES: usize = 3000;

/// Журнал движка: в stderr, в память (последние строки видны в настройках приложения), а если задана
/// переменная окружения `NETLYRO_LOG` — ещё и в этот файл. Текстов сообщений в журнале нет.
pub fn tracing_log(s: &str) {
    let ms = now_ms();
    let line = format!(
        "[{:02}:{:02}:{:02}.{:03}] {s}",
        (ms / 3_600_000) % 24,
        (ms / 60_000) % 60,
        (ms / 1000) % 60,
        ms % 1000
    );
    eprintln!("{line}");
    if let Ok(mut log) = LOG.lock() {
        if log.len() >= LOG_LINES {
            log.pop_front();
        }
        log.push_back((ms.max(0) as u64, s.to_owned()));
    }
    if let Some(p) = std::env::var_os("NETLYRO_LOG") {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Журнал для интерфейса: `[{t: мс, s: текст}]`, старые строки первыми.
pub fn log_json() -> Value {
    let lines: Vec<Value> =
        LOG.lock().map(|log| log.iter().map(|(t, s)| json!({"t": t, "s": s})).collect()).unwrap_or_default();
    json!({"lines": lines, "version": env!("CARGO_PKG_VERSION")})
}
