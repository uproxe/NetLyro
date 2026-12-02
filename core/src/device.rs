//! Личность устройства: учётная запись Olm (Curve25519 + Ed25519), одноразовые ключи.
//! Закрытые ключи никогда не покидают устройство.

use vodozemac::olm::{Account, AccountPickle};

use crate::account::{ListedDevice, login_message};
use crate::util::{b64, random_id};
use crate::{Error, Result};

/// Сколько одноразовых ключей держать на сервере (как предел сервера).
pub const OTK_TARGET: usize = 50;

/// Устройство этого пользователя.
pub struct DeviceIdentity {
    /// Идентификатор устройства (создаётся здесь, 16 случайных байт).
    pub id: String,
    pub(crate) account: Account,
}

/// Открытый одноразовый ключ для загрузки на сервер.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublicOtk {
    pub id: String,
    pub key: String,
}

impl DeviceIdentity {
    /// Новое устройство.
    pub fn generate() -> Self {
        Self { id: random_id(16), account: Account::new() }
    }

    /// Curve25519 устройства (ключ личности Olm), base64.
    pub fn curve_b64(&self) -> String {
        self.account.curve25519_key().to_base64()
    }

    /// Ed25519 устройства, base64.
    pub fn ed_b64(&self) -> String {
        self.account.ed25519_key().to_base64()
    }

    /// Запись для подписанного списка устройств.
    pub fn listed(&self) -> ListedDevice {
        ListedDevice { id: self.id.clone(), curve: self.curve_b64(), ed: self.ed_b64() }
    }

    /// Подпись ключом устройства (base64).
    pub fn sign(&self, message: &[u8]) -> String {
        self.account.sign(message).to_base64()
    }

    /// Подпись для входа на сервер.
    pub fn login_signature(&self, login: &str, ts: i64) -> String {
        self.sign(&login_message(login, &self.id, ts))
    }

    /// Новые одноразовые ключи до `OTK_TARGET` с учётом того, сколько ещё есть на сервере.
    /// После успешной загрузки вызовите [`Self::mark_published`].
    pub fn one_time_keys_to_upload(&mut self, on_server: usize) -> Vec<PublicOtk> {
        let need = OTK_TARGET.saturating_sub(on_server);
        if need > 0 && self.account.one_time_keys().is_empty() {
            self.account.generate_one_time_keys(need);
        }
        let mut out: Vec<PublicOtk> = self
            .account
            .one_time_keys()
            .into_iter()
            .map(|(id, key)| PublicOtk { id: id.to_base64(), key: key.to_base64() })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Резервный ключ для загрузки (сервер выдаёт его, когда одноразовые закончились).
    /// `rotate` — создать новый (при первом запуске и, например, раз в неделю). Возвращает ещё
    /// не опубликованный резервный ключ или `None`, если текущий уже на сервере.
    pub fn fallback_key(&mut self, rotate: bool) -> Option<PublicOtk> {
        if rotate {
            self.account.generate_fallback_key();
        }
        self.account
            .fallback_key()
            .into_iter()
            .next()
            .map(|(id, key)| PublicOtk { id: id.to_base64(), key: key.to_base64() })
    }

    /// Ключи загружены на сервер.
    pub fn mark_published(&mut self) {
        self.account.mark_keys_as_published();
    }

    /// Зашифрованная копия для локальной базы (ключ — из хранилища ОС).
    pub fn pickle(&self, key: &[u8; 32]) -> String {
        let pickle = serde_json::json!({ "id": self.id, "account": self.account.pickle().encrypt(key) });
        pickle.to_string()
    }

    /// Восстановление из локальной базы.
    pub fn unpickle(data: &str, key: &[u8; 32]) -> Result<Self> {
        let v: serde_json::Value = serde_json::from_str(data)?;
        let id = v["id"].as_str().ok_or_else(|| Error::Invalid("нет id устройства".into()))?.to_owned();
        let acc = v["account"].as_str().ok_or_else(|| Error::Invalid("нет учётной записи Olm".into()))?;
        let pickle = AccountPickle::from_encrypted(acc, key).map_err(|e| Error::Decrypt(e.to_string()))?;
        Ok(Self { id, account: Account::from_pickle(pickle) })
    }

    /// Отпечаток устройства для показа пользователю (Ed25519, группами по 4).
    pub fn fingerprint(&self) -> String {
        let s = b64(self.account.ed25519_key().as_bytes());
        s.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ")
    }
}
