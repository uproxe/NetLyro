//! Общее ядро NetLyro — одна реализация криптографии и хранения для всех клиентов
//! (Windows, Linux, macOS, Android).
//!
//! Что здесь есть:
//! - [`account`] — ключ аккаунта и подписанный список устройств (формат совпадает с сервером);
//! - [`device`] — личность устройства (учётная запись Olm), одноразовые ключи, подпись входа;
//! - [`sessions`] — сессии Olm (Double Ratchet) с каждым устройством собеседника;
//! - [`envelope`] — конверт сообщения или сигнализации внутри Olm и защита от повтора;
//! - [`trust`] — доверие к контактам: закреплённый ключ, проверка, откат, подмена устройств;
//! - [`safety`] — защитный код из 60 цифр и ссылки контактов;
//! - [`files`] — шифрование файлов по фрагментам (AES-256-GCM) и проверка целостности;
//! - [`state`] — шифрование состояния аккаунта, которое хранится на сервере;
//! - [`link`] — добавление нового устройства через QR-код (ECIES);
//! - [`store`] — зашифрованная локальная база (SQLCipher) и автоочистка истории;
//! - [`keystore`] — защита ключа базы средствами ОС;
//! - [`p2p`] — сигнализация WebRTC и формат данных в каналах прямого соединения;
//! - [`transfer`] — передача файла с диска на диск с продолжением после обрыва;
//! - [`vault`] — файлы «Избранного» на устройстве: хранятся зашифрованными, своим устройствам
//!   отдаются как есть;
//! - [`client`] — связь с сервером-координатором (HTTPS, WebSocket, проверка сертификата);
//! - [`engine`] — движок клиента: аккаунт, контакты, переписка, файлы, синхронизация своих
//!   устройств, привязка устройств; интерфейс общается с ним запросами и событиями JSON.
//!
//! Собственных криптографических алгоритмов здесь нет: Olm и ECIES — из vodozemac,
//! AES-GCM, SHA-256, HKDF, Argon2id — из RustCrypto, шифрование базы — SQLCipher.

pub mod account;
#[cfg(feature = "net")]
pub mod client;
pub mod device;
#[cfg(feature = "net")]
pub mod engine;
pub mod envelope;
pub mod files;
pub mod keystore;
pub mod link;
pub mod p2p;
pub mod safety;
pub mod sessions;
pub mod state;
pub mod store;
pub mod transfer;
pub mod trust;
pub mod util;
pub mod vault;

/// Ошибки ядра. Текст — для журнала и отладки; интерфейс показывает пользователю
/// понятное сообщение по варианту ошибки.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("неверные данные: {0}")]
    Invalid(String),
    #[error("подпись не сходится")]
    BadSignature,
    #[error("недопустимый ключ: {0}")]
    WeakKey(String),
    #[error("нет сессии с устройством {0}")]
    NoSession(String),
    #[error("не удалось расшифровать: {0}")]
    Decrypt(String),
    #[error("повторное сообщение")]
    Replay,
    #[error("сообщение устарело или пришло из будущего")]
    Stale,
    #[error("сообщение не для этого устройства")]
    WrongRecipient,
    #[error("откат списка устройств: есть версия {have}, прислали {got}")]
    Rollback { have: i64, got: i64 },
    #[error("ключ аккаунта собеседника изменился")]
    AccountKeyChanged,
    #[error("проверочный код не совпал")]
    CodeMismatch,
    #[error("канал ещё не подтверждён проверочным кодом")]
    NotConfirmed,
    #[error("локальная база: {0}")]
    Db(String),
    #[error("неверный ключ локальной базы или база повреждена")]
    DbKey,
    #[error("хранилище ключей ОС: {0}")]
    Keystore(String),
    #[error("ввод-вывод: {0}")]
    Io(#[from] std::io::Error),
    #[error("сеть: {0}")]
    Net(String),
    #[error("сервер: {message} ({code})")]
    Api { code: String, message: String },
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Invalid(e.to_string())
    }
}

/// Результат операций ядра.
pub type Result<T> = std::result::Result<T, Error>;
