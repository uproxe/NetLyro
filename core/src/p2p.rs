//! Прямое соединение между устройствами: сигнализация WebRTC и формат данных в каналах.
//!
//! Само соединение WebRTC создаёт клиент (flutter_webrtc на этапе 5, webrtc-rs в тестовом
//! клиенте). Ядро задаёт, что и в каком виде передаётся, и проверяет это:
//!
//! - сигнализация (offer, answer, кандидаты ICE, закрытие) — конверты Olm через сервер
//!   (`signal`), у каждого соединения свой номер `conn`;
//! - канал `msg` — надёжный упорядоченный, в нём только сообщения Olm (текстовые кадры JSON);
//! - канал `file-<id>` — на каждую передачу файла, двоичные кадры: 8 байт номера куска + шифротекст.

use serde::{Deserialize, Serialize};

use crate::sessions::WireOlm;
use crate::util::{b64, b64_decode, random_id};
use crate::{Error, Result};

/// Метка канала сообщений.
pub const MSG_CHANNEL: &str = "msg";
/// Префикс метки канала файла.
pub const FILE_CHANNEL_PREFIX: &str = "file-";
/// Пауза отправки, когда в буфере канала больше 1 МиБ…
pub const BUFFER_HIGH: usize = 1024 * 1024;
/// …и продолжение, когда меньше 256 КиБ.
pub const BUFFER_LOW: usize = 256 * 1024;
/// Соединение без дела закрывается через 3 минуты.
pub const IDLE_CLOSE_SECS: u64 = 180;
/// Сколько ждать установления соединения, прежде чем начать заново.
pub const CONNECT_TIMEOUT_SECS: u64 = 30;

/// Новый номер соединения.
pub fn new_conn_id() -> String {
    random_id(12)
}

/// «Вежливая» сторона при встречном вызове — устройство с меньшим идентификатором:
/// оно уступает (закрывает своё соединение и отвечает на чужое), другое игнорирует встречный offer.
pub fn is_polite(my_device: &str, peer_device: &str) -> bool {
    my_device < peer_device
}

/// Что делать с пришедшим offer, когда у нас уже есть соединение с этим устройством.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferAction {
    /// Новое соединение — принять (своего нет или оно закрыто).
    Accept,
    /// Тот же `conn` — повторное согласование (например, перезапуск ICE): ответить в рамках него.
    Renegotiate,
    /// Встречный вызов, мы уступаем: закрыть своё и ответить на чужое.
    YieldAndAccept,
    /// Встречный вызов, мы не уступаем: игнорировать.
    Ignore,
}

/// Решение о входящем offer. `current` — номер нашего текущего соединения с этим устройством и
/// установлено ли оно.
pub fn on_offer(my_device: &str, peer_device: &str, current: Option<(&str, bool)>, offer_conn: &str) -> OfferAction {
    match current {
        None => OfferAction::Accept,
        Some((c, _)) if c == offer_conn => OfferAction::Renegotiate,
        // Установленное соединение собеседник заменяет новым (например, после смены сети у него).
        Some((_, true)) => OfferAction::YieldAndAccept,
        Some((_, false)) if is_polite(my_device, peer_device) => OfferAction::YieldAndAccept,
        Some((_, false)) => OfferAction::Ignore,
    }
}

/// Кандидат ICE в формате WebRTC (`RTCIceCandidateInit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IceCandidate {
    pub candidate: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp_mid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "sdpMLineIndex")]
    pub sdp_mline_index: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username_fragment: Option<String>,
}

/// Тело конвертов сигнализации (`rtc.*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtcBody {
    pub conn: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<IceCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl RtcBody {
    pub fn sdp(conn: &str, sdp: &str) -> Self {
        Self { conn: conn.into(), sdp: Some(sdp.into()), candidate: None, reason: None }
    }
    pub fn ice(conn: &str, c: IceCandidate) -> Self {
        Self { conn: conn.into(), sdp: None, candidate: Some(c), reason: None }
    }
    pub fn close(conn: &str, reason: &str) -> Self {
        Self { conn: conn.into(), sdp: None, candidate: None, reason: Some(reason.into()) }
    }
}

/// Звонок: сколько вызывающий ждёт ответа.
pub const CALL_RING_SECS: u64 = 45;
/// Сколько звонит входящий, если от вызывающего больше ничего не пришло.
pub const CALL_INCOMING_SECS: u64 = 60;
/// Сколько ждать установления соединения звонка после ответа.
pub const CALL_CONNECT_SECS: u64 = 30;
/// Через сколько секунд без связи звонок завершается (до этого — попытки восстановить соединение).
pub const CALL_LOST_SECS: u64 = 20;

/// Тело конвертов звонка (`call.*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallBody {
    /// Номер звонка (случайный, его выбирает вызывающий).
    pub call: String,
    /// Соединение звонка (`call.accept`, `call.answer`, `call.ice`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<IceCandidate>,
    /// Причина отказа или завершения.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Вид звонка (`audio`) — в `call.invite`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
}

impl CallBody {
    pub fn new(call: &str) -> Self {
        Self { call: call.into(), conn: None, sdp: None, candidate: None, reason: None, media: None }
    }
    pub fn conn(mut self, conn: &str) -> Self {
        self.conn = Some(conn.into());
        self
    }
    pub fn sdp(mut self, sdp: &str) -> Self {
        self.sdp = Some(sdp.into());
        self
    }
    pub fn candidate(mut self, c: IceCandidate) -> Self {
        self.candidate = Some(c);
        self
    }
    pub fn reason(mut self, r: &str) -> Self {
        self.reason = Some(r.into());
        self
    }
    pub fn media(mut self, m: &str) -> Self {
        self.media = Some(m.into());
        self
    }

    /// Номер звонка и соединения — короткие строки.
    pub fn check(&self) -> Result<()> {
        let ok = |s: &str| !s.is_empty() && s.len() <= 64;
        if !ok(&self.call) || self.conn.as_deref().is_some_and(|c| !ok(c)) {
            return Err(Error::Invalid("номер звонка или соединения".into()));
        }
        if self.reason.as_deref().is_some_and(|r| r.len() > 64) {
            return Err(Error::Invalid("причина".into()));
        }
        Ok(())
    }
}

/// Поле `data` запроса `signal`: base64 от JSON сообщения Olm.
pub fn encode_signal(w: &WireOlm) -> String {
    b64(serde_json::to_vec(w).expect("сериализация"))
}

/// Разбор поля `data` события `signal`.
pub fn decode_signal(data: &str) -> Result<WireOlm> {
    let raw = b64_decode(data)?;
    if raw.len() > 96 * 1024 {
        return Err(Error::Invalid("сигнализация слишком большая".into()));
    }
    Ok(serde_json::from_slice(&raw)?)
}

/// Кадр канала `msg`: JSON сообщения Olm.
pub fn encode_msg_frame(w: &WireOlm) -> String {
    serde_json::to_string(w).expect("сериализация")
}

pub fn decode_msg_frame(s: &str) -> Result<WireOlm> {
    if s.len() > 128 * 1024 {
        return Err(Error::Invalid("кадр слишком большой".into()));
    }
    Ok(serde_json::from_str(s)?)
}

/// Метка канала файла.
pub fn file_channel_label(file_id: &str) -> String {
    format!("{FILE_CHANNEL_PREFIX}{file_id}")
}

/// Идентификатор файла из метки канала.
pub fn file_id_from_label(label: &str) -> Option<&str> {
    label.strip_prefix(FILE_CHANNEL_PREFIX).filter(|s| !s.is_empty() && s.len() <= 64)
}

/// Кадр куска файла: номер (8 байт, big-endian) + шифротекст.
pub fn encode_chunk_frame(index: u64, sealed: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(8 + sealed.len());
    f.extend_from_slice(&index.to_be_bytes());
    f.extend_from_slice(sealed);
    f
}

pub fn decode_chunk_frame(f: &[u8]) -> Result<(u64, &[u8])> {
    if f.len() < 8 + crate::files::TAG_SIZE || f.len() > 8 + crate::files::CHUNK_SIZE + crate::files::TAG_SIZE {
        return Err(Error::Invalid("размер кадра файла".into()));
    }
    let mut n = [0u8; 8];
    n.copy_from_slice(&f[..8]);
    Ok((u64::from_be_bytes(n), &f[8..]))
}

/// Управление передачей файла — конверты в канале `msg` (внутри Olm).
pub mod file_kind {
    /// Получатель согласен: `{id}`.
    pub const ACCEPT: &str = "file.accept";
    /// Получатель отказался: `{id}`.
    pub const REJECT: &str = "file.reject";
    /// Продолжить с куска: `{id, from}`.
    pub const RESUME: &str = "file.resume";
    /// Отмена любой стороной: `{id, reason}`.
    pub const CANCEL: &str = "file.cancel";
    /// Получатель проверил файл: `{id, ok}`.
    pub const DONE: &str = "file.done";
    /// Канал файла открыт у получателя и тот готов принимать куски: `{id}`. Без этого первые куски
    /// могли прийти раньше, чем приложение начало слушать канал, — libwebrtc копит их и при выдаче
    /// иногда меняет порядок.
    pub const READY: &str = "file.ready";
}

/// Тело управляющих конвертов файла.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileControl {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl FileControl {
    pub fn id(id: &str) -> Self {
        Self { id: id.into(), from: None, ok: None, reason: None }
    }
}

/// Тип выбранной пары кандидатов ICE (для журнала и проверок): `host`, `srflx`, `prflx`, `relay`.
pub fn candidate_type(candidate: &str) -> Option<&str> {
    let mut it = candidate.split_whitespace();
    while let Some(w) = it.next() {
        if w == "typ" {
            return it.next();
        }
    }
    None
}
