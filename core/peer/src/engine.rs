//! Работа тестового клиента: вход, ключи, сигнализация, соединение WebRTC, сообщения и файл.
//!
//! Весь протокол — из ядра (`netlyro-core`): Olm, конверты, номера соединений, кадры каналов,
//! передача файла с продолжением. Здесь только «склейка» с webrtc-rs и сервером.

use std::collections::HashMap;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use netlyro_core::account::{ListedDevice, parse_curve};
use netlyro_core::client::{IceServer, Server, Ws};
use netlyro_core::envelope::{Envelope, Me, ReplayGuard, kind, open, seal};
use netlyro_core::files::FileOffer;
use netlyro_core::p2p::*;
use netlyro_core::store::{MsgStatus, StoredMessage};
use netlyro_core::transfer::{IncomingFile, OutgoingFile};
use netlyro_core::trust::{ContactTrust, TrustEvent};
use netlyro_core::util::now_ms;
use netlyro_core::{Error, Result};
use rtc::ice::mdns::MulticastDnsMode;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit, RTCDataChannelState};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder, RTCIceCandidateInit,
    RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription,
    RTCStatsReportEntry, SettingEngineBuilder, StatsSelector,
};

use crate::profile::Profile;

/// Что делать в этом запуске.
pub struct Opts {
    pub peer: String,
    pub send_messages: u32,
    pub expect_messages: u32,
    pub send_file: Option<PathBuf>,
    pub expect_file: bool,
    pub download: PathBuf,
    pub bind: Option<IpAddr>,
    pub relay_only: bool,
    pub timeout: Duration,
}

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
    pub file: Option<FileReport>,
    pub seconds: f64,
}

#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct ConnReport {
    pub conn: String,
    pub offerer: bool,
    pub local: String,
    pub remote: String,
    pub connect_ms: u128,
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

enum Ev {
    Server(Value),
    Ice { dev: String, conn: String, cand: IceCandidate },
    PcState { dev: String, conn: String, state: RTCPeerConnectionState },
    Channel { dev: String, conn: String, dc: Arc<dyn DataChannel> },
    MsgOpen { dev: String, conn: String },
    MsgText { dev: String, conn: String, text: String },
    MsgClosed { dev: String, conn: String },
    SendEnded { id: String, result: std::result::Result<u64, String> },
    RecvEnded { id: String, result: RecvResult },
}

enum RecvResult {
    Done { path: PathBuf, bytes: u64, secs: f64, from: u64 },
    Failed(String),
    Interrupted { next: u64 },
}

struct Handler {
    dev: String,
    conn: String,
    tx: mpsc::UnboundedSender<Ev>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, e: RTCPeerConnectionIceEvent) {
        if let Ok(init) = e.candidate.to_json() {
            let cand = IceCandidate {
                candidate: init.candidate,
                sdp_mid: init.sdp_mid,
                sdp_mline_index: init.sdp_mline_index,
                username_fragment: init.username_fragment,
            };
            let _ = self.tx.send(Ev::Ice { dev: self.dev.clone(), conn: self.conn.clone(), cand });
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.tx.send(Ev::PcState { dev: self.dev.clone(), conn: self.conn.clone(), state });
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let _ = self.tx.send(Ev::Channel { dev: self.dev.clone(), conn: self.conn.clone(), dc });
    }
}

struct Conn {
    id: String,
    pc: Arc<dyn PeerConnection>,
    offerer: bool,
    msg: Option<Arc<dyn DataChannel>>,
    msg_open: bool,
    started: Instant,
    connected: bool,
    /// Ответ на наш offer пришёл (или мы сами отвечающая сторона).
    answered: bool,
    bad_since: Option<Instant>,
}

struct Outgoing {
    file: OutgoingFile,
    acked: bool,
    done: bool,
    dc: Option<Arc<dyn DataChannel>>,
    started: Option<(Instant, u64)>,
}

struct Incoming {
    offer: FileOffer,
    /// Открытый приёмник ждёт канала файла.
    ready: Option<IncomingFile>,
    done: bool,
}

pub struct Engine {
    prof: Profile,
    server: Server,
    token: String,
    password: String,
    ws: Ws,
    ice: Vec<RTCIceServer>,
    bind: IpAddr,
    opts: Opts,
    peer_id: String,
    trust: ContactTrust,
    online: Vec<String>,
    online_since: Option<Instant>,
    conns: HashMap<String, Conn>,
    retry_at: HashMap<String, Instant>,
    tx: mpsc::UnboundedSender<Ev>,
    rx: mpsc::UnboundedReceiver<Ev>,
    guard: ReplayGuard,
    outgoing: HashMap<String, Outgoing>,
    incoming: HashMap<String, Incoming>,
    report: Report,
    started: Instant,
    done_at: Option<Instant>,
}

fn log(s: impl AsRef<str>) {
    let t = chrono_like();
    eprintln!("[{t}] {}", s.as_ref());
}

fn chrono_like() -> String {
    let ms = now_ms();
    format!("{:02}:{:02}:{:02}.{:03}", (ms / 3_600_000) % 24, (ms / 60_000) % 60, (ms / 1000) % 60, ms % 1000)
}

fn net_err(e: impl std::fmt::Display) -> Error {
    Error::Net(e.to_string())
}

/// Локальный адрес, через который идёт трафик к серверу (сам UDP-пакет не отправляется).
fn local_ip_towards(host: &str) -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect((host, 3478)).ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

impl Engine {
    pub async fn start(mut prof: Profile, server: Server, password: &str, opts: Opts) -> Result<Self> {
        let sess = server.login(&prof.login, password, &prof.dev).await?;
        prof.set_user_id(&sess.user_id)?;
        let (ws, auth, events) = server.connect_ws(&sess.token).await?;
        log(format!("вход выполнен: {} (устройство {})", prof.login, prof.dev.id));

        // Одноразовые ключи и резервный.
        let count = auth["otk_count"].as_u64().unwrap_or(0) as usize;
        let fallback_new = prof.store.kv_get("fallback_published")?.is_none();
        let otks = prof.dev.one_time_keys_to_upload(count);
        let fallback = prof.dev.fallback_key(fallback_new);
        if !otks.is_empty() || fallback.is_some() {
            let n = ws.upload_keys(&otks, fallback.as_ref()).await?;
            prof.dev.mark_published();
            prof.store.kv_put("fallback_published", b"1")?;
            prof.save_olm()?;
            log(format!("загружено ключей: {} (на сервере {n})", otks.len()));
        }

        // Собеседник: подписанный список устройств и доверие.
        let u = ws.user_by_login(&opts.peer).await?;
        let peer_id = u["id"].as_str().unwrap_or_default().to_owned();
        let trust = Self::check_trust(&prof, &opts.peer, &u)?;
        let online_map = ws.presence_sub(std::slice::from_ref(&peer_id)).await?;
        let online: Vec<String> = serde_json::from_value(online_map[&peer_id].clone()).unwrap_or_default();

        let ice: Vec<IceServer> = ws.turn_creds().await?;
        // webrtc-rs: STUN и TURN по UDP (TURN по TCP в тестовом клиенте не нужен).
        let ice: Vec<RTCIceServer> = ice
            .into_iter()
            .map(|s| RTCIceServer {
                urls: s.urls.into_iter().filter(|u| u.starts_with("stun:") || u.ends_with("transport=udp")).collect(),
                username: s.username,
                credential: s.credential,
            })
            .filter(|s| !s.urls.is_empty())
            .collect();
        log(format!("серверы ICE: {:?}", ice.iter().flat_map(|s| s.urls.clone()).collect::<Vec<_>>()));

        let bind = opts
            .bind
            .or_else(|| local_ip_towards(server.host()))
            .ok_or_else(|| Error::Net("не найден локальный адрес".into()))?;
        let (tx, rx) = mpsc::unbounded_channel();
        forward_events(events, tx.clone());

        let mut e = Self {
            report: Report { role: role(&opts), ..Default::default() },
            prof,
            token: sess.token.clone(),
            password: password.to_owned(),
            server,
            ws,
            ice,
            bind,
            peer_id,
            trust,
            online_since: (!online.is_empty()).then(Instant::now),
            online,
            conns: HashMap::new(),
            retry_at: HashMap::new(),
            tx,
            rx,
            guard: ReplayGuard::default(),
            outgoing: HashMap::new(),
            incoming: HashMap::new(),
            started: Instant::now(),
            done_at: None,
            opts,
        };
        e.load_work()?;
        // Счётчики с учётом прошлых запусков (после перезапуска работа продолжается).
        for m in e.prof.store.messages(&e.opts.peer, None, 100_000)? {
            if m.outgoing {
                e.report.messages_sent += 1;
                if matches!(m.status, MsgStatus::Delivered | MsgStatus::Read) {
                    e.report.messages_delivered += 1;
                }
            } else {
                e.report.messages_received += 1;
            }
        }
        Ok(e)
    }

    /// Переподключение к серверу с паузами 1…60 с; если сеанс недействителен — вход заново.
    async fn reconnect_ws(&mut self) -> Result<()> {
        for attempt in 0..30u32 {
            tokio::time::sleep(netlyro_core::client::backoff(attempt)).await;
            match self.server.connect_ws(&self.token).await {
                Ok((ws, _auth, events)) => {
                    self.ws = ws;
                    forward_events(events, self.tx.clone());
                    let online = self.ws.presence_sub(std::slice::from_ref(&self.peer_id)).await?;
                    self.online = serde_json::from_value(online[&self.peer_id].clone()).unwrap_or_default();
                    log(format!("связь с сервером восстановлена (попытка {})", attempt + 1));
                    return Ok(());
                }
                Err(Error::Api { code, .. }) if code == "unauthorized" => {
                    let s = self.server.login(&self.prof.login, &self.password, &self.prof.dev).await?;
                    self.token = s.token;
                }
                Err(e) => log(format!("переподключение: {e}")),
            }
        }
        Err(Error::Net("сервер недоступен".into()))
    }

    fn check_trust(prof: &Profile, login: &str, u: &Value) -> Result<ContactTrust> {
        let (key, list, sig) = (
            u["account_key"].as_str().unwrap_or_default(),
            u["list"].as_str().unwrap_or_default(),
            u["sig"].as_str().unwrap_or_default(),
        );
        let t = match prof.store.contact(login)? {
            Some(mut t) => {
                match t.update(key, list, sig) {
                    TrustEvent::NoChange => {}
                    TrustEvent::DevicesChanged { added, removed } => {
                        log(format!("устройства собеседника: +{added:?} −{removed:?}"))
                    }
                    ev => return Err(Error::Invalid(format!("доверие к собеседнику: {ev:?}"))),
                }
                t
            }
            None => ContactTrust::first_use(login, key, list, sig, None)?,
        };
        prof.store.save_contact(&t, login, now_ms())?;
        Ok(t)
    }

    /// Незавершённые передачи из базы и новая работа из параметров.
    fn load_work(&mut self) -> Result<()> {
        // Сообщения.
        if self.opts.send_messages > 0 && self.prof.store.kv_get("messages_created")?.is_none() {
            for i in 0..self.opts.send_messages {
                let id = netlyro_core::util::random_id(16);
                let m = StoredMessage {
                    id: id.clone(),
                    chat: self.opts.peer.clone(),
                    sender: self.prof.login.clone(),
                    sender_device: self.prof.dev.id.clone(),
                    outgoing: true,
                    ts: now_ms(),
                    received_at: now_ms(),
                    kind: kind::MSG.into(),
                    body: format!("Привет! Сообщение №{} из {}", i + 1, self.opts.send_messages),
                    status: MsgStatus::Queued,
                    delivered_at: None,
                    read_at: None,
                };
                self.prof.store.insert_message(&m)?;
                for d in &self.trust.devices {
                    self.prof.store.outbox_add(&id, &self.opts.peer, &d.id, now_ms())?;
                }
            }
            self.prof.store.kv_put("messages_created", b"1")?;
        }
        // Исходящий файл.
        if let Some(path) = self.opts.send_file.clone() {
            let key = format!("out:{}", path.display());
            let out = match self.prof.store.kv_get(&key)? {
                Some(v) => serde_json::from_slice::<OutgoingFile>(&v)?,
                None => {
                    log(format!("подготовка файла {} …", path.display()));
                    let o = OutgoingFile::prepare(&path, "application/octet-stream")?;
                    self.prof.store.kv_put(&key, &serde_json::to_vec(&o)?)?;
                    o
                }
            };
            let done = self.prof.store.kv_get(&format!("outdone:{}", out.offer.id))?.is_some();
            log(format!(
                "файл к отправке: {} байт, {} кусков{}",
                out.offer.size,
                out.offer.chunks,
                if done { " (уже доставлен)" } else { "" }
            ));
            self.outgoing
                .insert(out.offer.id.clone(), Outgoing { file: out, acked: false, done, dc: None, started: None });
        }
        // Входящие незавершённые.
        if let Some(v) = self.prof.store.kv_get("incoming")? {
            let offers: Vec<FileOffer> = serde_json::from_slice(&v)?;
            for o in offers {
                let done = self.prof.store.kv_get(&format!("indone:{}", o.id))?.is_some();
                self.incoming.insert(o.id.clone(), Incoming { offer: o, ready: None, done });
            }
        }
        Ok(())
    }

    fn save_incoming(&self) -> Result<()> {
        let offers: Vec<&FileOffer> = self.incoming.values().map(|i| &i.offer).collect();
        self.prof.store.kv_put("incoming", &serde_json::to_vec(&offers)?)
    }

    fn has_work(&self) -> bool {
        let outbox = self
            .trust
            .devices
            .iter()
            .any(|d| self.prof.store.outbox_for(&d.id).map(|v| !v.is_empty()).unwrap_or(false));
        outbox || self.outgoing.values().any(|o| !o.done) || self.incoming.values().any(|i| !i.done)
    }

    fn finished(&self) -> bool {
        let sent_ok = self.report.messages_delivered >= self.report.messages_sent
            && self.outgoing.values().all(|o| o.done)
            && !self
                .trust
                .devices
                .iter()
                .any(|d| self.prof.store.outbox_for(&d.id).map(|v| !v.is_empty()).unwrap_or(true));
        let recv_ok = self.report.messages_received >= self.opts.expect_messages
            && (!self.opts.expect_file || (!self.incoming.is_empty() && self.incoming.values().all(|i| i.done)));
        sent_ok && recv_ok
    }

    /// Главный цикл: до выполнения всей работы или до тайм-аута.
    pub async fn run(mut self) -> Report {
        let deadline = Instant::now() + self.opts.timeout;
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                ev = self.rx.recv() => {
                    let Some(ev) = ev else { break };
                    if let Err(e) = self.handle(ev).await {
                        log(format!("ошибка: {e}"));
                    }
                }
                _ = tick.tick() => {
                    if let Err(e) = self.on_tick().await {
                        log(format!("ошибка: {e}"));
                    }
                }
            }
            if self.finished() {
                // Даём собеседнику получить последние подтверждения.
                let at = *self.done_at.get_or_insert_with(Instant::now);
                if at.elapsed() > Duration::from_secs(3) {
                    self.report.ok = true;
                    break;
                }
            }
            if Instant::now() > deadline {
                self.report.error = Some("тайм-аут".into());
                break;
            }
        }
        for dev in self.conns.keys().cloned().collect::<Vec<_>>() {
            self.refresh_pair(&dev).await;
        }
        for c in self.conns.values() {
            let _ = c.pc.close().await;
        }
        let _ = self.prof.save_olm();
        self.ws.close().await;
        self.report.seconds = self.started.elapsed().as_secs_f64();
        self.report
    }

    async fn on_tick(&mut self) -> Result<()> {
        // Соединения, которые не установились или упали.
        let mut drop_list = vec![];
        for (dev, c) in &self.conns {
            let stuck = !c.connected && c.started.elapsed() > Duration::from_secs(CONNECT_TIMEOUT_SECS);
            let broken = c.bad_since.is_some_and(|t| t.elapsed() > Duration::from_secs(5));
            if stuck || broken {
                drop_list.push((dev.clone(), if stuck { "не установилось" } else { "оборвалось" }));
            }
        }
        for (dev, why) in drop_list {
            log(format!("соединение с {dev} {why} — закрываю"));
            self.close_conn(&dev, why).await;
        }
        // Новое соединение, если есть работа и собеседник в сети.
        if self.has_work() {
            for dev in self.online.clone() {
                if self.conns.contains_key(&dev) || self.trust.device(&dev).is_none() {
                    continue;
                }
                if self.retry_at.get(&dev).is_some_and(|t| Instant::now() < *t) {
                    continue;
                }
                // Вежливая сторона даёт другой начать первой — меньше встречных вызовов.
                let polite = is_polite(&self.prof.dev.id, &dev);
                if polite && self.online_since.is_some_and(|t| t.elapsed() < Duration::from_millis(1500)) {
                    continue;
                }
                self.retry_at.insert(dev.clone(), Instant::now() + Duration::from_secs(2));
                self.connect(&dev).await?;
            }
        }
        Ok(())
    }

    /// Уточнить пару кандидатов в отчёте (выбранная пара могла смениться после установления).
    async fn refresh_pair(&mut self, dev: &str) {
        let Some(c) = self.conns.get(dev) else { return };
        let (local, remote) = selected_pair(&c.pc).await;
        if let Some(r) = self.report.connections.iter_mut().rev().find(|r| r.conn == c.id)
            && local != "?"
        {
            r.local = local;
            r.remote = remote;
        }
    }

    async fn close_conn(&mut self, dev: &str, reason: &str) {
        self.refresh_pair(dev).await;
        if let Some(c) = self.conns.remove(dev) {
            let _ = self.send_signal(dev, kind::RTC_CLOSE, &RtcBody::close(&c.id, reason)).await;
            let _ = c.pc.close().await;
        }
        for o in self.outgoing.values_mut() {
            o.dc = None;
        }
        self.retry_at.insert(dev.to_owned(), Instant::now() + Duration::from_secs(1));
    }

    fn device(&self, dev: &str) -> Result<ListedDevice> {
        self.trust
            .device(dev)
            .cloned()
            .ok_or_else(|| Error::Invalid(format!("устройство {dev} не из подписанного списка")))
    }

    /// Olm-сессия с устройством: если нет — одноразовый ключ с сервера.
    async fn ensure_session(&mut self, dev: &str) -> Result<()> {
        let d = self.device(dev)?;
        let curve = parse_curve(&d.curve)?;
        if !self.prof.sessions.has_session(&curve) {
            let keys = self.ws.claim_keys(&[dev.to_owned()]).await?;
            let otk = keys.get(dev).ok_or_else(|| Error::NoSession(dev.into()))?;
            self.prof.sessions.create_outbound(&self.prof.dev, &curve, otk)?;
        }
        Ok(())
    }

    fn envelope(&self, dev: &str, k: &str, body: Value) -> Envelope {
        Envelope::new(&self.prof.login, &self.prof.dev.id, &self.opts.peer, dev, now_ms(), k, body)
    }

    async fn send_signal(&mut self, dev: &str, k: &str, body: &RtcBody) -> Result<()> {
        self.send_signal_to(dev, k, body).await.map(|_| ())
    }

    /// Отправить сигнализацию; `Ok(false)` — сервер ответил, что устройство не в сети.
    async fn send_signal_to(&mut self, dev: &str, k: &str, body: &RtcBody) -> Result<bool> {
        self.ensure_session(dev).await?;
        let env = self.envelope(dev, k, serde_json::to_value(body)?);
        let d = self.device(dev)?;
        let w = seal(&mut self.prof.sessions, &d, &env)?;
        self.prof.save_olm()?;
        let delivered = self.ws.signal(dev, &encode_signal(&w)).await?;
        if !delivered {
            log(format!("{dev} не в сети"));
        }
        Ok(delivered)
    }

    async fn send_dc(&mut self, dev: &str, k: &str, body: Value) -> Result<()> {
        self.ensure_session(dev).await?;
        let env = self.envelope(dev, k, body);
        let d = self.device(dev)?;
        let w = seal(&mut self.prof.sessions, &d, &env)?;
        self.prof.save_olm()?;
        let dc = self
            .conns
            .get(dev)
            .and_then(|c| c.msg.clone().filter(|_| c.msg_open))
            .ok_or_else(|| Error::Net("канал msg не открыт".into()))?;
        dc.send_text(&encode_msg_frame(&w)).await.map_err(net_err)
    }

    async fn new_pc(&self, dev: &str, conn: &str) -> Result<Arc<dyn PeerConnection>> {
        let policy = if self.opts.relay_only { RTCIceTransportPolicy::Relay } else { RTCIceTransportPolicy::All };
        let cfg =
            RTCConfigurationBuilder::new().with_ice_servers(self.ice.clone()).with_ice_transport_policy(policy).build();
        // mDNS не нужен: адреса кандидатов передаются как есть (и в изолированных сетях CI нет
        // маршрута для многоадресной рассылки).
        // TURN — запасной путь: даём прямым парам и паре через STUN 5 секунд, прежде чем согласиться
        // на ретрансляцию (по умолчанию в webrtc-rs — 2 секунды, и за NAT он нередко выбирает TURN раньше,
        // чем успевает «пробиться» прямой путь).
        let settings = SettingEngineBuilder::new()
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .with_relay_acceptance_min_wait(Some(Duration::from_secs(5)))
            .build();
        let pc = PeerConnectionBuilder::new()
            .with_configuration(cfg)
            .with_setting_engine(settings)
            .with_handler(Arc::new(Handler { dev: dev.to_owned(), conn: conn.to_owned(), tx: self.tx.clone() }))
            .with_udp_addrs(vec![format!("{}:0", self.bind)])
            .build()
            .await
            .map_err(net_err)?;
        Ok(Arc::new(pc))
    }

    /// Начать соединение: канал msg, offer.
    async fn connect(&mut self, dev: &str) -> Result<()> {
        let conn = new_conn_id();
        log(format!("соединяюсь с {dev} (соединение {conn})"));
        let pc = self.new_pc(dev, &conn).await?;
        let msg = pc.create_data_channel(MSG_CHANNEL, Some(RTCDataChannelInit::default())).await.map_err(net_err)?;
        self.spawn_msg_poll(dev, &conn, msg.clone());
        let offer = pc.create_offer(None).await.map_err(net_err)?;
        pc.set_local_description(offer.clone()).await.map_err(net_err)?;
        self.conns.insert(
            dev.to_owned(),
            Conn {
                id: conn.clone(),
                pc,
                offerer: true,
                msg: Some(msg),
                msg_open: false,
                started: Instant::now(),
                connected: false,
                answered: false,
                bad_since: None,
            },
        );
        if !self.send_signal_to(dev, kind::RTC_OFFER, &RtcBody::sdp(&conn, &offer.sdp)).await? {
            // Offer не дошёл — незачем 30 секунд ждать соединения, которого не будет: собеседник
            // начнёт сам, когда вернётся в сеть, или мы повторим попытку.
            if let Some(c) = self.conns.remove(dev) {
                let _ = c.pc.close().await;
            }
            self.retry_at.insert(dev.to_owned(), Instant::now() + Duration::from_secs(1));
        }
        Ok(())
    }

    fn spawn_msg_poll(&self, dev: &str, conn: &str, dc: Arc<dyn DataChannel>) {
        let (tx, dev, conn) = (self.tx.clone(), dev.to_owned(), conn.to_owned());
        tokio::spawn(async move {
            if matches!(dc.ready_state().await, Ok(RTCDataChannelState::Open)) {
                let _ = tx.send(Ev::MsgOpen { dev: dev.clone(), conn: conn.clone() });
            }
            while let Some(ev) = dc.poll().await {
                match ev {
                    DataChannelEvent::OnOpen => {
                        let _ = tx.send(Ev::MsgOpen { dev: dev.clone(), conn: conn.clone() });
                    }
                    DataChannelEvent::OnMessage(m) => {
                        let text = String::from_utf8_lossy(&m.data).into_owned();
                        let _ = tx.send(Ev::MsgText { dev: dev.clone(), conn: conn.clone(), text });
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
            let _ = tx.send(Ev::MsgClosed { dev, conn });
        });
    }

    async fn handle(&mut self, ev: Ev) -> Result<()> {
        match ev {
            Ev::Server(v) => self.on_server(v).await,
            Ev::Ice { dev, conn, cand } => {
                if self.conns.get(&dev).is_some_and(|c| c.id == conn) {
                    log(format!("свой кандидат: {}", short_candidate(&cand.candidate)));
                    self.send_signal(&dev, kind::RTC_ICE, &RtcBody::ice(&conn, cand)).await?;
                }
                Ok(())
            }
            Ev::PcState { dev, conn, state } => self.on_pc_state(&dev, &conn, state).await,
            Ev::Channel { dev, conn, dc } => self.on_channel(&dev, &conn, dc).await,
            Ev::MsgOpen { dev, conn } => self.on_msg_open(&dev, &conn).await,
            Ev::MsgText { dev, conn, text } => {
                if self.conns.get(&dev).is_some_and(|c| c.id == conn) {
                    let w = decode_msg_frame(&text)?;
                    self.on_envelope(&dev, &w).await?;
                }
                Ok(())
            }
            Ev::MsgClosed { dev, conn } => {
                if let Some(c) = self.conns.get_mut(&dev)
                    && c.id == conn
                {
                    c.msg_open = false;
                    c.bad_since.get_or_insert_with(Instant::now);
                }
                Ok(())
            }
            Ev::SendEnded { id, result } => {
                match result {
                    Ok(n) => log(format!("файл {id}: отправлено кусков {n}, жду проверки получателем")),
                    Err(e) => log(format!("файл {id}: отправка прервана ({e}) — продолжим после переподключения")),
                }
                Ok(())
            }
            Ev::RecvEnded { id, result } => self.on_recv_ended(&id, result).await,
        }
    }

    async fn on_server(&mut self, v: Value) -> Result<()> {
        match v["t"].as_str().unwrap_or_default() {
            "presence" if v["user"] == self.peer_id.as_str() => {
                self.online = serde_json::from_value(v["devices"].clone()).unwrap_or_default();
                log(format!("собеседник в сети: {:?}", self.online));
                // Устройство переподключилось к серверу: сигнализация, отправленная ему до этого, могла
                // потеряться — неустановленные соединения начинаем заново.
                let stale: Vec<String> =
                    self.conns.iter().filter(|(_, c)| !c.connected).map(|(d, _)| d.clone()).collect();
                for d in stale {
                    if let Some(c) = self.conns.remove(&d) {
                        log(format!("соединение {} ещё не установлено — начну заново", c.id));
                        let _ = c.pc.close().await;
                    }
                    self.retry_at.remove(&d);
                }
                if self.online.is_empty() {
                    self.online_since = None;
                } else {
                    self.online_since.get_or_insert_with(Instant::now);
                }
            }
            "signal" => {
                let from_device = v["from_device"].as_str().unwrap_or_default().to_owned();
                if v["from"] != self.peer_id.as_str() || self.trust.device(&from_device).is_none() {
                    log(format!("сигнализация от неизвестного устройства {from_device} — отброшена"));
                    return Ok(());
                }
                let w = decode_signal(v["data"].as_str().unwrap_or_default())?;
                self.on_envelope(&from_device, &w).await?;
            }
            "devices.changed" => {
                let u = self.ws.user_by_id(&self.peer_id).await?;
                self.trust = Self::check_trust(&self.prof, &self.opts.peer, &u)?;
            }
            "disconnected" => {
                log(format!("связь с сервером потеряна: {}", v["reason"]));
                self.reconnect_ws().await?;
            }
            "closed" => log(format!("сервер закрыл сеанс: {}", v["reason"])),
            _ => {}
        }
        Ok(())
    }

    /// Расшифровать конверт от устройства собеседника (сигнализация или канал msg).
    async fn on_envelope(&mut self, dev: &str, w: &netlyro_core::sessions::WireOlm) -> Result<()> {
        let from = self.device(dev)?;
        let login = self.prof.login.clone();
        let env = open(
            &mut self.prof.sessions,
            Me { login: &login, device: &mut self.prof.dev },
            &self.opts.peer,
            &from,
            w,
            &mut self.guard,
            now_ms(),
        );
        self.prof.save_olm()?;
        let env = env?;
        let body = env.body.clone();
        match env.kind.as_str() {
            kind::RTC_OFFER | kind::RTC_ANSWER | kind::RTC_ICE | kind::RTC_CLOSE => {
                let b: RtcBody = serde_json::from_value(body)?;
                self.on_rtc(dev, &env.kind, b).await
            }
            kind::MSG => {
                let id = body["id"].as_str().unwrap_or_default().to_owned();
                let m = StoredMessage {
                    id: id.clone(),
                    chat: self.opts.peer.clone(),
                    sender: env.from_user.clone(),
                    sender_device: env.from_device.clone(),
                    outgoing: false,
                    ts: env.ts,
                    received_at: now_ms(),
                    kind: kind::MSG.into(),
                    body: body["text"].as_str().unwrap_or_default().to_owned(),
                    status: MsgStatus::Delivered,
                    delivered_at: Some(now_ms()),
                    read_at: None,
                };
                if self.prof.store.insert_message(&m)? {
                    self.report.messages_received += 1;
                    log(format!("сообщение: «{}»", m.body));
                }
                self.send_dc(dev, kind::RECEIPT, json!({"ids": [id]})).await
            }
            kind::RECEIPT => {
                for id in body["ids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    let before = self.prof.store.message(id)?.map(|m| m.status);
                    self.prof.store.mark_delivered(id, now_ms())?;
                    self.prof.store.outbox_done(id, dev)?;
                    if before.is_some_and(|s| s != MsgStatus::Delivered && s != MsgStatus::Read) {
                        self.report.messages_delivered += 1;
                    }
                }
                Ok(())
            }
            kind::FILE_OFFER => self.on_file_offer(dev, serde_json::from_value(body)?).await,
            file_kind::ACCEPT | file_kind::RESUME => {
                let c: FileControl = serde_json::from_value(body)?;
                self.start_sending(dev, &c.id, c.from.unwrap_or(0)).await
            }
            file_kind::DONE => {
                let c: FileControl = serde_json::from_value(body)?;
                if let Some(o) = self.outgoing.get_mut(&c.id) {
                    o.done = true;
                    if let Some(dc) = o.dc.take() {
                        let _ = dc.close().await;
                    }
                    self.prof.store.kv_put(&format!("outdone:{}", c.id), b"1")?;
                    let tail = o
                        .started
                        .map(|(t, from)| format!(", отправка с куска {from} заняла {:.1} с", t.elapsed().as_secs_f64()))
                        .unwrap_or_default();
                    log(format!(
                        "файл {}: получатель проверил SHA-256 — {}{tail}",
                        c.id,
                        if c.ok == Some(true) { "совпал" } else { "НЕ совпал" }
                    ));
                    if c.ok != Some(true) {
                        self.report.error = Some("получатель сообщил о несовпадении файла".into());
                    }
                }
                Ok(())
            }
            file_kind::CANCEL | file_kind::REJECT => {
                let c: FileControl = serde_json::from_value(body)?;
                log(format!("файл {}: отменён ({:?})", c.id, c.reason));
                self.report.error = Some(format!("передача отменена: {:?}", c.reason));
                Ok(())
            }
            other => {
                log(format!("неизвестный конверт {other}"));
                Ok(())
            }
        }
    }

    async fn on_rtc(&mut self, dev: &str, k: &str, b: RtcBody) -> Result<()> {
        match k {
            kind::RTC_OFFER => {
                // Наш offer без ответа дольше 3 секунд, скорее всего, потерян (например, собеседник
                // переподключался к серверу) — такое соединение не мешает принять встречное.
                let current = self
                    .conns
                    .get(dev)
                    .filter(|c| c.answered || c.connected || c.started.elapsed() < Duration::from_secs(3))
                    .map(|c| (c.id.clone(), c.connected));
                let action =
                    on_offer(&self.prof.dev.id, dev, current.as_ref().map(|(c, ok)| (c.as_str(), *ok)), &b.conn);
                log(format!("offer {} от {dev}: {action:?}", b.conn));
                let sdp = b.sdp.ok_or_else(|| Error::Invalid("offer без SDP".into()))?;
                let pc = match action {
                    OfferAction::Ignore => return Ok(()),
                    OfferAction::Renegotiate => self.conns[dev].pc.clone(),
                    OfferAction::Accept | OfferAction::YieldAndAccept => {
                        if let Some(old) = self.conns.remove(dev) {
                            let _ = old.pc.close().await;
                        }
                        let pc = self.new_pc(dev, &b.conn).await?;
                        self.conns.insert(
                            dev.to_owned(),
                            Conn {
                                id: b.conn.clone(),
                                pc: pc.clone(),
                                offerer: false,
                                msg: None,
                                msg_open: false,
                                started: Instant::now(),
                                connected: false,
                                answered: true,
                                bad_since: None,
                            },
                        );
                        pc
                    }
                };
                pc.set_remote_description(RTCSessionDescription::offer(sdp).map_err(net_err)?)
                    .await
                    .map_err(net_err)?;
                let answer = pc.create_answer(None).await.map_err(net_err)?;
                pc.set_local_description(answer.clone()).await.map_err(net_err)?;
                self.send_signal(dev, kind::RTC_ANSWER, &RtcBody::sdp(&b.conn, &answer.sdp)).await
            }
            kind::RTC_ANSWER => {
                let Some(c) = self.conns.get_mut(dev).filter(|c| c.id == b.conn && c.offerer) else { return Ok(()) };
                c.answered = true;
                let sdp = b.sdp.ok_or_else(|| Error::Invalid("answer без SDP".into()))?;
                c.pc.set_remote_description(RTCSessionDescription::answer(sdp).map_err(net_err)?).await.map_err(net_err)
            }
            kind::RTC_ICE => {
                let (Some(c), Some(cand)) = (self.conns.get(dev).filter(|c| c.id == b.conn), b.candidate) else {
                    return Ok(());
                };
                let init = RTCIceCandidateInit {
                    candidate: cand.candidate,
                    sdp_mid: cand.sdp_mid,
                    sdp_mline_index: cand.sdp_mline_index,
                    username_fragment: cand.username_fragment,
                    ..Default::default()
                };
                log(format!("кандидат собеседника: {}", short_candidate(&init.candidate)));
                if let Err(e) = c.pc.add_ice_candidate(init).await {
                    log(format!("кандидат ICE не принят: {e}"));
                }
                Ok(())
            }
            kind::RTC_CLOSE => {
                if self.conns.get(dev).is_some_and(|c| c.id == b.conn) {
                    log(format!("собеседник закрыл соединение {}: {:?}", b.conn, b.reason));
                    if let Some(c) = self.conns.remove(dev) {
                        let _ = c.pc.close().await;
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    async fn on_pc_state(&mut self, dev: &str, conn: &str, state: RTCPeerConnectionState) -> Result<()> {
        let Some(c) = self.conns.get_mut(dev).filter(|c| c.id == conn) else { return Ok(()) };
        log(format!("соединение {conn}: {state}"));
        match state {
            RTCPeerConnectionState::Connected => {
                c.bad_since = None;
                if !c.connected {
                    c.connected = true;
                    let ms = c.started.elapsed().as_millis();
                    let (local, remote) = selected_pair(&c.pc).await;
                    log(format!("установлено за {ms} мс: пара кандидатов {local} ↔ {remote}"));
                    self.report.connections.push(ConnReport {
                        conn: conn.to_owned(),
                        offerer: c.offerer,
                        local,
                        remote,
                        connect_ms: ms,
                    });
                }
            }
            RTCPeerConnectionState::Disconnected => {
                c.bad_since.get_or_insert_with(Instant::now);
            }
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                c.bad_since = Some(Instant::now() - Duration::from_secs(10));
            }
            _ => {}
        }
        Ok(())
    }

    async fn on_channel(&mut self, dev: &str, conn: &str, dc: Arc<dyn DataChannel>) -> Result<()> {
        if !self.conns.get(dev).is_some_and(|c| c.id == conn) {
            let _ = dc.close().await;
            return Ok(());
        }
        let label = dc.label().await.map_err(net_err)?;
        if label == MSG_CHANNEL {
            if let Some(c) = self.conns.get_mut(dev) {
                c.msg = Some(dc.clone());
            }
            self.spawn_msg_poll(dev, conn, dc);
            return Ok(());
        }
        let Some(id) = file_id_from_label(&label).map(str::to_owned) else {
            let _ = dc.close().await;
            return Ok(());
        };
        let Some(inc) = self.incoming.get_mut(&id).filter(|i| !i.done) else {
            log(format!("канал для неизвестного файла {id} — закрываю"));
            let _ = dc.close().await;
            return Ok(());
        };
        let file = match inc.ready.take() {
            Some(f) => f,
            None => IncomingFile::open(&self.opts.download, &inc.offer)?,
        };
        let tx = self.tx.clone();
        tokio::spawn(recv_task(dc, file, tx, id));
        Ok(())
    }

    async fn on_msg_open(&mut self, dev: &str, conn: &str) -> Result<()> {
        let Some(c) = self.conns.get_mut(dev).filter(|c| c.id == conn) else { return Ok(()) };
        if c.msg_open {
            return Ok(());
        }
        c.msg_open = true;
        log(format!("канал msg открыт ({conn})"));
        // Неотправленные сообщения.
        for id in self.prof.store.outbox_for(dev)? {
            if let Some(m) = self.prof.store.message(&id)? {
                self.send_dc(dev, kind::MSG, json!({"id": m.id, "text": m.body})).await?;
                self.prof.store.set_status(&id, MsgStatus::Sent)?;
            }
        }
        // Файлы: предложить новые, продолжить незавершённые входящие.
        let offers: Vec<FileOffer> =
            self.outgoing.values().filter(|o| !o.done && !o.acked).map(|o| o.file.offer.clone()).collect();
        for offer in offers {
            log(format!("предлагаю файл {}", offer.id));
            self.send_dc(dev, kind::FILE_OFFER, serde_json::to_value(&offer)?).await?;
        }
        let resume: Vec<String> = self.incoming.iter().filter(|(_, i)| !i.done).map(|(id, _)| id.clone()).collect();
        for id in resume {
            self.request_file(dev, &id).await?;
        }
        Ok(())
    }

    /// Получатель: открыть `.part` и попросить отправку с нужного куска.
    async fn request_file(&mut self, dev: &str, id: &str) -> Result<()> {
        let Some(inc) = self.incoming.get_mut(id) else { return Ok(()) };
        let f = IncomingFile::open(&self.opts.download, &inc.offer)?;
        let from = f.next_index();
        inc.ready = Some(f);
        if from == 0 {
            log(format!("файл {id}: принимаю"));
            self.send_dc(dev, file_kind::ACCEPT, serde_json::to_value(FileControl::id(id))?).await
        } else {
            log(format!("файл {id}: продолжаю с куска {from}"));
            let mut c = FileControl::id(id);
            c.from = Some(from);
            self.send_dc(dev, file_kind::RESUME, serde_json::to_value(c)?).await
        }
    }

    async fn on_file_offer(&mut self, dev: &str, offer: FileOffer) -> Result<()> {
        if !self.opts.expect_file {
            let mut c = FileControl::id(&offer.id);
            c.reason = Some("не жду файлов".into());
            return self.send_dc(dev, file_kind::REJECT, serde_json::to_value(c)?).await;
        }
        offer.cipher()?; // проверка полей
        let id = offer.id.clone();
        if let Some(i) = self.incoming.get(&id) {
            if i.done {
                let mut c = FileControl::id(&id);
                c.ok = Some(true);
                return self.send_dc(dev, file_kind::DONE, serde_json::to_value(c)?).await;
            }
        } else {
            log(format!("предложен файл «{}», {} байт", offer.name, offer.size));
            self.incoming.insert(id.clone(), Incoming { offer, ready: None, done: false });
            self.save_incoming()?;
        }
        self.request_file(dev, &id).await
    }

    async fn start_sending(&mut self, dev: &str, id: &str, from: u64) -> Result<()> {
        let Some(o) = self.outgoing.get_mut(id) else {
            log(format!("просьба о неизвестном файле {id}"));
            return Ok(());
        };
        o.acked = true;
        if o.done {
            return Ok(());
        }
        let reader = match o.file.reader(from) {
            Ok(r) => r,
            Err(e) => {
                let mut c = FileControl::id(id);
                c.reason = Some(format!("файл изменился: {e}"));
                return self.send_dc(dev, file_kind::CANCEL, serde_json::to_value(c)?).await;
            }
        };
        let pc = self.conns.get(dev).map(|c| c.pc.clone()).ok_or_else(|| Error::Net("нет соединения".into()))?;
        if let Some(old) = o.dc.take() {
            let _ = old.close().await;
        }
        let dc = pc
            .create_data_channel(&file_channel_label(id), Some(RTCDataChannelInit::default()))
            .await
            .map_err(net_err)?;
        o.dc = Some(dc.clone());
        o.started = Some((Instant::now(), from));
        log(format!("файл {id}: отправка с куска {from} из {}", reader.total()));
        tokio::spawn(send_task(dc, reader, self.tx.clone(), id.to_owned()));
        Ok(())
    }

    async fn on_recv_ended(&mut self, id: &str, r: RecvResult) -> Result<()> {
        let dev = self.conns.keys().next().cloned();
        let Some(inc) = self.incoming.get_mut(id) else { return Ok(()) };
        match r {
            RecvResult::Done { path, bytes, secs, from } => {
                inc.done = true;
                self.prof.store.kv_put(&format!("indone:{id}"), b"1")?;
                let mbit = bytes as f64 * 8.0 / secs.max(0.001) / 1e6;
                log(format!(
                    "файл {id}: получен и проверен ({bytes} байт за {secs:.1} с, {mbit:.0} Мбит/с) → {}",
                    path.display()
                ));
                self.report.file = Some(FileReport {
                    name: inc.offer.name.clone(),
                    size: inc.offer.size,
                    resumed_from_chunk: from,
                    bytes_this_run: bytes,
                    seconds: secs,
                    mbit_s: mbit,
                    verified: true,
                    path: Some(path.display().to_string()),
                });
                if let Some(dev) = dev {
                    let mut c = FileControl::id(id);
                    c.ok = Some(true);
                    self.send_dc(&dev, file_kind::DONE, serde_json::to_value(c)?).await?;
                }
            }
            RecvResult::Failed(e) => {
                log(format!("файл {id}: ошибка приёма — {e}"));
                inc.done = true;
                self.report.error = Some(e.clone());
                if let Some(dev) = dev {
                    let mut c = FileControl::id(id);
                    c.ok = Some(false);
                    c.reason = Some(e);
                    let _ = self.send_dc(&dev, file_kind::DONE, serde_json::to_value(c)?).await;
                }
            }
            RecvResult::Interrupted { next } => {
                log(format!("файл {id}: канал закрылся на куске {next} — продолжим после переподключения"));
            }
        }
        Ok(())
    }
}

fn role(o: &Opts) -> String {
    match (o.send_file.is_some() || o.send_messages > 0, o.expect_file || o.expect_messages > 0) {
        (true, true) => "отправитель и получатель",
        (true, false) => "отправитель",
        (false, true) => "получатель",
        _ => "наблюдатель",
    }
    .to_owned()
}

/// Типы выбранной пары кандидатов (host, srflx, prflx, relay).
async fn selected_pair(pc: &Arc<dyn PeerConnection>) -> (String, String) {
    let report = pc.get_stats(Instant::now(), StatsSelector::None).await;
    // webrtc-rs хранит кандидатов под идентификаторами «RTCLocalIceCandidate_…» и «RTCRemoteIceCandidate_…».
    let typ = |prefix: &str, id: &str| match report.get(&format!("{prefix}{id}")).or_else(|| report.get(id)) {
        Some(RTCStatsReportEntry::LocalCandidate(c)) | Some(RTCStatsReportEntry::RemoteCandidate(c)) => {
            Some(c.candidate_type.to_string())
        }
        _ => None,
    };
    let mut best: Option<(String, String, u64)> = None;
    for e in report.iter() {
        if let RTCStatsReportEntry::IceCandidatePair(p) = e
            && p.nominated
        {
            let local = typ("RTCLocalIceCandidate_", &p.local_candidate_id).unwrap_or_else(|| "?".into());
            // Кандидат, узнанный из проверок связности (не из сигнализации), — peer-reflexive.
            let remote = typ("RTCRemoteIceCandidate_", &p.remote_candidate_id).unwrap_or_else(|| "prflx".into());
            let bytes = p.bytes_sent + p.bytes_received;
            if best.as_ref().is_none_or(|b| bytes >= b.2) {
                best = Some((local, remote, bytes));
            }
        }
    }
    best.map(|b| (b.0, b.1)).unwrap_or_else(|| ("?".into(), "?".into()))
}

async fn send_task(
    dc: Arc<dyn DataChannel>,
    mut reader: netlyro_core::transfer::ChunkReader,
    tx: mpsc::UnboundedSender<Ev>,
    id: String,
) {
    // События канала нужно вычитывать постоянно, иначе встанет драйвер соединения.
    let (open_tx, open_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let dc = dc.clone();
        tokio::spawn(async move {
            let mut open_tx = Some(open_tx);
            if matches!(dc.ready_state().await, Ok(RTCDataChannelState::Open))
                && let Some(t) = open_tx.take()
            {
                let _ = t.send(());
            }
            while let Some(ev) = dc.poll().await {
                match ev {
                    DataChannelEvent::OnOpen => {
                        if let Some(t) = open_tx.take() {
                            let _ = t.send(());
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
        });
    }
    let result = async {
        tokio::time::timeout(Duration::from_secs(20), open_rx)
            .await
            .map_err(|_| "канал файла не открылся".to_owned())?
            .map_err(|_| "канал файла закрыт".to_owned())?;
        let mut n = 0u64;
        while let Some((i, sealed)) = reader.next_chunk().map_err(|e| e.to_string())? {
            // Пауза, пока в канале больше 1 МиБ неподтверждённых данных, — до 256 КиБ. Счётчик опрашивается
            // сам: в webrtc-rs 0.21 уведомления о свободном месте в канале, открытом отвечающей стороной,
            // приходили с опозданием до секунды, и скорость падала до ~1 МБ/с.
            if dc.outstanding_bytes().await.map_err(|e| format!("канал: {e}"))? > BUFFER_HIGH {
                while dc.outstanding_bytes().await.map_err(|e| format!("канал: {e}"))? > BUFFER_LOW {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            let frame = encode_chunk_frame(i, &sealed);
            dc.send(BytesMut::from(&frame[..])).await.map_err(|e| format!("канал: {e}"))?;
            n += 1;
        }
        Ok::<u64, String>(n)
    }
    .await;
    let _ = tx.send(Ev::SendEnded { id, result });
}

async fn recv_task(dc: Arc<dyn DataChannel>, mut file: IncomingFile, tx: mpsc::UnboundedSender<Ev>, id: String) {
    let start = Instant::now();
    let from = file.next_index();
    let start_bytes = file.received_bytes();
    let mut last_log = Instant::now();
    let result = loop {
        let Some(ev) = dc.poll().await else { break RecvResult::Interrupted { next: file.next_index() } };
        match ev {
            DataChannelEvent::OnMessage(m) => {
                let r = decode_chunk_frame(&m.data).and_then(|(i, c)| file.push(i, c));
                if let Err(e) = r {
                    file.discard();
                    break RecvResult::Failed(e.to_string());
                }
                if last_log.elapsed() > Duration::from_secs(5) {
                    last_log = Instant::now();
                    log(format!(
                        "файл {id}: {:.1} из {:.1} МБ",
                        file.received_bytes() as f64 / 1e6,
                        file.total() as f64 * netlyro_core::files::CHUNK_SIZE as f64 / 1e6
                    ));
                }
                if file.is_complete() {
                    let bytes = file.received_bytes() - start_bytes;
                    let secs = start.elapsed().as_secs_f64();
                    break match file.finish() {
                        Ok(path) => RecvResult::Done { path, bytes, secs, from },
                        Err(e) => RecvResult::Failed(e.to_string()),
                    };
                }
            }
            DataChannelEvent::OnClose => break RecvResult::Interrupted { next: file.next_index() },
            _ => {}
        }
    };
    let _ = dc.close().await;
    let _ = tx.send(Ev::RecvEnded { id, result });
}

/// События сервера — в общий цикл.
fn forward_events(mut events: mpsc::Receiver<Value>, tx: mpsc::UnboundedSender<Ev>) {
    tokio::spawn(async move {
        while let Some(v) = events.recv().await {
            if tx.send(Ev::Server(v)).is_err() {
                break;
            }
        }
    });
}

/// «udp 11.0.0.21:50000 srflx» — кратко для журнала.
fn short_candidate(c: &str) -> String {
    let f: Vec<&str> = c.split_whitespace().collect();
    if f.len() >= 8 { format!("{} {}:{} {}", f[2], f[4], f[5], f[7]) } else { c.to_owned() }
}
