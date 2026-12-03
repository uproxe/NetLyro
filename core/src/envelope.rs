//! Конверт — то, что лежит внутри сообщения Olm: кто, кому, когда, что.
//!
//! Olm доказывает, каким ключом Curve25519 зашифровано сообщение. Конверт добавляет
//! явные адреса, и получатель сверяет их с проверенным списком устройств: сообщение,
//! переадресованное сервером другому устройству или подписанное «чужим» отправителем,
//! отвергается. Повторы отсекаются по идентификатору, сигнализация ещё и по времени.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::account::{ListedDevice, parse_curve};
use crate::device::DeviceIdentity;
use crate::sessions::{SessionStore, WireOlm};
use crate::util::random_id;
use crate::{Error, Result};

/// Виды конвертов.
pub mod kind {
    /// Сообщение: текст или предложение файла (ключ файла внутри).
    pub const MSG: &str = "msg";
    /// Подтверждение получения конвертов с `rid` («доставлено»).
    pub const ACK: &str = "ack";
    /// Прочитано.
    pub const READ: &str = "read";
    /// Правка своего непрочитанного сообщения и отказ получателя (уже прочитано).
    pub const EDIT: &str = "edit";
    pub const EDIT_REJECT: &str = "edit.reject";
    /// Удаление своего сообщения у всех.
    pub const DELETE: &str = "delete";
    /// Синхронизация между своими устройствами: водяные знаки и пачки событий журнала.
    pub const SYNC_HELLO: &str = "sync.hello";
    pub const SYNC_EVENTS: &str = "sync.events";
    /// Сигнализация WebRTC: offer, answer, кандидаты ICE, сброс.
    pub const RTC_OFFER: &str = "rtc.offer";
    pub const RTC_ANSWER: &str = "rtc.answer";
    pub const RTC_ICE: &str = "rtc.ice";
    pub const RTC_CLOSE: &str = "rtc.close";
    /// Звонок: вызов всем устройствам собеседника, «звонит», ответ с offer нового соединения,
    /// answer вызывающего, кандидаты ICE, отказ («отклонён», «занято»), завершение.
    pub const CALL_INVITE: &str = "call.invite";
    pub const CALL_RINGING: &str = "call.ringing";
    pub const CALL_ACCEPT: &str = "call.accept";
    pub const CALL_ANSWER: &str = "call.answer";
    pub const CALL_ICE: &str = "call.ice";
    pub const CALL_REJECT: &str = "call.reject";
    pub const CALL_END: &str = "call.end";
}

/// Конверты, которые имеют смысл только «сейчас»: для них действует окно по времени.
pub fn is_realtime(kind: &str) -> bool {
    kind.starts_with("rtc.") || kind.starts_with("call.")
}

/// Окно для сигнализации и звонков: ±60 секунд.
pub const REALTIME_WINDOW_MS: i64 = 60_000;

/// Предел размера конверта (открытый текст).
pub const MAX_ENVELOPE: usize = 64 * 1024;

/// Конверт.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub v: u32,
    /// Случайный идентификатор (защита от повторов, дедупликация между устройствами).
    pub id: String,
    pub from_user: String,
    pub from_device: String,
    pub to_user: String,
    pub to_device: String,
    /// Время отправителя, мс.
    pub ts: i64,
    pub kind: String,
    pub body: serde_json::Value,
}

impl Envelope {
    /// Новый конверт со случайным идентификатором.
    pub fn new(
        from_user: &str,
        from_device: &str,
        to_user: &str,
        to_device: &str,
        ts: i64,
        kind: &str,
        body: serde_json::Value,
    ) -> Self {
        Self {
            v: 1,
            id: random_id(16),
            from_user: from_user.into(),
            from_device: from_device.into(),
            to_user: to_user.into(),
            to_device: to_device.into(),
            ts,
            kind: kind.into(),
            body,
        }
    }

    /// Тот же смысл для другого устройства-получателя (идентификатор сохраняется: так
    /// устройства одного пользователя узнают одно и то же сообщение).
    pub fn for_device(&self, to_user: &str, to_device: &str) -> Self {
        let mut e = self.clone();
        e.to_user = to_user.into();
        e.to_device = to_device.into();
        e
    }
}

/// Зашифровать конверт для устройства из проверенного списка.
pub fn seal(sessions: &mut SessionStore, to: &ListedDevice, env: &Envelope) -> Result<WireOlm> {
    if env.to_device != to.id {
        return Err(Error::WrongRecipient);
    }
    let plain = serde_json::to_vec(env)?;
    if plain.len() > MAX_ENVELOPE {
        return Err(Error::Invalid("конверт слишком большой".into()));
    }
    sessions.encrypt(&parse_curve(&to.curve)?, &plain)
}

/// Кто я — для проверки адреса.
pub struct Me<'a> {
    pub login: &'a str,
    pub device: &'a mut DeviceIdentity,
}

/// Расшифровать и проверить конверт от устройства `from` (из проверенного списка пользователя `from_login`).
pub fn open(
    sessions: &mut SessionStore,
    me: Me<'_>,
    from_login: &str,
    from: &ListedDevice,
    wire: &WireOlm,
    guard: &mut ReplayGuard,
    now_ms: i64,
) -> Result<Envelope> {
    let plain = sessions.decrypt(me.device, &parse_curve(&from.curve)?, wire)?;
    if plain.len() > MAX_ENVELOPE {
        return Err(Error::Invalid("конверт слишком большой".into()));
    }
    let env: Envelope = serde_json::from_slice(&plain)?;
    if env.v != 1 {
        return Err(Error::Invalid("версия конверта".into()));
    }
    if env.to_device != me.device.id || env.to_user != me.login {
        return Err(Error::WrongRecipient);
    }
    if env.from_device != from.id || env.from_user != from_login {
        return Err(Error::Invalid("отправитель в конверте не совпадает с ключом сессии".into()));
    }
    guard.check(&env, now_ms)?;
    Ok(env)
}

/// Защита от повторов в памяти. Для сообщений, сохраняемых в базе, повтор дополнительно
/// отсекается по идентификатору в таблице сообщений.
pub struct ReplayGuard {
    seen: HashMap<String, i64>,
    keep_ms: i64,
    cap: usize,
}

impl Default for ReplayGuard {
    fn default() -> Self {
        Self::new(10 * 60_000, 20_000)
    }
}

impl ReplayGuard {
    pub fn new(keep_ms: i64, cap: usize) -> Self {
        Self { seen: HashMap::new(), keep_ms, cap }
    }

    /// Проверка и запоминание.
    pub fn check(&mut self, env: &Envelope, now_ms: i64) -> Result<()> {
        if is_realtime(&env.kind) && (now_ms - env.ts).abs() > REALTIME_WINDOW_MS {
            return Err(Error::Stale);
        }
        if env.id.is_empty() || env.id.len() > 64 {
            return Err(Error::Invalid("идентификатор конверта".into()));
        }
        if self.seen.contains_key(&env.id) {
            return Err(Error::Replay);
        }
        if self.seen.len() >= self.cap {
            let keep = self.keep_ms;
            self.seen.retain(|_, t| now_ms - *t < keep);
            if self.seen.len() >= self.cap {
                // Переполнение — забываем самые старые.
                let mut v: Vec<(String, i64)> = self.seen.drain().collect();
                v.sort_by_key(|(_, t)| std::cmp::Reverse(*t));
                v.truncate(self.cap / 2);
                self.seen = v.into_iter().collect();
            }
        }
        self.seen.insert(env.id.clone(), now_ms);
        Ok(())
    }

    /// Внести идентификатор, уже известный из базы.
    pub fn remember(&mut self, id: &str, now_ms: i64) {
        self.seen.insert(id.to_owned(), now_ms);
    }
}

/// Отпечаток DTLS из SDP (`a=fingerprint:sha-256 AA:BB:…`). Нужен, чтобы показать
/// пользователю и записать в журнал, с каким сертификатом установлено соединение.
pub fn sdp_fingerprint(sdp: &str) -> Option<String> {
    sdp.lines().filter_map(|l| l.trim().strip_prefix("a=fingerprint:")).map(|v| v.trim().to_owned()).next()
}
