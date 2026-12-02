//! Зашифрованное состояние аккаунта на сервере: список контактов с отметками проверки и
//! правила очистки. Сервер хранит только шифротекст; ключ выводится из ключа аккаунта,
//! который есть лишь на доверенных устройствах.

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::account::AccountKey;
use crate::store::CleanupPolicy;
use crate::util::{b64, b64_decode, random_bytes};
use crate::{Error, Result};

const INFO: &[u8] = b"netlyro-account-state-v1";
const AAD: &[u8] = b"netlyro-account-state-v1";

/// Предел открытого текста: на сервере не больше 64 КБ шифротекста (одноразовое число и тег — 28 байт).
pub const MAX_STATE: usize = 64 * 1024 - 28;

/// Контакт в общем состоянии.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateContact {
    pub login: String,
    pub account_key: String,
    pub verified: bool,
    #[serde(default)]
    pub name: String,
}

/// Состояние аккаунта.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountState {
    pub contacts: Vec<StateContact>,
    pub cleanup: CleanupPolicy,
    /// Время изменения, мс (при конфликте выигрывает новее).
    pub updated: i64,
}

fn state_key(account: &AccountKey) -> Zeroizing<[u8; 32]> {
    let secret = account.to_bytes();
    let hk = Hkdf::<Sha256>::new(None, secret.as_slice());
    let mut out = Zeroizing::new([0u8; 32]);
    hk.expand(INFO, out.as_mut_slice()).expect("32 байта — допустимая длина HKDF");
    out
}

impl AccountState {
    /// Зашифровать для `state.put` (base64).
    pub fn seal(&self, account: &AccountKey) -> Result<String> {
        let plain = Zeroizing::new(serde_json::to_vec(self)?);
        if plain.len() > MAX_STATE {
            return Err(Error::Invalid("состояние аккаунта слишком большое".into()));
        }
        let key = state_key(account);
        let aead = Aes256Gcm::new_from_slice(key.as_slice()).expect("длина ключа 32");
        let nonce_bytes = random_bytes::<12>();
        let ct = aead
            .encrypt(&Nonce::<Aes256Gcm>::from(nonce_bytes), Payload { msg: &plain, aad: AAD })
            .map_err(|_| Error::Invalid("шифрование состояния".into()))?;
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(b64(out))
    }

    /// Расшифровать полученное от сервера.
    pub fn open(data: &str, account: &AccountKey) -> Result<Self> {
        let raw = b64_decode(data)?;
        if raw.len() < 12 + 16 {
            return Err(Error::Decrypt("состояние аккаунта".into()));
        }
        let key = state_key(account);
        let aead = Aes256Gcm::new_from_slice(key.as_slice()).expect("длина ключа 32");
        let mut n = [0u8; 12];
        n.copy_from_slice(&raw[..12]);
        let plain = Zeroizing::new(
            aead.decrypt(&Nonce::<Aes256Gcm>::from(n), Payload { msg: &raw[12..], aad: AAD })
                .map_err(|_| Error::Decrypt("состояние аккаунта повреждено или ключ другой".into()))?,
        );
        Ok(serde_json::from_slice(&plain)?)
    }
}
