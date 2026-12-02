//! Ключ аккаунта и подписанный список устройств.
//!
//! Ключ аккаунта (Ed25519) есть только на доверенных устройствах владельца. Им подписывается
//! список устройств целиком; собеседники принимают только устройства из подписанного списка
//! и не принимают список с меньшей версией — так сервер не может ни подставить своё
//! устройство, ни «воскресить» отозванное.
//!
//! Формат совпадает с сервером (`server/internal/server/auth.go`): клиент подписывает
//! точные байты JSON, сервер хранит и отдаёт их без изменений.

use serde::{Deserialize, Serialize};
use vodozemac::{Curve25519PublicKey, Ed25519PublicKey, Ed25519SecretKey, Ed25519Signature};
use zeroize::Zeroizing;

use crate::util::{b64, b64_decode};
use crate::{Error, Result};

/// Предел устройств на аккаунт (как на сервере).
pub const MAX_DEVICES: usize = 10;

/// Ключ аккаунта.
pub struct AccountKey {
    secret: Ed25519SecretKey,
}

impl AccountKey {
    /// Новый случайный ключ аккаунта (первое устройство или смена ключа).
    pub fn generate() -> Self {
        Self { secret: Ed25519SecretKey::new() }
    }

    /// Восстановление из 32 байт (из локальной базы или от доверенного устройства).
    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        Self { secret: Ed25519SecretKey::from_slice(bytes) }
    }

    /// Закрытый ключ — только для сохранения в зашифрованной базе и передачи своему устройству.
    pub fn to_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(*self.secret.to_bytes())
    }

    /// Открытый ключ.
    pub fn public(&self) -> Ed25519PublicKey {
        self.secret.public_key()
    }

    /// Открытый ключ в base64 (так он передаётся серверу и собеседникам).
    pub fn public_b64(&self) -> String {
        self.public().to_base64()
    }

    /// Подпись.
    pub fn sign(&self, message: &[u8]) -> Ed25519Signature {
        self.secret.sign(message)
    }
}

/// Устройство в подписанном списке.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListedDevice {
    pub id: String,
    /// Curve25519 устройства (ключ личности Olm), base64.
    pub curve: String,
    /// Ed25519 устройства (ключ подписи Olm), base64.
    pub ed: String,
}

/// Список устройств аккаунта.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceList {
    pub v: u32,
    /// Логин владельца.
    pub user: String,
    pub version: i64,
    pub devices: Vec<ListedDevice>,
}

/// Список с подписью и точными байтами, которые были подписаны.
#[derive(Debug, Clone)]
pub struct SignedDeviceList {
    pub list: DeviceList,
    pub raw: Vec<u8>,
    /// Подпись ключом аккаунта, base64.
    pub sig: String,
}

impl DeviceList {
    /// Новый список.
    pub fn new(login: &str, version: i64, devices: Vec<ListedDevice>) -> Self {
        Self { v: 1, user: login.to_owned(), version, devices }
    }

    /// Подписать ключом аккаунта.
    pub fn sign(&self, key: &AccountKey) -> SignedDeviceList {
        let raw = serde_json::to_vec(self).expect("сериализация списка");
        let sig = key.sign(&raw).to_base64();
        SignedDeviceList { list: self.clone(), raw, sig }
    }

    /// Есть ли устройство в списке.
    pub fn get(&self, id: &str) -> Option<&ListedDevice> {
        self.devices.iter().find(|d| d.id == id)
    }
}

impl SignedDeviceList {
    /// Для отправки серверу: (`list` — base64 байтов JSON, `sig`).
    pub fn to_wire(&self) -> (String, String) {
        (b64(&self.raw), self.sig.clone())
    }

    /// Проверка списка, полученного от сервера: подпись ключом аккаунта, формат, логин,
    /// ключи устройств. Сравнение версий — в [`crate::trust`].
    pub fn verify(list_b64: &str, sig_b64: &str, account_key: &Ed25519PublicKey, login: &str) -> Result<Self> {
        let raw = b64_decode(list_b64)?;
        if raw.is_empty() || raw.len() > 8 * 1024 {
            return Err(Error::Invalid("размер списка устройств".into()));
        }
        let sig = Ed25519Signature::from_base64(sig_b64.trim()).map_err(|_| Error::BadSignature)?;
        account_key.verify(&raw, &sig).map_err(|_| Error::BadSignature)?;
        let list: DeviceList = serde_json::from_slice(&raw)?;
        if list.v != 1
            || list.user != login
            || list.version < 1
            || list.devices.is_empty()
            || list.devices.len() > MAX_DEVICES
        {
            return Err(Error::Invalid("поля списка устройств".into()));
        }
        let mut seen = std::collections::HashSet::new();
        for d in &list.devices {
            if !seen.insert(d.id.as_str()) {
                return Err(Error::Invalid("повтор устройства в списке".into()));
            }
            if !valid_device_id(&d.id) {
                return Err(Error::Invalid("идентификатор устройства".into()));
            }
            parse_curve(&d.curve)?;
            parse_ed(&d.ed)?;
        }
        Ok(Self { list, raw, sig: sig_b64.trim().to_owned() })
    }
}

/// Идентификатор устройства: 16–64 символа base64url (как на сервере).
pub fn valid_device_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Разбор открытого ключа аккаунта или устройства Ed25519.
pub fn parse_ed(s: &str) -> Result<Ed25519PublicKey> {
    Ed25519PublicKey::from_base64(s.trim()).map_err(|e| Error::Invalid(format!("ключ Ed25519: {e}")))
}

/// Разбор ключа Curve25519 с отказом от «слабых» ключей.
pub fn parse_curve(s: &str) -> Result<Curve25519PublicKey> {
    let k = Curve25519PublicKey::from_base64(s.trim()).map_err(|e| Error::Invalid(format!("ключ Curve25519: {e}")))?;
    check_curve(&k)?;
    Ok(k)
}

/// Точки малого порядка Curve25519 (со сброшенным старшим битом) — по списку libsodium.
/// С таким ключом общий секрет Диффи — Хеллмана был бы предсказуемым. vodozemac с версии 0.10
/// сам отвергает такой секрет; эта проверка — второй рубеж, тот же, что на сервере.
const LOW_ORDER: [[u8; 32]; 7] = [
    [0; 32],
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [
        0xe0, 0xeb, 0x7a, 0x7c, 0x3b, 0x41, 0xb8, 0xae, 0x16, 0x56, 0xe3, 0xfa, 0xf1, 0x9f, 0xc4, 0x6a, 0xda, 0x09,
        0x8d, 0xeb, 0x9c, 0x32, 0xb1, 0xfd, 0x86, 0x62, 0x05, 0x16, 0x5f, 0x49, 0xb8, 0x00,
    ],
    [
        0x5f, 0x9c, 0x95, 0xbc, 0xa3, 0x50, 0x8c, 0x24, 0xb1, 0xd0, 0xb1, 0x55, 0x9c, 0x83, 0xef, 0x5b, 0x04, 0x44,
        0x5c, 0xc4, 0x58, 0x1c, 0x8e, 0x86, 0xd8, 0x22, 0x4e, 0xdd, 0xd0, 0x9f, 0x11, 0x57,
    ],
    [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
    ],
    [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
    ],
    [
        0xee, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
    ],
];

/// Отказ от «слабых» ключей Curve25519.
pub fn check_curve(k: &Curve25519PublicKey) -> Result<()> {
    let mut b = k.to_bytes();
    b[31] &= 0x7f;
    if LOW_ORDER.iter().any(|bad| *bad == b) {
        return Err(Error::WeakKey("Curve25519 малого порядка".into()));
    }
    Ok(())
}

/// Строка, которую подписывает ключ устройства при входе (совпадает с сервером).
pub fn login_message(login: &str, device_id: &str, ts: i64) -> Vec<u8> {
    format!("netlyro-login-v1\n{login}\n{device_id}\n{ts}").into_bytes()
}
