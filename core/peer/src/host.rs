//! Хозяин WebRTC для движка ядра на webrtc-rs. Приложения используют libwebrtc (flutter_webrtc) —
//! тот же движок с другим хозяином; здесь — только для испытаний в CI.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use netlyro_core::client::IceServer;
use netlyro_core::engine::{ConnState, EngineHandle, RtcEvent, RtcHost};
use netlyro_core::p2p::{BUFFER_HIGH, BUFFER_LOW, IceCandidate, MSG_CHANNEL};
use netlyro_core::{Error, Result};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind};
use tokio::sync::oneshot;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit, RTCDataChannelState};
use webrtc::media_stream::Track;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
    RTCSessionDescription, RTCStatsReportEntry, SettingEngineBuilder, StatsSelector,
};
use webrtc::rtp_transceiver::RtpSender;

use crate::log;

/// Установленное соединение — для отчёта CI.
#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct ConnReport {
    pub conn: String,
    pub offerer: bool,
    pub local: String,
    pub remote: String,
    pub connect_ms: u128,
}

/// Звук звонка — счётчики для отчёта CI.
#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct AudioReport {
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
}

#[derive(Default)]
struct AudioCounters {
    tx: AtomicU64,
    rx: AtomicU64,
    rx_bytes: AtomicU64,
}

/// Дорожка звонка. Микрофона у тестового клиента нет — он шлёт кадры Opus с тишиной каждые 20 мс
/// (как настоящий кодек при молчании), этого хватает, чтобы проверить путь SRTP в обе стороны.
struct CallMedia {
    track: Arc<TrackLocalStaticSample>,
    sender: Option<Arc<dyn RtpSender>>,
    muted: Arc<AtomicBool>,
    counters: Arc<AudioCounters>,
    sending: bool,
}

/// Кадр Opus с тишиной на 20 мс (CELT, полная полоса).
const OPUS_SILENCE: &[u8] = &[0xF8, 0xFF, 0xFE];

struct Pc {
    pc: Arc<dyn PeerConnection>,
    offerer: bool,
    started: Instant,
    connected: bool,
    channels: HashMap<String, Arc<dyn DataChannel>>,
    open: HashSet<String>,
    waiters: HashMap<String, Vec<oneshot::Sender<()>>>,
    call: Option<CallMedia>,
}

pub struct Host {
    me: Weak<Host>,
    bind: IpAddr,
    engine: OnceLock<EngineHandle>,
    pcs: Mutex<HashMap<String, Pc>>,
    reports: Mutex<Vec<ConnReport>>,
    audio: Mutex<HashMap<String, Arc<AudioCounters>>>,
}

fn net_err(e: impl std::fmt::Display) -> Error {
    Error::Net(e.to_string())
}

/// «udp 11.0.0.21:50000 srflx» — кратко для журнала.
fn short_candidate(c: &str) -> String {
    let f: Vec<&str> = c.split_whitespace().collect();
    if f.len() >= 8 { format!("{} {}:{} {}", f[2], f[4], f[5], f[7]) } else { c.to_owned() }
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

struct Handler {
    host: Weak<Host>,
    conn: String,
}

#[async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, e: RTCPeerConnectionIceEvent) {
        let (Some(host), Ok(init)) = (self.host.upgrade(), e.candidate.to_json()) else { return };
        log(format!("свой кандидат: {}", short_candidate(&init.candidate)));
        let candidate = IceCandidate {
            candidate: init.candidate,
            sdp_mid: init.sdp_mid,
            sdp_mline_index: init.sdp_mline_index,
            username_fragment: init.username_fragment,
        };
        host.emit(RtcEvent::Candidate { conn: self.conn.clone(), candidate });
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let Some(host) = self.host.upgrade() else { return };
        log(format!("соединение {}: {state}", self.conn));
        let st = match state {
            RTCPeerConnectionState::Connected => ConnState::Connected,
            RTCPeerConnectionState::Disconnected => ConnState::Disconnected,
            RTCPeerConnectionState::Failed => ConnState::Failed,
            RTCPeerConnectionState::Closed => ConnState::Closed,
            _ => ConnState::Connecting,
        };
        host.emit(RtcEvent::State { conn: self.conn.clone(), state: st });
        if st == ConnState::Connected {
            host.on_connected(&self.conn).await;
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some(host) = self.host.upgrade() else { return };
        match dc.label().await {
            Ok(label) => host.adopt(&self.conn, &label, dc),
            Err(e) => log(format!("канал без метки: {e}")),
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let Some(host) = self.host.upgrade() else { return };
        let counters = host.audio.lock().unwrap().entry(self.conn.clone()).or_default().clone();
        log(format!("звонок {}: пришла дорожка собеседника", self.conn));
        tokio::spawn(async move {
            while let Some(ev) = track.poll().await {
                match ev {
                    TrackRemoteEvent::OnRtpPacket(p) => {
                        counters.rx.fetch_add(1, Ordering::Relaxed);
                        counters.rx_bytes.fetch_add(p.payload.len() as u64, Ordering::Relaxed);
                    }
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
        });
    }
}

impl Host {
    pub fn new(bind: IpAddr) -> Arc<Self> {
        Arc::new_cyclic(|me| Host {
            me: me.clone(),
            bind,
            engine: OnceLock::new(),
            pcs: Mutex::new(HashMap::new()),
            reports: Mutex::new(vec![]),
            audio: Mutex::new(HashMap::new()),
        })
    }

    /// Счётчики звука звонка по номеру соединения (остаются и после его закрытия).
    pub fn audio_report(&self, conn: &str) -> Option<AudioReport> {
        self.audio.lock().unwrap().get(conn).map(|c| AudioReport {
            tx_packets: c.tx.load(Ordering::Relaxed),
            rx_packets: c.rx.load(Ordering::Relaxed),
            rx_bytes: c.rx_bytes.load(Ordering::Relaxed),
        })
    }

    /// Добавить дорожку звонка в соединение (перед offer или answer — так её точно свяжут с секцией
    /// звука в SDP).
    async fn attach_audio(&self, conn: &str) -> Result<()> {
        let (pc, track) = {
            let pcs = self.pcs.lock().unwrap();
            let p = pcs.get(conn).ok_or_else(|| Error::Net(format!("нет соединения {conn}")))?;
            match &p.call {
                Some(m) if m.sender.is_none() => (p.pc.clone(), m.track.clone()),
                _ => return Ok(()),
            }
        };
        let sender = pc.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await.map_err(net_err)?;
        if let Some(m) = self.pcs.lock().unwrap().get_mut(conn).and_then(|p| p.call.as_mut()) {
            m.sender = Some(sender);
        }
        Ok(())
    }

    /// Соединение звонка установлено: слать кадры каждые 20 мс, пока оно открыто.
    fn start_audio(&self, conn: &str) {
        let (track, sender, muted, counters) = {
            let mut pcs = self.pcs.lock().unwrap();
            let Some(m) = pcs.get_mut(conn).and_then(|p| p.call.as_mut()) else { return };
            let Some(sender) = m.sender.clone() else { return };
            if m.sending {
                return;
            }
            m.sending = true;
            (m.track.clone(), sender, m.muted.clone(), m.counters.clone())
        };
        let me = self.me.clone();
        let conn = conn.to_owned();
        tokio::spawn(async move {
            let pt = match sender.get_parameters().await {
                Ok(p) => p.rtp_parameters.codecs.first().map(|c| c.payload_type),
                Err(e) => {
                    log(format!("звонок {conn}: параметры отправителя: {e}"));
                    None
                }
            };
            let ssrc = track.ssrcs().await.first().copied();
            let (Some(pt), Some(ssrc)) = (pt, ssrc) else {
                log(format!("звонок {conn}: нет кодека или SSRC — звук не отправляется"));
                return;
            };
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tick.tick().await;
                let alive = me.upgrade().is_some_and(|h| h.pcs.lock().unwrap().contains_key(&conn));
                if !alive {
                    break;
                }
                if muted.load(Ordering::Relaxed) {
                    continue;
                }
                let sample = Sample {
                    data: Bytes::from_static(OPUS_SILENCE),
                    duration: Duration::from_millis(20),
                    ..Sample::new(Instant::now())
                };
                match track.sample_writer(ssrc, pt).write_sample(&sample).await {
                    Ok(()) => {
                        counters.tx.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        log(format!("звонок {conn}: звук не отправлен: {e}"));
                        break;
                    }
                }
            }
        });
    }

    pub fn attach(&self, h: EngineHandle) {
        let _ = self.engine.set(h);
    }

    fn emit(&self, ev: RtcEvent) {
        if let Some(h) = self.engine.get() {
            h.rtc_event(ev);
        }
    }

    pub fn reports(&self) -> Vec<ConnReport> {
        self.reports.lock().unwrap().clone()
    }

    /// Уточнить пары в отчёте (выбранная пара могла смениться после установления).
    pub async fn refresh_pairs(&self) {
        let pcs: Vec<(String, Arc<dyn PeerConnection>)> = self
            .pcs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| p.connected)
            .map(|(c, p)| (c.clone(), p.pc.clone()))
            .collect();
        for (conn, pc) in pcs {
            let (local, remote) = selected_pair(&pc).await;
            if local == "?" {
                continue;
            }
            if let Some(r) = self.reports.lock().unwrap().iter_mut().rev().find(|r| r.conn == conn) {
                r.local = local;
                r.remote = remote;
            }
        }
    }

    pub async fn close_all(&self) {
        let pcs: Vec<Arc<dyn PeerConnection>> = self.pcs.lock().unwrap().drain().map(|(_, p)| p.pc).collect();
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    fn pc(&self, conn: &str) -> Result<Arc<dyn PeerConnection>> {
        self.pcs
            .lock()
            .unwrap()
            .get(conn)
            .map(|p| p.pc.clone())
            .ok_or_else(|| Error::Net(format!("нет соединения {conn}")))
    }

    fn channel(&self, conn: &str, label: &str) -> Result<Arc<dyn DataChannel>> {
        self.pcs
            .lock()
            .unwrap()
            .get(conn)
            .and_then(|p| p.channels.get(label).cloned())
            .ok_or_else(|| Error::Net(format!("нет канала {label}")))
    }

    async fn on_connected(&self, conn: &str) {
        let (pc, ms, offerer) = {
            let mut pcs = self.pcs.lock().unwrap();
            let Some(p) = pcs.get_mut(conn) else { return };
            if p.connected {
                return;
            }
            p.connected = true;
            (p.pc.clone(), p.started.elapsed().as_millis(), p.offerer)
        };
        let (local, remote) = selected_pair(&pc).await;
        log(format!("соединение {conn} установлено за {ms} мс: {local} ↔ {remote}"));
        self.reports.lock().unwrap().push(ConnReport {
            conn: conn.to_owned(),
            offerer,
            local: local.clone(),
            remote: remote.clone(),
            connect_ms: ms,
        });
        self.emit(RtcEvent::Pair { conn: conn.to_owned(), local, remote });
        self.start_audio(conn);
    }

    /// Канал (свой или открытый собеседником): запомнить и читать события.
    fn adopt(&self, conn: &str, label: &str, dc: Arc<dyn DataChannel>) {
        {
            let mut pcs = self.pcs.lock().unwrap();
            let Some(p) = pcs.get_mut(conn) else { return };
            p.channels.insert(label.to_owned(), dc.clone());
        }
        let Some(host) = self.me.upgrade() else { return };
        let (conn, label) = (conn.to_owned(), label.to_owned());
        // События канала нужно вычитывать постоянно, иначе встанет драйвер соединения.
        tokio::spawn(async move {
            if matches!(dc.ready_state().await, Ok(RTCDataChannelState::Open)) {
                host.on_open(&conn, &label);
            }
            while let Some(ev) = dc.poll().await {
                match ev {
                    DataChannelEvent::OnOpen => host.on_open(&conn, &label),
                    DataChannelEvent::OnMessage(m) => {
                        if label == MSG_CHANNEL {
                            let text = String::from_utf8_lossy(&m.data).into_owned();
                            host.emit(RtcEvent::Text { conn: conn.clone(), label: label.clone(), text });
                        } else {
                            host.emit(RtcEvent::Binary {
                                conn: conn.clone(),
                                label: label.clone(),
                                data: m.data.to_vec(),
                            });
                        }
                    }
                    DataChannelEvent::OnClose => break,
                    _ => {}
                }
            }
            host.on_closed(&conn, &label, &dc);
        });
    }

    fn on_open(&self, conn: &str, label: &str) {
        let waiters = {
            let mut pcs = self.pcs.lock().unwrap();
            let Some(p) = pcs.get_mut(conn) else { return };
            if !p.open.insert(label.to_owned()) {
                return;
            }
            p.waiters.remove(label).unwrap_or_default()
        };
        for w in waiters {
            let _ = w.send(());
        }
        self.emit(RtcEvent::ChannelOpen { conn: conn.to_owned(), label: label.to_owned() });
    }

    fn on_closed(&self, conn: &str, label: &str, dc: &Arc<dyn DataChannel>) {
        {
            let mut pcs = self.pcs.lock().unwrap();
            let Some(p) = pcs.get_mut(conn) else { return };
            // Канал с той же меткой мог быть открыт заново — закрылся старый.
            if !p.channels.get(label).is_some_and(|c| Arc::ptr_eq(c, dc)) {
                return;
            }
            p.channels.remove(label);
            p.open.remove(label);
            p.waiters.remove(label);
        }
        self.emit(RtcEvent::ChannelClosed { conn: conn.to_owned(), label: label.to_owned() });
    }
}

impl Host {
    async fn build(&self, conn: &str, ice: &[IceServer], relay_only: bool, media: Option<MediaEngine>) -> Result<()> {
        // webrtc-rs: STUN и TURN по UDP (TURN по TCP в тестовом клиенте не нужен).
        let servers: Vec<RTCIceServer> = ice
            .iter()
            .map(|s| RTCIceServer {
                urls: s
                    .urls
                    .iter()
                    .filter(|u| u.starts_with("stun:") || u.ends_with("transport=udp"))
                    .cloned()
                    .collect(),
                username: s.username.clone(),
                credential: s.credential.clone(),
            })
            .filter(|s| !s.urls.is_empty())
            .collect();
        let policy = if relay_only { RTCIceTransportPolicy::Relay } else { RTCIceTransportPolicy::All };
        let cfg = RTCConfigurationBuilder::new().with_ice_servers(servers).with_ice_transport_policy(policy).build();
        // mDNS не нужен: адреса кандидатов передаются как есть (и в изолированных сетях CI нет
        // маршрута для многоадресной рассылки). TURN — запасной путь: прямым парам и паре через STUN
        // даём 5 секунд, прежде чем согласиться на ретрансляцию (по умолчанию в webrtc-rs — 2 секунды).
        let settings = SettingEngineBuilder::new()
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .with_relay_acceptance_min_wait(Some(Duration::from_secs(5)))
            .build();
        let mut b = PeerConnectionBuilder::new()
            .with_configuration(cfg)
            .with_setting_engine(settings)
            .with_handler(Arc::new(Handler { host: self.me.clone(), conn: conn.to_owned() }))
            .with_udp_addrs(vec![format!("{}:0", self.bind)]);
        if let Some(m) = media {
            b = b.with_media_engine(m);
        }
        let pc = b.build().await.map_err(net_err)?;
        self.pcs.lock().unwrap().insert(
            conn.to_owned(),
            Pc {
                pc: Arc::new(pc),
                offerer: false,
                started: Instant::now(),
                connected: false,
                channels: HashMap::new(),
                open: HashSet::new(),
                waiters: HashMap::new(),
                call: None,
            },
        );
        Ok(())
    }

    fn is_call(&self, conn: &str) -> bool {
        self.pcs.lock().unwrap().get(conn).is_some_and(|p| p.call.is_some())
    }
}

/// SSRC дорожки из номера соединения (он случайный).
fn ssrc_for(conn: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in conn.bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    h.max(1)
}

#[async_trait]
impl RtcHost for Host {
    async fn create(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()> {
        self.build(conn, ice, relay_only, None).await
    }

    async fn create_call(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()> {
        let mut media = MediaEngine::default();
        media.register_default_codecs().map_err(net_err)?;
        self.build(conn, ice, relay_only, Some(media)).await?;
        let track = TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                format!("netlyro-{conn}"),
                format!("audio-{conn}"),
                "микрофон".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc_for(conn)), ..Default::default() },
                    codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48000,
                        channels: 2,
                        sdp_fmtp_line: String::new(),
                        rtcp_feedback: vec![],
                    },
                    ..Default::default()
                }],
            ),
        )
        .map_err(net_err)?;
        let counters = self.audio.lock().unwrap().entry(conn.to_owned()).or_default().clone();
        if let Some(p) = self.pcs.lock().unwrap().get_mut(conn) {
            p.call = Some(CallMedia {
                track: Arc::new(track),
                sender: None,
                muted: Arc::new(AtomicBool::new(false)),
                counters,
                sending: false,
            });
        }
        log(format!("звонок: соединение {conn} с дорожкой Opus"));
        Ok(())
    }

    async fn set_muted(&self, conn: &str, muted: bool) -> Result<()> {
        let pcs = self.pcs.lock().unwrap();
        let m = pcs.get(conn).and_then(|p| p.call.as_ref()).ok_or_else(|| Error::Net(format!("нет звонка {conn}")))?;
        m.muted.store(muted, Ordering::Relaxed);
        Ok(())
    }

    async fn offer(&self, conn: &str) -> Result<String> {
        let pc = self.pc(conn)?;
        if self.is_call(conn) {
            self.attach_audio(conn).await?;
        } else {
            let msg =
                pc.create_data_channel(MSG_CHANNEL, Some(RTCDataChannelInit::default())).await.map_err(net_err)?;
            self.adopt(conn, MSG_CHANNEL, msg);
        }
        let offer = pc.create_offer(None).await.map_err(net_err)?;
        pc.set_local_description(offer.clone()).await.map_err(net_err)?;
        if let Some(p) = self.pcs.lock().unwrap().get_mut(conn) {
            p.offerer = true;
        }
        Ok(offer.sdp)
    }

    async fn answer(&self, conn: &str, offer_sdp: &str) -> Result<String> {
        let pc = self.pc(conn)?;
        pc.set_remote_description(RTCSessionDescription::offer(offer_sdp.to_owned()).map_err(net_err)?)
            .await
            .map_err(net_err)?;
        self.attach_audio(conn).await?;
        let answer = pc.create_answer(None).await.map_err(net_err)?;
        pc.set_local_description(answer.clone()).await.map_err(net_err)?;
        Ok(answer.sdp)
    }

    async fn set_answer(&self, conn: &str, sdp: &str) -> Result<()> {
        self.pc(conn)?
            .set_remote_description(RTCSessionDescription::answer(sdp.to_owned()).map_err(net_err)?)
            .await
            .map_err(net_err)
    }

    async fn add_candidate(&self, conn: &str, c: &IceCandidate) -> Result<()> {
        log(format!("кандидат собеседника: {}", short_candidate(&c.candidate)));
        let init = RTCIceCandidateInit {
            candidate: c.candidate.clone(),
            sdp_mid: c.sdp_mid.clone(),
            sdp_mline_index: c.sdp_mline_index,
            username_fragment: c.username_fragment.clone(),
            ..Default::default()
        };
        self.pc(conn)?.add_ice_candidate(init).await.map_err(net_err)
    }

    async fn open_channel(&self, conn: &str, label: &str) -> Result<()> {
        let exists = {
            let pcs = self.pcs.lock().unwrap();
            let p = pcs.get(conn).ok_or_else(|| Error::Net(format!("нет соединения {conn}")))?;
            if p.open.contains(label) {
                return Ok(());
            }
            p.channels.contains_key(label)
        };
        if !exists {
            let dc = self
                .pc(conn)?
                .create_data_channel(label, Some(RTCDataChannelInit::default()))
                .await
                .map_err(net_err)?;
            self.adopt(conn, label, dc);
        }
        let rx = {
            let mut pcs = self.pcs.lock().unwrap();
            let p = pcs.get_mut(conn).ok_or_else(|| Error::Net(format!("нет соединения {conn}")))?;
            if p.open.contains(label) {
                return Ok(());
            }
            let (tx, rx) = oneshot::channel();
            p.waiters.entry(label.to_owned()).or_default().push(tx);
            rx
        };
        tokio::time::timeout(Duration::from_secs(20), rx)
            .await
            .map_err(|_| Error::Net(format!("канал {label} не открылся")))?
            .map_err(|_| Error::Net(format!("канал {label} закрыт")))
    }

    async fn send_text(&self, conn: &str, label: &str, text: &str) -> Result<()> {
        self.channel(conn, label)?.send_text(text).await.map_err(net_err)
    }

    async fn send_binary(&self, conn: &str, label: &str, data: &[u8]) -> Result<()> {
        let dc = self.channel(conn, label)?;
        // Пауза, пока в канале больше 1 МиБ неподтверждённых данных, — до 256 КиБ. Счётчик опрашивается
        // сам: в webrtc-rs 0.21 уведомления о свободном месте приходили с опозданием до секунды.
        if dc.outstanding_bytes().await.map_err(net_err)? > BUFFER_HIGH {
            while dc.outstanding_bytes().await.map_err(net_err)? > BUFFER_LOW {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        dc.send(BytesMut::from(data)).await.map_err(net_err)
    }

    async fn close_channel(&self, conn: &str, label: &str) {
        if let Ok(dc) = self.channel(conn, label) {
            let _ = dc.close().await;
        }
    }

    async fn close(&self, conn: &str) {
        let pc = self.pcs.lock().unwrap().remove(conn).map(|p| p.pc);
        if let Some(pc) = pc {
            let _ = pc.close().await;
        }
    }
}
