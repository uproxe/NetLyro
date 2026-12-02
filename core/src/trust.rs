//! Доверие к собеседникам (и к своим другим устройствам): ключ аккаунта, версия
//! подписанного списка, отметка «проверен», смена ключа.

use serde::{Deserialize, Serialize};

use crate::account::{ListedDevice, SignedDeviceList, parse_ed};
use crate::{Error, Result};

/// Состояние доверия к одному аккаунту.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactTrust {
    pub login: String,
    /// Ключ аккаунта (Ed25519, base64), которому мы доверяем.
    pub account_key: String,
    /// Проверен лично (QR, ссылка с ключом или сверка защитного кода).
    pub verified: bool,
    /// Самая новая принятая версия списка устройств.
    pub list_version: i64,
    /// Устройства из последнего принятого списка.
    pub devices: Vec<ListedDevice>,
    /// Сервер сообщил новый ключ аккаунта; пока пользователь его не принял, отправка приостановлена.
    pub pending_key: Option<PendingKey>,
}

/// Новый ключ аккаунта, ожидающий решения пользователя.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingKey {
    pub account_key: String,
    pub list: String,
    pub sig: String,
}

/// Что изменилось после обновления.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustEvent {
    /// Ничего нового.
    NoChange,
    /// Новый список с верной подписью: устройства добавлены и (или) удалены.
    DevicesChanged { added: Vec<String>, removed: Vec<String> },
    /// Сменился ключ аккаунта — нужно решение пользователя.
    AccountKeyChanged,
    /// Сервер прислал список старее принятого — игнорируется.
    Rollback { have: i64, got: i64 },
    /// Та же версия, но другое содержимое — игнорируется.
    Conflict,
    /// Подпись не сходится — список игнорируется, сервер пытается подменить устройства.
    BadSignature,
}

impl ContactTrust {
    /// Первое знакомство. `expected_key` — ключ из QR-кода или ссылки: если он есть и совпал,
    /// контакт сразу проверен; если не совпал — сервер подменил ключ.
    pub fn first_use(
        login: &str,
        account_key: &str,
        list_b64: &str,
        sig_b64: &str,
        expected_key: Option<&str>,
    ) -> Result<Self> {
        let key = parse_ed(account_key)?;
        if let Some(exp) = expected_key {
            let exp = parse_ed(exp)?;
            if exp != key {
                return Err(Error::AccountKeyChanged);
            }
        }
        let signed = SignedDeviceList::verify(list_b64, sig_b64, &key, login)?;
        Ok(Self {
            login: login.to_owned(),
            account_key: key.to_base64(),
            verified: expected_key.is_some(),
            list_version: signed.list.version,
            devices: signed.list.devices,
            pending_key: None,
        })
    }

    /// Обновление по ответу сервера (`user.get`) или событию `devices.changed`.
    pub fn update(&mut self, account_key: &str, list_b64: &str, sig_b64: &str) -> TrustEvent {
        let Ok(key) = parse_ed(account_key) else {
            return TrustEvent::BadSignature;
        };
        if key.to_base64() != self.account_key {
            return match SignedDeviceList::verify(list_b64, sig_b64, &key, &self.login) {
                Ok(_) => {
                    self.pending_key = Some(PendingKey {
                        account_key: key.to_base64(),
                        list: list_b64.to_owned(),
                        sig: sig_b64.to_owned(),
                    });
                    TrustEvent::AccountKeyChanged
                }
                Err(_) => TrustEvent::BadSignature,
            };
        }
        let current = match parse_ed(&self.account_key) {
            Ok(k) => k,
            Err(_) => return TrustEvent::BadSignature,
        };
        let signed = match SignedDeviceList::verify(list_b64, sig_b64, &current, &self.login) {
            Ok(s) => s,
            Err(_) => return TrustEvent::BadSignature,
        };
        let got = signed.list.version;
        if got < self.list_version {
            return TrustEvent::Rollback { have: self.list_version, got };
        }
        if got == self.list_version {
            return if same_devices(&self.devices, &signed.list.devices) {
                TrustEvent::NoChange
            } else {
                TrustEvent::Conflict
            };
        }
        let (added, removed) = diff(&self.devices, &signed.list.devices);
        self.list_version = got;
        self.devices = signed.list.devices;
        if added.is_empty() && removed.is_empty() {
            TrustEvent::NoChange
        } else {
            TrustEvent::DevicesChanged { added, removed }
        }
    }

    /// Пользователь принял новый ключ аккаунта собеседника. Отметка «проверен» снимается,
    /// отсчёт версий начинается заново.
    pub fn accept_key_change(&mut self) -> Result<()> {
        let p = self.pending_key.take().ok_or_else(|| Error::Invalid("нет нового ключа".into()))?;
        let key = parse_ed(&p.account_key)?;
        let signed = SignedDeviceList::verify(&p.list, &p.sig, &key, &self.login)?;
        self.account_key = p.account_key;
        self.verified = false;
        self.list_version = signed.list.version;
        self.devices = signed.list.devices;
        Ok(())
    }

    /// Проверено лично: по QR-коду или ссылке с ключом (`key` должен совпасть) либо сверкой
    /// защитного кода (`key` = `None`).
    pub fn mark_verified(&mut self, key: Option<&str>) -> Result<()> {
        if let Some(k) = key
            && parse_ed(k)?.to_base64() != self.account_key
        {
            return Err(Error::AccountKeyChanged);
        }
        self.verified = true;
        Ok(())
    }

    /// Можно ли отправлять: нет непринятой смены ключа.
    pub fn sending_allowed(&self) -> bool {
        self.pending_key.is_none()
    }

    /// Устройство из принятого списка.
    pub fn device(&self, id: &str) -> Option<&ListedDevice> {
        self.devices.iter().find(|d| d.id == id)
    }
}

fn same_devices(a: &[ListedDevice], b: &[ListedDevice]) -> bool {
    let mut x: Vec<&ListedDevice> = a.iter().collect();
    let mut y: Vec<&ListedDevice> = b.iter().collect();
    x.sort_by(|p, q| p.id.cmp(&q.id));
    y.sort_by(|p, q| p.id.cmp(&q.id));
    x == y
}

/// Добавленные и удалённые устройства. Устройство с тем же id, но другими ключами
/// считается удалённым и добавленным заново.
fn diff(old: &[ListedDevice], new: &[ListedDevice]) -> (Vec<String>, Vec<String>) {
    let added = new.iter().filter(|d| !old.contains(d)).map(|d| d.id.clone()).collect();
    let removed = old.iter().filter(|d| !new.contains(d)).map(|d| d.id.clone()).collect();
    (added, removed)
}
