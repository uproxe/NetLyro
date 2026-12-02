//! Добавление устройства: защищённый канал ECIES между новым и доверенным устройством
//! (как вход по QR-коду в Matrix, MSC4108). Сервер только пересылает шифротекст.
//!
//! 1. Новое устройство показывает QR-код со своим одноразовым ключом (или 52-значный код).
//! 2. Доверенное устройство сканирует его, открывает канал и показывает проверочный код из 2 цифр.
//! 3. Пользователь вводит эти цифры на новом устройстве. Не совпали — привязка прерывается.
//! 4. Новое устройство сообщает по каналу свои открытые ключи; доверенное сверяет их с запросом
//!    от сервера и после подтверждения пользователем передаёт ключ аккаунта и контакты.

use serde::{Deserialize, Serialize};
use vodozemac::Curve25519PublicKey;
use vodozemac::ecies::{DigitMode, Ecies, EstablishedEcies, InitialMessage, Message};
use zeroize::Zeroizing;

use crate::account::{AccountKey, ListedDevice, SignedDeviceList, parse_ed};
use crate::state::AccountState;
use crate::util::{b64, b64_decode_array, b64url};
use crate::{Error, Result};

/// Строка приложения для вывода ключей ECIES (отличается от Matrix).
const LINK_INFO: &str = "NETLYRO_DEVICE_LINK_V1";
const QR_PREFIX: &str = "netlyro-link:v1:";
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Сообщения по каналу привязки.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum LinkMsg {
    /// Первое сообщение от доверенного устройства.
    Hello { link_id: String, login: String },
    /// Новое устройство подтвердило код и сообщает свои открытые ключи.
    Confirmed { device: ListedDevice, name: String },
    /// Доверенное устройство передаёт ключ аккаунта, новый подписанный список и состояние.
    Bundle(Box<LinkBundle>),
    /// Новое устройство всё сохранило.
    Done,
    /// Отмена с причиной.
    Abort { reason: String },
}

/// Что получает новое устройство.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkBundle {
    pub login: String,
    pub user_id: String,
    /// Закрытый ключ аккаунта, base64.
    pub account_key: String,
    /// Новый список устройств (base64 байтов JSON) и подпись — то же уходит на сервер в `link.approve`.
    pub list: String,
    pub sig: String,
    pub state: AccountState,
}

impl std::fmt::Debug for LinkBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkBundle").field("login", &self.login).field("account_key", &"…").finish_non_exhaustive()
    }
}

impl LinkBundle {
    /// Проверка на новом устройстве: список подписан переданным ключом аккаунта и содержит это устройство.
    pub fn verify(&self, me: &ListedDevice, expected_login: &str) -> Result<AccountKey> {
        if self.login != expected_login {
            return Err(Error::Invalid("пакет для другого аккаунта".into()));
        }
        let secret = Zeroizing::new(b64_decode_array::<32>(&self.account_key)?);
        let key = AccountKey::from_bytes(&secret);
        let signed = SignedDeviceList::verify(&self.list, &self.sig, &key.public(), &self.login)?;
        if !signed.list.devices.iter().any(|d| d == me) {
            return Err(Error::Invalid("этого устройства нет в новом списке".into()));
        }
        Ok(key)
    }
}

enum RecipientState {
    Waiting(Ecies),
    Established(EstablishedEcies),
    Confirmed(EstablishedEcies),
    Failed,
}

/// Новое устройство: показывает QR-код и ждёт.
pub struct LinkRecipient {
    link_id: String,
    login: String,
    public: Curve25519PublicKey,
    state: RecipientState,
}

impl LinkRecipient {
    /// `link_id` — из ответа `/link/start`, `login` — аккаунт, к которому привязываемся.
    pub fn new(link_id: &str, login: &str) -> Self {
        let ecies = Ecies::with_info(LINK_INFO);
        Self {
            link_id: link_id.to_owned(),
            login: login.to_owned(),
            public: ecies.public_key(),
            state: RecipientState::Waiting(ecies),
        }
    }

    /// Строка для QR-кода.
    pub fn qr(&self) -> String {
        format!("{QR_PREFIX}{}:{}", self.link_id, b64url(self.public.as_bytes()))
    }

    /// Код для ручного ввода (если нет камеры): 52 символа, группами по 4.
    pub fn manual_code(&self) -> String {
        let s = crockford_encode(self.public.as_bytes());
        s.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect::<Vec<_>>().join("-")
    }

    /// Первое сообщение от доверенного устройства. После него пользователь вводит код.
    pub fn receive_initial(&mut self, data: &str) -> Result<LinkMsg> {
        let state = std::mem::replace(&mut self.state, RecipientState::Failed);
        let RecipientState::Waiting(ecies) = state else {
            return Err(Error::Invalid("канал уже открыт".into()));
        };
        let initial = InitialMessage::decode(data.trim()).map_err(|e| Error::Decrypt(e.to_string()))?;
        let r = ecies.establish_inbound_channel(&initial).map_err(|e| Error::Decrypt(e.to_string()))?;
        let msg: LinkMsg = serde_json::from_slice(&r.message)?;
        match &msg {
            LinkMsg::Hello { link_id, login } if *link_id == self.link_id && *login == self.login => {}
            _ => return Err(Error::Invalid("приветствие для другого запроса".into())),
        }
        self.state = RecipientState::Established(r.ecies);
        Ok(msg)
    }

    /// Пользователь ввёл 2 цифры с экрана доверенного устройства. Ошибка — канал закрывается,
    /// привязку нужно начать заново (перебирать коды нельзя).
    pub fn confirm_code(&mut self, entered: &str) -> Result<()> {
        let state = std::mem::replace(&mut self.state, RecipientState::Failed);
        let RecipientState::Established(ecies) = state else {
            return Err(Error::NotConfirmed);
        };
        let digits: String = entered.chars().filter(char::is_ascii_digit).collect();
        let expected = format!("{:02}", ecies.check_code().to_digit(DigitMode::AllowLeadingZero));
        if digits != expected {
            return Err(Error::CodeMismatch);
        }
        self.state = RecipientState::Confirmed(ecies);
        Ok(())
    }

    /// Отправить по каналу (только после подтверждения кода).
    pub fn send(&mut self, msg: &LinkMsg) -> Result<String> {
        match &mut self.state {
            RecipientState::Confirmed(e) => Ok(e.encrypt(&serde_json::to_vec(msg)?).encode()),
            _ => Err(Error::NotConfirmed),
        }
    }

    /// Принять сообщение по каналу (только после подтверждения кода).
    pub fn receive(&mut self, data: &str) -> Result<LinkMsg> {
        match &mut self.state {
            RecipientState::Confirmed(e) => {
                let m = Message::decode(data.trim()).map_err(|e| Error::Decrypt(e.to_string()))?;
                let plain = Zeroizing::new(e.decrypt(&m).map_err(|e| Error::Decrypt(e.to_string()))?);
                Ok(serde_json::from_slice(&plain)?)
            }
            _ => Err(Error::NotConfirmed),
        }
    }
}

/// Доверенное устройство: сканирует QR-код нового.
pub struct LinkInitiator {
    link_id: String,
    ecies: EstablishedEcies,
}

impl LinkInitiator {
    /// `scanned` — строка из QR-кода или введённый вручную код. `pending_link_id` — запрос,
    /// который пользователь выбрал на экране (обязателен для ручного кода).
    /// Возвращает канал и первое сообщение для пересылки через `link.relay`.
    pub fn start(scanned: &str, pending_link_id: Option<&str>, login: &str) -> Result<(Self, String)> {
        let s = scanned.trim();
        let (link_id, key) = if let Some(rest) = s.strip_prefix(QR_PREFIX) {
            let (id, k) = rest.split_once(':').ok_or_else(|| Error::Invalid("QR-код привязки".into()))?;
            if let Some(p) = pending_link_id
                && p != id
            {
                return Err(Error::Invalid("QR-код от другого запроса".into()));
            }
            (id.to_owned(), b64_decode_array::<32>(k)?)
        } else {
            let id = pending_link_id.ok_or_else(|| Error::Invalid("выберите запрос на привязку".into()))?;
            (id.to_owned(), crockford_decode(s)?)
        };
        let their = Curve25519PublicKey::from_bytes(key);
        crate::account::check_curve(&their)?;
        let hello = serde_json::to_vec(&LinkMsg::Hello { link_id: link_id.clone(), login: login.to_owned() })?;
        let r = Ecies::with_info(LINK_INFO)
            .establish_outbound_channel(their, &hello)
            .map_err(|e| Error::WeakKey(e.to_string()))?;
        Ok((Self { link_id, ecies: r.ecies }, r.message.encode()))
    }

    /// Запрос, к которому относится канал.
    pub fn link_id(&self) -> &str {
        &self.link_id
    }

    /// Проверочный код (2 цифры) — показать пользователю.
    pub fn check_code(&self) -> String {
        format!("{:02}", self.ecies.check_code().to_digit(DigitMode::AllowLeadingZero))
    }

    pub fn send(&mut self, msg: &LinkMsg) -> Result<String> {
        let plain = Zeroizing::new(serde_json::to_vec(msg)?);
        Ok(self.ecies.encrypt(&plain).encode())
    }

    pub fn receive(&mut self, data: &str) -> Result<LinkMsg> {
        let m = Message::decode(data.trim()).map_err(|e| Error::Decrypt(e.to_string()))?;
        let plain = self.ecies.decrypt(&m).map_err(|e| Error::Decrypt(e.to_string()))?;
        Ok(serde_json::from_slice(&plain)?)
    }

    /// Сверка ключей нового устройства: пришедшие по каналу и в запросе от сервера.
    pub fn check_device(confirmed: &ListedDevice, from_server: &ListedDevice) -> Result<()> {
        if confirmed != from_server {
            return Err(Error::Invalid("ключи нового устройства не совпадают с запросом сервера".into()));
        }
        crate::account::parse_curve(&confirmed.curve)?;
        parse_ed(&confirmed.ed)?;
        Ok(())
    }

    /// Пакет для нового устройства.
    pub fn bundle(
        account: &AccountKey,
        login: &str,
        user_id: &str,
        new_list: &SignedDeviceList,
        state: AccountState,
    ) -> LinkMsg {
        let (list, sig) = new_list.to_wire();
        LinkMsg::Bundle(Box::new(LinkBundle {
            login: login.to_owned(),
            user_id: user_id.to_owned(),
            account_key: b64(*account.to_bytes()),
            list,
            sig,
            state,
        }))
    }
}

/// Crockford base32 без дополнения (32 байта → 52 символа).
pub fn crockford_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in data {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(CROCKFORD[((buf >> bits) & 31) as usize] as char);
        }
        buf &= (1 << bits) - 1;
    }
    if bits > 0 {
        out.push(CROCKFORD[((buf << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// Разбор ручного кода: регистр, пробелы и дефисы не важны; O читается как 0, I и L — как 1.
pub fn crockford_decode(s: &str) -> Result<[u8; 32]> {
    let mut out = Vec::with_capacity(32);
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.chars().filter(|c| !matches!(c, ' ' | '-' | '\t' | '\n' | '\r')) {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        let v = CROCKFORD
            .iter()
            .position(|&a| a as char == c)
            .ok_or_else(|| Error::Invalid("недопустимый символ в коде".into()))?;
        buf = (buf << 5) | v as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
        buf &= (1 << bits) - 1;
    }
    out.try_into().map_err(|_| Error::Invalid("в коде должно быть 52 символа".into()))
}
