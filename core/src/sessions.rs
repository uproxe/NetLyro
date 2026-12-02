//! Сессии Olm (Double Ratchet) с устройствами собеседников и своими устройствами.
//!
//! Используется только формат Olm версии 1 — основной и стабильный в vodozemac.
//! Сессии хранятся по ключу Curve25519 собеседника; на одно устройство держим до трёх
//! (бывает, что оба начали сессию одновременно), шифруем последней рабочей.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use vodozemac::Curve25519PublicKey;
use vodozemac::olm::{OlmMessage, Session, SessionConfig, SessionPickle};

use crate::account::check_curve;
use crate::device::DeviceIdentity;
use crate::util::{b64, b64_decode};
use crate::{Error, Result};

/// Формат сессий: Olm v1.
pub const SESSION_CONFIG: SessionConfig = SessionConfig::version_1();

/// Сколько сессий хранить на одно устройство собеседника.
pub const MAX_SESSIONS_PER_DEVICE: usize = 3;

/// Сообщение Olm для передачи: `t` — 0 (первое, с одноразовым ключом) или 1 (обычное).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireOlm {
    pub t: u8,
    pub body: String,
}

impl WireOlm {
    fn from_message(m: &OlmMessage) -> Self {
        let (t, bytes) = m.to_parts();
        Self { t: t as u8, body: b64(bytes) }
    }

    fn to_message(&self) -> Result<OlmMessage> {
        let bytes = b64_decode(&self.body)?;
        OlmMessage::from_parts(self.t as usize, &bytes).map_err(|e| Error::Decrypt(format!("формат Olm: {e}")))
    }

    /// Первое сообщение новой сессии.
    pub fn is_prekey(&self) -> bool {
        self.t == 0
    }
}

/// Все сессии этого устройства.
#[derive(Default)]
pub struct SessionStore {
    /// Ключ — Curve25519 собеседника в base64; первая сессия в списке — текущая.
    peers: HashMap<String, Vec<Session>>,
}

impl SessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Есть ли сессия с устройством.
    pub fn has_session(&self, peer: &Curve25519PublicKey) -> bool {
        self.peers.get(&peer.to_base64()).is_some_and(|v| !v.is_empty())
    }

    /// Новая исходящая сессия по ключу личности собеседника и выданному сервером одноразовому ключу.
    /// Ключ личности берётся только из проверенного списка устройств.
    pub fn create_outbound(
        &mut self,
        me: &DeviceIdentity,
        peer: &Curve25519PublicKey,
        one_time_key: &str,
    ) -> Result<()> {
        check_curve(peer)?;
        let otk = crate::account::parse_curve(one_time_key)?;
        let session = me
            .account
            .create_outbound_session(SESSION_CONFIG, *peer, otk)
            .map_err(|e| Error::WeakKey(e.to_string()))?;
        self.insert(peer, session);
        Ok(())
    }

    fn insert(&mut self, peer: &Curve25519PublicKey, session: Session) {
        let list = self.peers.entry(peer.to_base64()).or_default();
        list.insert(0, session);
        list.truncate(MAX_SESSIONS_PER_DEVICE);
    }

    /// Зашифровать для устройства (сессия должна быть).
    pub fn encrypt(&mut self, peer: &Curve25519PublicKey, plaintext: &[u8]) -> Result<WireOlm> {
        let session = self
            .peers
            .get_mut(&peer.to_base64())
            .and_then(|v| v.first_mut())
            .ok_or_else(|| Error::NoSession(peer.to_base64()))?;
        let m = session.encrypt(plaintext).map_err(|e| Error::Invalid(format!("шифрование Olm: {e}")))?;
        Ok(WireOlm::from_message(&m))
    }

    /// Расшифровать сообщение от устройства с ключом `sender` (ключ — из проверенного списка).
    /// Повтор уже расшифрованного сообщения отвергается самим Olm: ключ сообщения одноразовый.
    pub fn decrypt(
        &mut self,
        me: &mut DeviceIdentity,
        sender: &Curve25519PublicKey,
        wire: &WireOlm,
    ) -> Result<Vec<u8>> {
        check_curve(sender)?;
        let msg = wire.to_message()?;
        let list = self.peers.entry(sender.to_base64()).or_default();

        let prekey_id = match &msg {
            OlmMessage::PreKey(p) => Some(p.session_id()),
            OlmMessage::Normal(_) => None,
        };
        for i in 0..list.len() {
            if let Some(id) = &prekey_id
                && list[i].session_id() != *id
            {
                continue;
            }
            if let Ok(pt) = list[i].decrypt(&msg) {
                let s = list.remove(i);
                list.insert(0, s);
                return Ok(pt);
            }
            if prekey_id.is_some() {
                // Сессия с этим идентификатором есть, а расшифровать не вышло — повтор или подделка.
                return Err(Error::Decrypt("повтор или подделка первого сообщения".into()));
            }
        }

        match msg {
            OlmMessage::PreKey(p) => {
                let r = me
                    .account
                    .create_inbound_session(SESSION_CONFIG, *sender, &p)
                    .map_err(|e| Error::Decrypt(format!("новая сессия: {e}")))?;
                self.insert(sender, r.session);
                Ok(r.plaintext)
            }
            OlmMessage::Normal(_) => Err(Error::Decrypt("нет подходящей сессии".into())),
        }
    }

    /// Удалить сессии с устройством (отозвано или сменился ключ аккаунта).
    pub fn forget(&mut self, peer: &Curve25519PublicKey) {
        self.peers.remove(&peer.to_base64());
    }

    /// Зашифрованные копии для локальной базы: (ключ собеседника, JSON-массив копий).
    pub fn pickle(&self, key: &[u8; 32]) -> Vec<(String, String)> {
        self.peers
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(peer, v)| {
                let items: Vec<String> = v.iter().map(|s| s.pickle().encrypt(key)).collect();
                (peer.clone(), serde_json::to_string(&items).expect("сериализация"))
            })
            .collect()
    }

    /// Загрузка из локальной базы.
    pub fn unpickle(rows: &[(String, String)], key: &[u8; 32]) -> Result<Self> {
        let mut store = Self::new();
        for (peer, data) in rows {
            let items: Vec<String> = serde_json::from_str(data)?;
            let mut list = Vec::with_capacity(items.len());
            for it in items {
                let p = SessionPickle::from_encrypted(&it, key).map_err(|e| Error::Decrypt(e.to_string()))?;
                list.push(Session::from_pickle(p));
            }
            store.peers.insert(peer.clone(), list);
        }
        Ok(store)
    }
}
