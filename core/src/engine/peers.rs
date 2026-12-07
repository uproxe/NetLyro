//! Прямые соединения с устройствами (своими и собеседников) и доставка конвертов.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::host::{ConnState, RtcEvent};
use super::{Core, tracing_log};
use crate::account::{ListedDevice, parse_curve};
use crate::envelope::{Envelope, Me, kind, open, seal};
use crate::p2p::*;
use crate::sessions::WireOlm;
use crate::util::{now_ms, random_id};
use crate::{Error, Result};

/// Простой соединения, после которого оно закрывается.
const IDLE: Duration = Duration::from_secs(IDLE_CLOSE_SECS);

#[derive(Default)]
pub(crate) struct Peers {
    pub conns: HashMap<String, Conn>,
    pub by_conn: HashMap<String, String>,
    pub retry_at: HashMap<String, Instant>,
    pub open_chats: HashSet<String>,
}

pub(crate) struct Conn {
    pub id: String,
    pub owner: String,
    pub offerer: bool,
    pub connected: bool,
    pub answered: bool,
    /// Канал `msg` открыт у нас.
    pub chan_open: bool,
    pub chan_open_at: Instant,
    /// Канал открыт, и собеседник его уже слушает, — можно отправлять (см. [`Core::msg_ready`]).
    pub msg_open: bool,
    pub started: Instant,
    pub bad_since: Option<Instant>,
    pub last_active: Instant,
    pub pair: Option<(String, String)>,
}

impl Core {
    /// Чьё устройство: (логин владельца, запись из подписанного списка, своё ли).
    pub fn device_owner(&self, dev: &str) -> Option<(String, ListedDevice, bool)> {
        let a = self.acct.as_ref()?;
        if let Some(d) = a.own.device(dev) {
            return (dev != a.dev.id).then(|| (a.login.clone(), d.clone(), true));
        }
        self.contacts.values().find_map(|c| c.trust.device(dev).map(|d| (c.trust.login.clone(), d.clone(), false)))
    }

    pub(crate) fn dev_online(&self, dev: &str) -> bool {
        self.online.values().any(|v| v.iter().any(|d| d == dev))
    }

    /// Есть ли что передать устройству.
    fn device_has_work(&self, dev: &str, login: &str, own: bool) -> bool {
        if self.db().pending_count(dev).unwrap_or(0) > 0 {
            return true;
        }
        if own && self.sync_needed(dev) {
            return true;
        }
        if self.files_need_peer(dev) {
            return true;
        }
        !own && self.peers.open_chats.contains(login)
    }

    pub async fn peers_tick(&mut self) -> Result<()> {
        if !self.ws.as_ref().is_some_and(|w| w.is_open()) {
            return Ok(());
        }
        // Неустановившиеся, оборвавшиеся и простаивающие соединения.
        let mut close = vec![];
        for (dev, c) in &self.peers.conns {
            let stuck = !c.connected && c.started.elapsed() > Duration::from_secs(CONNECT_TIMEOUT_SECS);
            let broken = c.bad_since.is_some_and(|t| t.elapsed() > Duration::from_secs(5));
            let idle = c.connected
                && c.last_active.elapsed() > IDLE
                && !self.device_has_work(dev, &c.owner, c.owner == self.acct()?.login)
                && !self.xfer_active_with(dev);
            if stuck || broken || idle {
                close.push((
                    dev.clone(),
                    if stuck {
                        "timeout"
                    } else if broken {
                        "broken"
                    } else {
                        "idle"
                    },
                ));
            }
        }
        for (dev, why) in close {
            tracing_log(&format!("соединение с {dev}: закрываю ({why})"));
            self.close_conn(&dev, why).await;
        }
        // Канал открыт, а собеседник молчит (версия без `hello`) — начинаем отправку сами.
        let quiet: Vec<String> = self
            .peers
            .conns
            .iter()
            .filter(|(_, c)| c.chan_open && !c.msg_open && c.chan_open_at.elapsed() > Duration::from_millis(1500))
            .map(|(d, _)| d.clone())
            .collect();
        for dev in quiet {
            self.msg_ready(&dev).await?;
        }
        // Новые соединения: собеседник в сети и есть что передать.
        let mut want = vec![];
        let a = self.acct()?;
        let mut devices: Vec<(String, String, bool)> =
            a.own.devices.iter().filter(|d| d.id != a.dev.id).map(|d| (d.id.clone(), a.login.clone(), true)).collect();
        for c in self.contacts.values() {
            if c.trust.sending_allowed() {
                devices.extend(c.trust.devices.iter().map(|d| (d.id.clone(), c.trust.login.clone(), false)));
            }
        }
        for (dev, login, own) in devices {
            if self.peers.conns.contains_key(&dev) || !self.dev_online(&dev) {
                continue;
            }
            if self.peers.retry_at.get(&dev).is_some_and(|t| Instant::now() < *t) {
                continue;
            }
            if self.device_has_work(&dev, &login, own) {
                want.push(dev);
            }
        }
        for dev in want {
            self.peers.retry_at.insert(dev.clone(), Instant::now() + Duration::from_secs(2));
            if let Err(e) = self.connect(&dev).await {
                tracing_log(&format!("соединение с {dev}: {e}"));
                if let Some(c) = self.peers.conns.remove(&dev) {
                    self.peers.by_conn.remove(&c.id);
                    self.host.close(&c.id).await;
                }
            }
        }
        Ok(())
    }

    pub async fn close_conn(&mut self, dev: &str, reason: &str) {
        if let Some(c) = self.peers.conns.remove(dev) {
            self.peers.by_conn.remove(&c.id);
            let _ = self.send_signal(dev, kind::RTC_CLOSE, &RtcBody::close(&c.id, reason)).await;
            self.host.close(&c.id).await;
            self.conn_closed(dev);
            self.emit_peer(dev);
        }
        self.peers.retry_at.insert(dev.to_owned(), Instant::now() + Duration::from_secs(1));
    }

    /// Соединение с устройством закрыто: передачи файлов и синхронизация продолжатся при следующем.
    fn conn_closed(&mut self, dev: &str) {
        self.xfer_conn_closed(dev);
        self.sync_conn_closed(dev);
    }

    pub async fn peers_close_all(&mut self) {
        let devs: Vec<String> = self.peers.conns.keys().cloned().collect();
        for d in devs {
            self.close_conn(&d, "shutdown").await;
        }
    }

    /// Устройство отозвано или удалено из контактов: закрыть соединение, забыть очередь и сессии.
    pub async fn forget_device(&mut self, dev: &str) {
        let curve = self.device_owner(dev).and_then(|(_, d, _)| parse_curve(&d.curve).ok());
        self.close_conn(dev, "revoked").await;
        let _ = self.db().pending_drop_device(dev);
        if let (Some(c), Some(a)) = (curve, self.acct.as_mut()) {
            a.sessions.forget(&c);
        }
        let _ = self.save_olm();
    }

    /// Устройство переподключилось к серверу: сигнализация, отправленная до этого, могла потеряться.
    pub async fn peer_reappeared(&mut self, dev: &str) {
        if self.peers.conns.get(dev).is_some_and(|c| !c.connected) {
            if let Some(c) = self.peers.conns.remove(dev) {
                self.peers.by_conn.remove(&c.id);
                self.host.close(&c.id).await;
            }
            self.peers.retry_at.remove(dev);
        }
    }

    pub async fn peer_offline(&mut self, dev: &str) {
        if self.peers.conns.get(dev).is_some_and(|c| !c.connected)
            && let Some(c) = self.peers.conns.remove(dev)
        {
            self.peers.by_conn.remove(&c.id);
            self.host.close(&c.id).await;
        }
        self.emit_peer(dev);
    }

    pub async fn peers_network_changed(&mut self) {
        let devs: Vec<String> = self.peers.conns.iter().filter(|(_, c)| !c.connected).map(|(d, _)| d.clone()).collect();
        for d in devs {
            if let Some(c) = self.peers.conns.remove(&d) {
                self.peers.by_conn.remove(&c.id);
                self.host.close(&c.id).await;
            }
        }
        self.peers.retry_at.clear();
    }

    pub fn peers_debug(&self) -> Value {
        let v: Vec<Value> = self
            .peers
            .conns
            .iter()
            .map(|(d, c)| {
                json!({"device": d, "owner": c.owner, "conn": c.id, "connected": c.connected, "msg_open": c.msg_open,
                       "local": c.pair.as_ref().map(|p| p.0.clone()), "remote": c.pair.as_ref().map(|p| p.1.clone()),
                       "offerer": c.offerer})
            })
            .collect();
        json!(v)
    }

    /// Как связаны с собеседником (для интерфейса): «напрямую» или «через сервер».
    fn emit_peer(&self, dev: &str) {
        if let Some((login, _, own)) = self.device_owner(dev) {
            let c = self.peers.conns.get(dev);
            let relay = c.and_then(|c| c.pair.as_ref()).is_some_and(|p| p.0 == "relay" || p.1 == "relay");
            self.emit(
                "peer",
                json!({"login": login, "own": own, "device": dev, "connected": c.is_some_and(|c| c.msg_open), "relay": relay}),
            );
        }
    }

    /// Olm-сессия с устройством (одноразовый ключ — с сервера).
    pub(crate) async fn ensure_session(&mut self, dev: &str) -> Result<ListedDevice> {
        let (_, d, _) =
            self.device_owner(dev).ok_or_else(|| Error::Invalid(format!("неизвестное устройство {dev}")))?;
        let curve = parse_curve(&d.curve)?;
        if !self.acct()?.sessions.has_session(&curve) {
            let keys = self.ws()?.claim_keys(&[dev.to_owned()]).await?;
            let otk = keys.get(dev).ok_or_else(|| Error::NoSession(dev.into()))?.clone();
            let a = self.acct_mut()?;
            a.sessions.create_outbound(&a.dev, &curve, &otk)?;
        }
        Ok(d)
    }

    fn seal_for(&mut self, dev: &str, d: &ListedDevice, k: &str, body: Value) -> Result<WireOlm> {
        let (owner, _, _) = self.device_owner(dev).ok_or_else(|| Error::Invalid("неизвестное устройство".into()))?;
        let a = self.acct_mut()?;
        let env = Envelope::new(&a.login, &a.dev.id, &owner, dev, now_ms(), k, body);
        let w = seal(&mut a.sessions, d, &env)?;
        self.save_olm()?;
        Ok(w)
    }

    /// Сигнализация через сервер; `Ok(false)` — устройство не в сети.
    pub async fn send_signal(&mut self, dev: &str, k: &str, body: &RtcBody) -> Result<bool> {
        self.send_signal_json(dev, k, serde_json::to_value(body)?).await
    }

    /// Любой конверт через сервер (сигнализация соединений и звонков); `Ok(false)` — устройство не в сети.
    pub async fn send_signal_json(&mut self, dev: &str, k: &str, body: Value) -> Result<bool> {
        let d = self.ensure_session(dev).await?;
        let w = self.seal_for(dev, &d, k, body)?;
        self.ws()?.signal(dev, &encode_signal(&w)).await
    }

    /// Конверт по каналу `msg` (если он открыт).
    pub async fn send_dc(&mut self, dev: &str, k: &str, body: Value) -> Result<()> {
        let conn = self
            .peers
            .conns
            .get(dev)
            .filter(|c| c.msg_open)
            .map(|c| c.id.clone())
            .ok_or_else(|| Error::Net("нет соединения".into()))?;
        let d = self.ensure_session(dev).await?;
        let w = self.seal_for(dev, &d, k, body)?;
        self.host.send_text(&conn, MSG_CHANNEL, &encode_msg_frame(&w)).await?;
        if let Some(c) = self.peers.conns.get_mut(dev) {
            c.last_active = Instant::now();
        }
        Ok(())
    }

    /// Надёжная доставка: запись в очередь, отправка сразу, если канал открыт; удаляется по `ack`.
    pub async fn send_reliable(
        &mut self,
        dev: &str,
        owner: &str,
        k: &str,
        mut body: Value,
        msg_id: &str,
    ) -> Result<()> {
        let rid = random_id(12);
        body["rid"] = json!(rid);
        self.db().pending_add(&rid, owner, dev, k, &body, msg_id, now_ms())?;
        if self.peers.conns.get(dev).is_some_and(|c| c.msg_open) {
            if let Err(e) = self.send_dc(dev, k, body).await {
                tracing_log(&format!("отправка {k} на {dev}: {e} — останется в очереди"));
            } else if k == "msg" && !msg_id.is_empty() {
                self.msg_sent(msg_id)?;
            }
        }
        Ok(())
    }

    /// Отправить всё, что ждёт устройство.
    async fn flush_pending(&mut self, dev: &str) -> Result<()> {
        for (_rid, k, body) in self.db().pending_for(dev)? {
            let msg_id = body["id"].as_str().unwrap_or_default().to_owned();
            self.send_dc(dev, &k, body).await?;
            if k == "msg" && !msg_id.is_empty() {
                self.msg_sent(&msg_id)?;
            }
        }
        Ok(())
    }

    /// Начать соединение (offer).
    async fn connect(&mut self, dev: &str) -> Result<()> {
        let (owner, _, _) = self.device_owner(dev).ok_or_else(|| Error::Invalid("неизвестное устройство".into()))?;
        let conn = new_conn_id();
        tracing_log(&format!("соединяюсь с {owner}/{dev} ({conn})"));
        self.host.create(&conn, &self.ice, self.cfg.relay_only).await?;
        let sdp = self.host.offer(&conn).await?;
        self.peers.by_conn.insert(conn.clone(), dev.to_owned());
        self.peers.conns.insert(
            dev.to_owned(),
            Conn {
                id: conn.clone(),
                owner,
                offerer: true,
                connected: false,
                answered: false,
                chan_open: false,
                chan_open_at: Instant::now(),
                msg_open: false,
                started: Instant::now(),
                bad_since: None,
                last_active: Instant::now(),
                pair: None,
            },
        );
        if !self.send_signal(dev, kind::RTC_OFFER, &RtcBody::sdp(&conn, &sdp)).await?
            && let Some(c) = self.peers.conns.remove(dev)
        {
            self.peers.by_conn.remove(&c.id);
            self.host.close(&c.id).await;
        }
        Ok(())
    }

    /// Сигнализация от сервера: найти владельца устройства, расшифровать, обработать.
    pub async fn on_signal(&mut self, from_user: &str, dev: &str, data: &str) -> Result<()> {
        let my_user = self.acct()?.user_id.clone();
        if self.device_owner(dev).is_none() {
            // Новое устройство известного пользователя или незнакомый пользователь.
            if from_user == my_user {
                self.refresh_own().await?;
            } else if let Some(login) = self.by_user.get(from_user).cloned() {
                self.refresh_contact(&login).await?;
            } else {
                let u = self.ws()?.user_by_id(from_user).await?;
                tracing_log(&format!("новый собеседник {}", u["login"]));
                let c = self.contact_from_user(&u, None, "").await?;
                self.emit("contact.new", c);
            }
        }
        let Some((owner, _, _)) = self.device_owner(dev) else {
            tracing_log(&format!("сигнализация от устройства {dev} не из подписанного списка — отброшена"));
            return Ok(());
        };
        let w = decode_signal(data)?;
        let env = self.open_env(dev, &owner, &w)?;
        match env.kind.as_str() {
            kind::RTC_OFFER | kind::RTC_ANSWER | kind::RTC_ICE | kind::RTC_CLOSE => {
                let b: RtcBody = serde_json::from_value(env.body)?;
                self.on_rtc_signal(dev, &env.kind, b).await
            }
            k if k.starts_with("call.") => {
                let b: CallBody = serde_json::from_value(env.body)?;
                self.on_call_signal(dev, &owner, k, b).await
            }
            other => {
                tracing_log(&format!("через сервер пришёл неожиданный конверт {other}"));
                Ok(())
            }
        }
    }

    fn open_env(&mut self, dev: &str, owner: &str, w: &WireOlm) -> Result<Envelope> {
        let (_, from, _) = self.device_owner(dev).ok_or_else(|| Error::Invalid("неизвестное устройство".into()))?;
        let a = self.acct.as_mut().ok_or_else(|| Error::Invalid("нет аккаунта".into()))?;
        let login = a.login.clone();
        let r =
            open(&mut a.sessions, Me { login: &login, device: &mut a.dev }, owner, &from, w, &mut self.guard, now_ms());
        self.save_olm()?;
        r
    }

    async fn on_rtc_signal(&mut self, dev: &str, k: &str, b: RtcBody) -> Result<()> {
        match k {
            kind::RTC_OFFER => {
                let me = self.acct()?.dev.id.clone();
                // Наш offer без ответа дольше 3 секунд, вероятно, потерян — не мешает принять встречный.
                let current = self
                    .peers
                    .conns
                    .get(dev)
                    .filter(|c| c.answered || c.connected || c.started.elapsed() < Duration::from_secs(3))
                    .map(|c| (c.id.clone(), c.connected));
                let action = on_offer(&me, dev, current.as_ref().map(|(c, ok)| (c.as_str(), *ok)), &b.conn);
                let sdp = b.sdp.ok_or_else(|| Error::Invalid("offer без SDP".into()))?;
                match action {
                    OfferAction::Ignore => return Ok(()),
                    OfferAction::Renegotiate => {}
                    OfferAction::Accept | OfferAction::YieldAndAccept => {
                        if let Some(old) = self.peers.conns.remove(dev) {
                            self.peers.by_conn.remove(&old.id);
                            self.host.close(&old.id).await;
                            self.conn_closed(dev);
                        }
                        let (owner, _, _) =
                            self.device_owner(dev).ok_or_else(|| Error::Invalid("неизвестное устройство".into()))?;
                        self.host.create(&b.conn, &self.ice, self.cfg.relay_only).await?;
                        self.peers.by_conn.insert(b.conn.clone(), dev.to_owned());
                        self.peers.conns.insert(
                            dev.to_owned(),
                            Conn {
                                id: b.conn.clone(),
                                owner,
                                offerer: false,
                                connected: false,
                                answered: true,
                                chan_open: false,
                                chan_open_at: Instant::now(),
                                msg_open: false,
                                started: Instant::now(),
                                bad_since: None,
                                last_active: Instant::now(),
                                pair: None,
                            },
                        );
                    }
                }
                let answer = self.host.answer(&b.conn, &sdp).await?;
                self.send_signal(dev, kind::RTC_ANSWER, &RtcBody::sdp(&b.conn, &answer)).await?;
            }
            kind::RTC_ANSWER => {
                let Some(c) = self.peers.conns.get_mut(dev).filter(|c| c.id == b.conn && c.offerer) else {
                    return Ok(());
                };
                c.answered = true;
                let sdp = b.sdp.ok_or_else(|| Error::Invalid("answer без SDP".into()))?;
                self.host.set_answer(&b.conn, &sdp).await?;
            }
            kind::RTC_ICE => {
                if self.peers.conns.get(dev).is_some_and(|c| c.id == b.conn)
                    && let Some(cand) = b.candidate
                    && let Err(e) = self.host.add_candidate(&b.conn, &cand).await
                {
                    tracing_log(&format!("кандидат ICE не принят: {e}"));
                }
            }
            kind::RTC_CLOSE => {
                if self.peers.conns.get(dev).is_some_and(|c| c.id == b.conn)
                    && let Some(c) = self.peers.conns.remove(dev)
                {
                    self.peers.by_conn.remove(&c.id);
                    self.host.close(&c.id).await;
                    self.conn_closed(dev);
                    self.emit_peer(dev);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// События хозяина WebRTC.
    pub async fn on_rtc(&mut self, ev: RtcEvent) -> Result<()> {
        let conn = match &ev {
            RtcEvent::Candidate { conn, .. }
            | RtcEvent::State { conn, .. }
            | RtcEvent::ChannelOpen { conn, .. }
            | RtcEvent::Text { conn, .. }
            | RtcEvent::Binary { conn, .. }
            | RtcEvent::ChannelClosed { conn, .. }
            | RtcEvent::Pair { conn, .. } => conn.clone(),
        };
        if self.call.as_ref().is_some_and(|c| c.conn.as_deref() == Some(conn.as_str())) {
            return self.on_call_rtc(ev).await;
        }
        let Some(dev) = self.peers.by_conn.get(&conn).cloned() else { return Ok(()) };
        match ev {
            RtcEvent::Candidate { candidate, .. } => {
                self.send_signal(&dev, kind::RTC_ICE, &RtcBody::ice(&conn, candidate)).await?;
            }
            RtcEvent::State { state, .. } => {
                let Some(c) = self.peers.conns.get_mut(&dev) else { return Ok(()) };
                match state {
                    ConnState::Connected => {
                        c.bad_since = None;
                        if !c.connected {
                            c.connected = true;
                            tracing_log(&format!(
                                "соединение {conn} установлено за {} мс",
                                c.started.elapsed().as_millis()
                            ));
                        }
                    }
                    ConnState::Disconnected => {
                        c.bad_since.get_or_insert_with(Instant::now);
                    }
                    ConnState::Failed | ConnState::Closed => {
                        c.bad_since = Some(Instant::now() - Duration::from_secs(10));
                    }
                    ConnState::Connecting => {}
                }
            }
            RtcEvent::Pair { local, remote, .. } => {
                if let Some(c) = self.peers.conns.get_mut(&dev) {
                    tracing_log(&format!("соединение {conn}: {local} ↔ {remote}"));
                    c.pair = Some((local, remote));
                }
                self.emit_peer(&dev);
            }
            RtcEvent::ChannelOpen { label, .. } => {
                if label == MSG_CHANNEL {
                    self.on_msg_open(&dev).await?;
                } else if let Some(id) = file_id_from_label(&label) {
                    self.file_channel_open(&dev, id).await;
                }
            }
            RtcEvent::ChannelClosed { label, .. } => {
                if label == MSG_CHANNEL {
                    if let Some(c) = self.peers.conns.get_mut(&dev) {
                        c.msg_open = false;
                        c.chan_open = false;
                        c.bad_since.get_or_insert_with(Instant::now);
                    }
                    self.emit_peer(&dev);
                } else if let Some(id) = file_id_from_label(&label) {
                    self.file_channel_closed(&dev, id);
                }
            }
            RtcEvent::Text { label, text, .. } => {
                if label != MSG_CHANNEL {
                    return Ok(());
                }
                if let Some(c) = self.peers.conns.get_mut(&dev) {
                    c.last_active = Instant::now();
                }
                // Собеседник прислал что-то — значит, слушает канал.
                self.msg_ready(&dev).await?;
                let owner = self.peers.conns.get(&dev).map(|c| c.owner.clone()).unwrap_or_default();
                let w = decode_msg_frame(&text)?;
                let env = self.open_env(&dev, &owner, &w)?;
                self.dispatch(&dev, &owner, env).await?;
            }
            RtcEvent::Binary { label, data, .. } => {
                if let Some(c) = self.peers.conns.get_mut(&dev) {
                    c.last_active = Instant::now();
                }
                if let Some(id) = file_id_from_label(&label) {
                    let id = id.to_owned();
                    self.file_chunk(&dev, &id, &data).await?;
                }
            }
        }
        Ok(())
    }

    /// Канал `msg` открылся у нас. Сторона, принявшая канал (answer), сразу сообщает `hello`: libwebrtc в
    /// приложениях копит сообщения, пришедшие раньше, чем приложение начало слушать канал, и при выдаче
    /// может потерять одно из них. Поэтому создавшая канал сторона начинает отправку, только когда
    /// собеседник что-то прислал (или через 1,5 секунды — для версий без `hello`).
    async fn on_msg_open(&mut self, dev: &str) -> Result<()> {
        let Some(c) = self.peers.conns.get_mut(dev) else { return Ok(()) };
        if c.chan_open {
            return Ok(());
        }
        c.chan_open = true;
        c.chan_open_at = Instant::now();
        c.last_active = Instant::now();
        if c.offerer {
            tracing_log(&format!("канал msg с {dev} открыт, жду собеседника"));
            return Ok(());
        }
        self.msg_ready(dev).await
    }

    /// Собеседник слушает канал `msg`: отправить всё, что ждёт.
    pub(crate) async fn msg_ready(&mut self, dev: &str) -> Result<()> {
        let Some(c) = self.peers.conns.get_mut(dev) else { return Ok(()) };
        if c.msg_open || !c.chan_open {
            return Ok(());
        }
        c.msg_open = true;
        let (owner, offerer) = (c.owner.clone(), c.offerer);
        let own = owner == self.acct()?.login;
        tracing_log(&format!("канал msg с {dev} открыт"));
        self.emit_peer(dev);
        if !offerer {
            self.send_dc(dev, "hello", json!({})).await?;
        }
        self.flush_pending(dev).await?;
        if own {
            self.sync_hello(dev).await?;
        } else if let Err(e) = self.avatar_hello(dev).await {
            tracing_log(&format!("аватарка для {dev}: {e}"));
        }
        self.files_on_connect(dev).await?;
        Ok(())
    }

    /// Конверт по каналу `msg`.
    async fn dispatch(&mut self, dev: &str, owner: &str, env: Envelope) -> Result<()> {
        let own = owner == self.acct()?.login;
        let rid = env.body["rid"].as_str().map(str::to_owned);
        let b = env.body.clone();
        match env.kind.as_str() {
            "ack" => {
                for r in b["rids"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    match self.db().pending_done(r, dev)? {
                        Some((k, msg_id)) if k == "msg" && !msg_id.is_empty() => self.msg_delivered(&msg_id)?,
                        Some(_) => {}
                        None => self.sync_acked(dev, r).await?,
                    }
                }
            }
            "msg" if !own => self.recv_msg(dev, owner, &env).await?,
            "read" if !own => self.recv_read(owner, &b)?,
            "edit" if !own => self.recv_edit(dev, owner, &b).await?,
            "edit.reject" if !own => {
                self.emit("edit.rejected", json!({"id": b["id"], "chat": owner}));
            }
            "delete" if !own => self.recv_delete(owner, &b)?,
            "hello" => {}
            k if k.starts_with("file.") && !own => self.recv_file_control(dev, owner, k, &b).await?,
            k if k.starts_with("file.") && own => self.recv_saved_control(dev, k, &b).await?,
            k if k.starts_with("profile") && !own => self.recv_profile(dev, owner, k, &b).await?,
            "sync.hello" if own => self.recv_sync_hello(dev, &b).await?,
            "sync.events" if own => self.recv_sync_events(dev, &b).await?,
            other => tracing_log(&format!("конверт {other} от {owner}/{dev} пропущен")),
        }
        if let Some(r) = rid {
            self.send_dc(dev, "ack", json!({"rids": [r]})).await?;
        }
        Ok(())
    }

    /// Новому устройству собеседника — всё, что ещё не доставлено этому собеседнику.
    pub fn requeue_for_device(&mut self, login: &str, dev: &str) -> Result<()> {
        let msgs = self.db().msg_list(login, None, 500)?;
        for m in msgs.into_iter().filter(|m| m.outgoing && m.status < 2) {
            let body = self.msg_envelope_body(&m)?;
            let rid = random_id(12);
            let mut body = body;
            body["rid"] = json!(rid);
            self.db().pending_add(&rid, login, dev, "msg", &body, &m.id, now_ms())?;
        }
        Ok(())
    }
}
