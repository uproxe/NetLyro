//! Соединения WebRTC делает «хозяин» движка: приложение Flutter (flutter_webrtc, libwebrtc) или
//! тестовый клиент (webrtc-rs). Движок решает, когда и с кем соединяться и что отправлять, а хозяин
//! только выполняет команды и сообщает о событиях.

use async_trait::async_trait;

use crate::Result;
use crate::client::IceServer;
use crate::p2p::IceCandidate;

/// Состояние соединения WebRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl ConnState {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "connected" => Self::Connected,
            "disconnected" => Self::Disconnected,
            "failed" => Self::Failed,
            "closed" => Self::Closed,
            _ => Self::Connecting,
        }
    }
}

/// События от хозяина.
#[derive(Debug, Clone)]
pub enum RtcEvent {
    /// Свой кандидат ICE — движок отправит его собеседнику.
    Candidate {
        conn: String,
        candidate: IceCandidate,
    },
    State {
        conn: String,
        state: ConnState,
    },
    /// Канал открыт (свой или созданный собеседником).
    ChannelOpen {
        conn: String,
        label: String,
    },
    Text {
        conn: String,
        label: String,
        text: String,
    },
    Binary {
        conn: String,
        label: String,
        data: Vec<u8>,
    },
    ChannelClosed {
        conn: String,
        label: String,
    },
    /// Выбранная пара кандидатов (для показа «напрямую / через сервер»).
    Pair {
        conn: String,
        local: String,
        remote: String,
    },
}

/// Команды хозяину. Все методы, кроме закрытия, возвращают ошибку, если соединения нет.
#[async_trait]
pub trait RtcHost: Send + Sync + 'static {
    /// Новое соединение с номером `conn`.
    async fn create(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()>;
    /// Создать канал `msg` и offer; вернуть SDP (кандидаты — событиями).
    async fn offer(&self, conn: &str) -> Result<String>;
    /// Принять offer, вернуть SDP ответа.
    async fn answer(&self, conn: &str, offer_sdp: &str) -> Result<String>;
    async fn set_answer(&self, conn: &str, sdp: &str) -> Result<()>;
    async fn add_candidate(&self, conn: &str, candidate: &IceCandidate) -> Result<()>;
    /// Открыть свой канал и дождаться, пока он откроется.
    async fn open_channel(&self, conn: &str, label: &str) -> Result<()>;
    async fn send_text(&self, conn: &str, label: &str, text: &str) -> Result<()>;
    /// Отправить двоичный кадр. Хозяин сам ждёт, пока в канале больше 1 МиБ неотправленного,
    /// и продолжает, когда меньше 256 КиБ.
    async fn send_binary(&self, conn: &str, label: &str, data: &[u8]) -> Result<()>;
    async fn close_channel(&self, conn: &str, label: &str);
    async fn close(&self, conn: &str);
    /// Новое соединение для звонка: одна аудиодорожка с микрофона (Opus), звук собеседника хозяин
    /// воспроизводит сам. `offer`, `answer`, `set_answer`, `add_candidate` и `close` работают с ним так
    /// же, только `offer` не создаёт канал `msg`.
    async fn create_call(&self, conn: &str, ice: &[IceServer], relay_only: bool) -> Result<()>;
    /// Выключить (`true`) или включить микрофон в звонке.
    async fn set_muted(&self, conn: &str, muted: bool) -> Result<()>;
}
