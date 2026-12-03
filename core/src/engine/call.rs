//! Аудиозвонки.
//!
//! Вызов уходит всем подключённым устройствам собеседника (`call.invite`), каждое отвечает
//! `call.ringing`. Ответившее первым создаёт отдельное соединение WebRTC с одной дорожкой Opus и
//! присылает его offer в `call.accept`; вызывающее отвечает `call.answer`, а остальным устройствам
//! собеседника шлёт `call.end` с причиной «отвечено на другом устройстве». Вся сигнализация — конверты
//! Olm через сервер, как у `rtc.*`: отпечаток DTLS в SDP связан с проверенным ключом устройства, ключи
//! SRTP знают только два устройства, а сервер видит лишь, что устройства обменялись сигнализацией.
//!
//! Связь прервалась (например, сменилась сеть) — сторона, создавшая соединение, через 3 секунды
//! создаёт новое для того же звонка; через 20 секунд без связи звонок завершается.
//!
//! В историю чата попадает запись о звонке (вид `call`, идентификатор — номер звонка). У вызывающего её
//! делает вызывающее устройство, у собеседника — ответившее или отклонившее (если не ответил никто —
//! каждое звонившее; номер у записей один, поэтому после синхронизации запись одна). Собеседнику
//! запись не отправляется — у каждого своя.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::db::Msg;
use super::host::{ConnState, RtcEvent};
use super::{Core, tracing_log};
use crate::envelope::kind;
use crate::p2p::{CALL_CONNECT_SECS, CALL_INCOMING_SECS, CALL_LOST_SECS, CALL_RING_SECS, CallBody, new_conn_id};
use crate::store::MsgStatus;
use crate::util::{now_ms, random_id};
use crate::{Error, Result};

/// Через сколько секунд разрыва сторона, создавшая соединение, пробует новое.
const RESTART_AFTER: Duration = Duration::from_secs(3);
/// Новое соединение взамен оборвавшегося — не чаще, чем раз в столько.
const RESTART_EVERY: Duration = Duration::from_secs(6);
/// Сколько ждать, если устройство собеседника пропало из сети во время вызова.
const GONE_AFTER: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Исходящий: вызов отправлен.
    Calling,
    /// Исходящий: у собеседника звонит.
    Ringing,
    /// Входящий: звонит у нас.
    Incoming,
    /// Ответили, соединяемся.
    Connecting,
    /// Разговор.
    Active,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Calling => "calling",
            Phase::Ringing => "ringing",
            Phase::Incoming => "incoming",
            Phase::Connecting => "connecting",
            Phase::Active => "active",
        }
    }
}

/// Итог звонка для истории.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Состоялся (длительность — в записи).
    Answered,
    /// Входящий без ответа.
    Missed,
    /// Исходящий без ответа.
    NoAnswer,
    /// Исходящий отменён до ответа.
    Cancelled,
    Declined,
    Busy,
    /// Не удалось соединиться.
    Failed,
    /// Ответили или отклонили на другом своём устройстве — запись сделает оно.
    Elsewhere,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Outcome::Answered => "answered",
            Outcome::Missed => "missed",
            Outcome::NoAnswer => "no_answer",
            Outcome::Cancelled => "cancelled",
            Outcome::Declined => "declined",
            Outcome::Busy => "busy",
            Outcome::Failed => "failed",
            Outcome::Elsewhere => "elsewhere",
        }
    }
}

pub(crate) struct Call {
    pub id: String,
    /// Логин собеседника.
    pub peer: String,
    pub outgoing: bool,
    pub phase: Phase,
    /// Исходящий: устройства собеседника, которым ушёл вызов (и которые ещё не отказались).
    pub invited: Vec<String>,
    /// Устройство собеседника, с которым разговор (у входящего — вызывающее).
    pub dev: Option<String>,
    pub conn: Option<String>,
    /// Соединение создали мы (offer) — значит, и восстанавливаем его мы.
    pub offerer: bool,
    pub created: Instant,
    pub created_ms: i64,
    pub phase_at: Instant,
    /// Когда начался разговор (монотонное время и время для интерфейса, мс).
    pub active_at: Option<(Instant, i64)>,
    pub bad_since: Option<Instant>,
    pub restarted_at: Option<Instant>,
    pub muted: bool,
    pub relay: bool,
}

impl Call {
    fn new(id: &str, peer: &str, outgoing: bool, phase: Phase) -> Self {
        Self {
            id: id.to_owned(),
            peer: peer.to_owned(),
            outgoing,
            phase,
            invited: vec![],
            dev: None,
            conn: None,
            offerer: false,
            created: Instant::now(),
            created_ms: now_ms(),
            phase_at: Instant::now(),
            active_at: None,
            bad_since: None,
            restarted_at: None,
            muted: false,
            relay: false,
        }
    }

    fn set_phase(&mut self, p: Phase) {
        self.phase = p;
        self.phase_at = Instant::now();
    }

    fn seconds(&self) -> u64 {
        self.active_at.map(|(t, _)| t.elapsed().as_secs()).unwrap_or(0)
    }

    fn json(&self, state: &str) -> Value {
        json!({
            "id": self.id, "peer": self.peer, "outgoing": self.outgoing, "state": state,
            "muted": self.muted, "relay": self.relay, "reconnecting": self.bad_since.is_some(),
            "since": self.active_at.map(|(_, ms)| ms), "conn": self.conn,
        })
    }
}

fn api(code: &str, message: &str) -> Error {
    Error::Api { code: code.into(), message: message.into() }
}

impl Core {
    /// Текущий звонок для интерфейса (или null).
    pub fn call_json(&self) -> Value {
        self.call.as_ref().map(|c| c.json(c.phase.name())).unwrap_or(Value::Null)
    }

    fn emit_call(&self) {
        let mut v = self.call_json();
        if let Some(c) = &self.call {
            v["name"] = json!(self.contacts.get(&c.peer).map(|x| x.name.clone()).unwrap_or_default());
        }
        self.emit("call", json!({"call": v}));
    }

    async fn call_signal(&mut self, dev: &str, k: &str, body: &CallBody) -> Result<bool> {
        self.send_signal_json(dev, k, serde_json::to_value(body)?).await
    }

    /// Позвонить собеседнику.
    pub async fn call_start(&mut self, chat: &str) -> Result<Value> {
        if self.call.is_some() {
            return Err(api("call_active", "уже идёт звонок"));
        }
        self.contact_for_send(chat)?;
        self.ws()?;
        let devices: Vec<String> =
            self.contacts[chat].trust.devices.iter().map(|d| d.id.clone()).filter(|d| self.dev_online(d)).collect();
        if devices.is_empty() {
            return Err(api("peer_offline", "собеседник не в сети"));
        }
        if self.ice.is_empty() {
            self.refresh_ice().await;
        }
        let id = random_id(16);
        let body = CallBody::new(&id).media("audio");
        let mut invited = vec![];
        for dev in devices {
            match self.call_signal(&dev, kind::CALL_INVITE, &body).await {
                Ok(true) => invited.push(dev),
                Ok(false) => {}
                Err(e) => tracing_log(&format!("звонок: вызов на {dev} не ушёл: {e}")),
            }
        }
        if invited.is_empty() {
            return Err(api("peer_offline", "собеседник не в сети"));
        }
        tracing_log(&format!("звонок {id}: вызываю {chat} на {} устройствах", invited.len()));
        let mut c = Call::new(&id, chat, true, Phase::Calling);
        c.invited = invited;
        self.call = Some(c);
        self.emit_call();
        Ok(self.call_json())
    }

    /// Ответить на входящий.
    pub async fn call_accept(&mut self, id: &str) -> Result<Value> {
        let dev = match &self.call {
            Some(c) if c.id == id && c.phase == Phase::Incoming => c.dev.clone().unwrap_or_default(),
            _ => return Err(api("not_found", "звонок уже завершён")),
        };
        if self.ice.is_empty() {
            self.refresh_ice().await;
        }
        let conn = new_conn_id();
        if let Err(e) = self.call_offer(&dev, id, &conn).await {
            tracing_log(&format!("звонок {id}: не удалось ответить: {e}"));
            self.call_end(Outcome::Failed, Some("failed")).await;
            return Err(e);
        }
        Ok(self.call_json())
    }

    /// Отклонить входящий.
    pub async fn call_reject(&mut self, id: &str) -> Result<Value> {
        match &self.call {
            Some(c) if c.id == id && c.phase == Phase::Incoming => {}
            _ => return Ok(json!({})),
        }
        self.call_end(Outcome::Declined, Some("declined")).await;
        Ok(json!({}))
    }

    /// Завершить (или отменить исходящий до ответа).
    pub async fn call_hangup(&mut self, id: &str) -> Result<Value> {
        let Some(c) = self.call.as_ref().filter(|c| c.id == id) else { return Ok(json!({})) };
        let (o, reason) = match c.phase {
            Phase::Calling | Phase::Ringing => (Outcome::Cancelled, "cancel"),
            Phase::Incoming => (Outcome::Declined, "declined"),
            Phase::Connecting => (Outcome::Cancelled, "hangup"),
            Phase::Active => (Outcome::Answered, "hangup"),
        };
        self.call_end(o, Some(reason)).await;
        Ok(json!({}))
    }

    pub async fn call_mute(&mut self, id: &str, muted: bool) -> Result<Value> {
        let Some(c) = self.call.as_mut().filter(|c| c.id == id) else {
            return Err(api("not_found", "звонок уже завершён"));
        };
        c.muted = muted;
        let conn = c.conn.clone();
        if let Some(conn) = conn {
            self.host.set_muted(&conn, muted).await?;
        }
        self.emit_call();
        Ok(self.call_json())
    }

    /// Новое соединение звонка с offer: ответ на входящий или замена оборвавшегося.
    async fn call_offer(&mut self, dev: &str, id: &str, conn: &str) -> Result<()> {
        self.host.create_call(conn, &self.ice, self.cfg.relay_only).await?;
        let mut old = None;
        let mut muted = false;
        if let Some(c) = self.call.as_mut() {
            old = c.conn.replace(conn.to_owned());
            c.offerer = true;
            muted = c.muted;
            if c.phase == Phase::Incoming {
                c.set_phase(Phase::Connecting);
            }
        }
        if let Some(old) = old {
            self.host.close(&old).await;
        }
        if muted {
            self.host.set_muted(conn, true).await?;
        }
        let sdp = self.host.offer(conn).await?;
        self.emit_call();
        if !self.call_signal(dev, kind::CALL_ACCEPT, &CallBody::new(id).conn(conn).sdp(&sdp)).await? {
            return Err(api("peer_offline", "собеседник не в сети"));
        }
        Ok(())
    }

    /// Соединение звонка по offer собеседника (мы — вызывающая сторона).
    async fn call_answer_offer(&mut self, dev: &str, id: &str, conn: &str, sdp: &str) -> Result<()> {
        if self.ice.is_empty() {
            self.refresh_ice().await;
        }
        self.host.create_call(conn, &self.ice, self.cfg.relay_only).await?;
        let mut old = None;
        let mut muted = false;
        if let Some(c) = self.call.as_mut() {
            old = c.conn.replace(conn.to_owned());
            c.offerer = false;
            muted = c.muted;
        }
        if let Some(old) = old {
            self.host.close(&old).await;
        }
        if muted {
            self.host.set_muted(conn, true).await?;
        }
        let answer = self.host.answer(conn, sdp).await?;
        self.call_signal(dev, kind::CALL_ANSWER, &CallBody::new(id).conn(conn).sdp(&answer)).await?;
        Ok(())
    }

    /// Завершить звонок: сообщить собеседнику (если нужно), закрыть соединение, записать в историю.
    pub(crate) async fn call_end(&mut self, o: Outcome, reason: Option<&str>) {
        let Some(c) = self.call.take() else { return };
        if let Some(reason) = reason {
            let targets: Vec<String> = match (&c.dev, c.outgoing) {
                (Some(d), _) => vec![d.clone()],
                (None, true) => c.invited.clone(),
                (None, false) => vec![],
            };
            let k = if !c.outgoing && c.phase == Phase::Incoming { kind::CALL_REJECT } else { kind::CALL_END };
            for d in targets {
                if let Err(e) = self.call_signal(&d, k, &CallBody::new(&c.id).reason(reason)).await {
                    tracing_log(&format!("звонок {}: {k} на {d} не ушёл: {e}", c.id));
                }
            }
        }
        if let Some(conn) = &c.conn {
            self.host.close(conn).await;
        }
        tracing_log(&format!(
            "звонок {} завершён: {} ({}), разговор {} с",
            c.id,
            o.name(),
            reason.unwrap_or("-"),
            c.seconds()
        ));
        if let Err(e) = self.call_record(&c, o).await {
            tracing_log(&format!("звонок {}: запись в историю: {e}", c.id));
        }
        let mut v = c.json("ended");
        v["result"] = json!(o.name());
        v["reason"] = json!(reason);
        v["seconds"] = json!(c.seconds());
        v["name"] = json!(self.contacts.get(&c.peer).map(|x| x.name.clone()).unwrap_or_default());
        self.emit("call", json!({"call": v}));
    }

    /// Запись о звонке в историю чата (и в журнал — для своих устройств).
    async fn call_record(&mut self, c: &Call, o: Outcome) -> Result<()> {
        if o == Outcome::Elsewhere {
            return Ok(());
        }
        let lamport = self.next_lamport()?;
        let a = self.acct()?;
        let (sender, sender_device) = if c.outgoing {
            (a.login.clone(), a.dev.id.clone())
        } else {
            (c.peer.clone(), c.dev.clone().unwrap_or_default())
        };
        let unread = !c.outgoing && o == Outcome::Missed;
        let now = now_ms();
        let m = Msg {
            id: c.id.clone(),
            chat: c.peer.clone(),
            sender,
            sender_device,
            outgoing: c.outgoing,
            ts: c.created_ms,
            received_at: now,
            kind: "call".into(),
            body: json!({"dir": if c.outgoing { "out" } else { "in" }, "result": o.name(), "seconds": c.seconds()})
                .to_string(),
            status: MsgStatus::Delivered as i64,
            delivered_at: Some(now),
            read_at: (!c.outgoing && !unread).then_some(now),
            lamport,
            edited_at: None,
        };
        if self.db().msg_insert(&m)? {
            self.journal("m", &m.id, serde_json::to_value(&m)?).await?;
            self.emit_msg(&m);
            self.emit("chats", json!({}));
            if unread {
                self.emit("incoming", json!({"chat": c.peer, "msg": self.msg_json(&m)}));
            }
        }
        Ok(())
    }

    /// Конверт `call.*` через сервер.
    pub async fn on_call_signal(&mut self, dev: &str, owner: &str, k: &str, b: CallBody) -> Result<()> {
        b.check()?;
        if owner == self.acct()?.login {
            // Звонить своему устройству нельзя.
            return Ok(());
        }
        match k {
            kind::CALL_INVITE => self.recv_invite(dev, owner, &b.call).await,
            kind::CALL_RINGING => {
                if let Some(c) = self.call.as_mut().filter(|c| {
                    c.id == b.call && c.outgoing && c.phase == Phase::Calling && c.invited.iter().any(|d| d == dev)
                }) {
                    c.set_phase(Phase::Ringing);
                    self.emit_call();
                }
                Ok(())
            }
            kind::CALL_ACCEPT => self.recv_accept(dev, owner, b).await,
            kind::CALL_ANSWER => {
                let ok = self
                    .call
                    .as_ref()
                    .is_some_and(|c| c.id == b.call && c.offerer && c.dev.as_deref() == Some(dev) && c.conn == b.conn);
                if let (true, Some(conn), Some(sdp)) = (ok, &b.conn, &b.sdp) {
                    self.host.set_answer(conn, sdp).await?;
                }
                Ok(())
            }
            kind::CALL_ICE => {
                let ok = self
                    .call
                    .as_ref()
                    .is_some_and(|c| c.id == b.call && c.dev.as_deref() == Some(dev) && c.conn == b.conn);
                if let (true, Some(conn), Some(cand)) = (ok, &b.conn, b.candidate)
                    && let Err(e) = self.host.add_candidate(conn, &cand).await
                {
                    tracing_log(&format!("звонок: кандидат ICE не принят: {e}"));
                }
                Ok(())
            }
            kind::CALL_REJECT => self.recv_reject(dev, &b).await,
            kind::CALL_END => self.recv_end(dev, &b).await,
            _ => Ok(()),
        }
    }

    async fn recv_invite(&mut self, dev: &str, owner: &str, id: &str) -> Result<()> {
        if !self.contacts.get(owner).is_some_and(|c| c.trust.sending_allowed()) {
            tracing_log(&format!("вызов от {owner} пропущен: ключ собеседника сменился и не подтверждён"));
            return Ok(());
        }
        match &self.call {
            Some(c) if c.id == id => return Ok(()),
            Some(_) => {
                self.call_signal(dev, kind::CALL_REJECT, &CallBody::new(id).reason("busy")).await?;
                return Ok(());
            }
            None => {}
        }
        tracing_log(&format!("звонок {id}: входящий от {owner}"));
        let mut c = Call::new(id, owner, false, Phase::Incoming);
        c.dev = Some(dev.to_owned());
        self.call = Some(c);
        self.emit_call();
        self.call_signal(dev, kind::CALL_RINGING, &CallBody::new(id)).await?;
        Ok(())
    }

    /// Ответ собеседника (мы позвонили): его offer.
    async fn recv_accept(&mut self, dev: &str, owner: &str, b: CallBody) -> Result<()> {
        let (Some(conn), Some(sdp)) = (b.conn.clone(), b.sdp.clone()) else {
            return Err(Error::Invalid("call.accept без SDP".into()));
        };
        let found = self
            .call
            .as_ref()
            .filter(|c| c.id == b.call && c.outgoing && c.peer == owner)
            .map(|c| (c.id.clone(), c.phase, c.dev.clone(), c.invited.clone()));
        let Some((id, phase, cur, invited)) = found else {
            // Звонка уже нет — пусть устройство перестанет соединяться.
            self.call_signal(dev, kind::CALL_END, &CallBody::new(&b.call).reason("ended")).await?;
            return Ok(());
        };
        match (phase, cur.as_deref()) {
            (Phase::Calling | Phase::Ringing, _) if invited.iter().any(|d| d == dev) => {
                let others: Vec<String> = invited.iter().filter(|d| *d != dev).cloned().collect();
                if let Some(c) = self.call.as_mut() {
                    c.dev = Some(dev.to_owned());
                    c.set_phase(Phase::Connecting);
                }
                for d in others {
                    let _ =
                        self.call_signal(&d, kind::CALL_END, &CallBody::new(&id).reason("answered_elsewhere")).await;
                }
                tracing_log(&format!("звонок {id}: ответили на устройстве {dev}"));
            }
            (Phase::Connecting | Phase::Active, Some(d)) if d == dev => {
                tracing_log(&format!("звонок {id}: собеседник восстанавливает соединение"));
            }
            _ => {
                self.call_signal(dev, kind::CALL_END, &CallBody::new(&id).reason("answered_elsewhere")).await?;
                return Ok(());
            }
        }
        self.emit_call();
        if let Err(e) = self.call_answer_offer(dev, &id, &conn, &sdp).await {
            tracing_log(&format!("звонок {id}: {e}"));
            self.call_end(Outcome::Failed, Some("failed")).await;
        }
        Ok(())
    }

    /// Отказ собеседника (мы позвонили): «отклонён» или «занято».
    async fn recv_reject(&mut self, dev: &str, b: &CallBody) -> Result<()> {
        let Some(c) = self
            .call
            .as_mut()
            .filter(|c| c.id == b.call && c.outgoing && matches!(c.phase, Phase::Calling | Phase::Ringing))
        else {
            return Ok(());
        };
        if !c.invited.iter().any(|d| d == dev) {
            return Ok(());
        }
        c.invited.retain(|d| d != dev);
        // Собеседник один: на каком бы устройстве он ни отказался, остальные перестают звонить.
        match b.reason.as_deref() {
            Some("busy") => self.call_end(Outcome::Busy, Some("busy")).await,
            Some("failed") => self.call_end(Outcome::Failed, Some("declined_elsewhere")).await,
            _ => self.call_end(Outcome::Declined, Some("declined_elsewhere")).await,
        }
        Ok(())
    }

    async fn recv_end(&mut self, dev: &str, b: &CallBody) -> Result<()> {
        let Some(c) = self.call.as_mut().filter(|c| c.id == b.call) else { return Ok(()) };
        let reason = b.reason.as_deref().unwrap_or("hangup");
        if c.outgoing {
            if c.dev.as_deref() == Some(dev) {
                let o = if c.phase == Phase::Active { Outcome::Answered } else { Outcome::Failed };
                self.call_end(o, None).await;
            } else if matches!(c.phase, Phase::Calling | Phase::Ringing) && c.invited.iter().any(|d| d == dev) {
                c.invited.retain(|d| d != dev);
                if c.invited.is_empty() {
                    self.call_end(Outcome::NoAnswer, None).await;
                }
            }
            return Ok(());
        }
        if c.dev.as_deref() != Some(dev) {
            return Ok(());
        }
        let o = match (reason, c.phase) {
            ("answered_elsewhere" | "declined_elsewhere" | "busy", _) => Outcome::Elsewhere,
            (_, Phase::Incoming) => Outcome::Missed,
            (_, Phase::Active) => Outcome::Answered,
            _ => Outcome::Failed,
        };
        self.call_end(o, None).await;
        Ok(())
    }

    /// Событие хозяина WebRTC для соединения звонка.
    pub async fn on_call_rtc(&mut self, ev: RtcEvent) -> Result<()> {
        let Some(c) = self.call.as_mut() else { return Ok(()) };
        let (id, dev) = (c.id.clone(), c.dev.clone().unwrap_or_default());
        match ev {
            RtcEvent::Candidate { conn, candidate } => {
                self.call_signal(&dev, kind::CALL_ICE, &CallBody::new(&id).conn(&conn).candidate(candidate)).await?;
            }
            RtcEvent::State { state, .. } => {
                let was = (c.phase, c.bad_since.is_some());
                match state {
                    ConnState::Connected => {
                        c.bad_since = None;
                        if c.phase == Phase::Connecting {
                            tracing_log(&format!(
                                "звонок {id}: соединение за {} мс после ответа",
                                c.phase_at.elapsed().as_millis()
                            ));
                            c.set_phase(Phase::Active);
                            c.active_at = Some((Instant::now(), now_ms()));
                        }
                    }
                    ConnState::Disconnected => {
                        c.bad_since.get_or_insert_with(Instant::now);
                    }
                    ConnState::Failed | ConnState::Closed => {
                        // Это соединение больше не оживёт — сразу пробуем новое.
                        let t = Instant::now().checked_sub(RESTART_AFTER).unwrap_or_else(Instant::now);
                        c.bad_since = Some(c.bad_since.map_or(t, |b| b.min(t)));
                    }
                    ConnState::Connecting => {}
                }
                if was != (c.phase, c.bad_since.is_some()) {
                    self.emit_call();
                }
            }
            RtcEvent::Pair { local, remote, .. } => {
                let relay = local == "relay" || remote == "relay";
                tracing_log(&format!("звонок {id}: {local} ↔ {remote}"));
                if c.relay != relay {
                    c.relay = relay;
                    self.emit_call();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Таймеры звонка: ожидание ответа, соединения, восстановление после разрыва.
    pub async fn call_tick(&mut self) {
        let Some(c) = &self.call else { return };
        let secs = Duration::from_secs;
        let gone = |devs: &[String]| devs.iter().all(|d| !self.dev_online(d));
        let end = match c.phase {
            Phase::Calling | Phase::Ringing if c.created.elapsed() > secs(CALL_RING_SECS) => {
                Some((Outcome::NoAnswer, Some("timeout")))
            }
            Phase::Calling | Phase::Ringing if c.created.elapsed() > GONE_AFTER && gone(&c.invited) => {
                Some((Outcome::NoAnswer, None))
            }
            Phase::Incoming if c.created.elapsed() > secs(CALL_INCOMING_SECS) => Some((Outcome::Missed, None)),
            Phase::Incoming
                if c.created.elapsed() > GONE_AFTER && c.dev.as_deref().is_some_and(|d| !self.dev_online(d)) =>
            {
                Some((Outcome::Missed, None))
            }
            Phase::Connecting if c.phase_at.elapsed() > secs(CALL_CONNECT_SECS) => {
                Some((Outcome::Failed, Some("failed")))
            }
            Phase::Active if c.bad_since.is_some_and(|t| t.elapsed() > secs(CALL_LOST_SECS)) => {
                Some((Outcome::Answered, Some("lost")))
            }
            _ => None,
        };
        if let Some((o, reason)) = end {
            self.call_end(o, reason).await;
            return;
        }
        let restart = c.offerer
            && matches!(c.phase, Phase::Connecting | Phase::Active)
            && c.bad_since.is_some_and(|t| t.elapsed() >= RESTART_AFTER)
            && c.restarted_at.is_none_or(|t| t.elapsed() >= RESTART_EVERY)
            && self.ws.as_ref().is_some_and(|w| w.is_open());
        if !restart {
            return;
        }
        let (id, dev) = (c.id.clone(), c.dev.clone().unwrap_or_default());
        if let Some(c) = self.call.as_mut() {
            c.restarted_at = Some(Instant::now());
        }
        tracing_log(&format!("звонок {id}: связь прервалась — новое соединение"));
        let conn = new_conn_id();
        if let Err(e) = self.call_offer(&dev, &id, &conn).await {
            tracing_log(&format!("звонок {id}: новое соединение не создано: {e}"));
        }
    }

    /// Движок останавливается: положить трубку.
    pub async fn call_shutdown(&mut self) {
        if let Some(c) = &self.call {
            let (o, reason) = match c.phase {
                Phase::Active => (Outcome::Answered, "hangup"),
                Phase::Incoming => (Outcome::Missed, "declined"),
                _ => (if c.outgoing { Outcome::Cancelled } else { Outcome::Failed }, "hangup"),
            };
            self.call_end(o, Some(reason)).await;
        }
    }
}
