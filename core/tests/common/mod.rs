//! Общие помощники тестов: пользователи с устройствами и «сервер», выдающий ключи.
#![allow(dead_code)]

use netlyro_core::account::{AccountKey, DeviceList, ListedDevice, SignedDeviceList};
use netlyro_core::device::DeviceIdentity;
use netlyro_core::envelope::{Envelope, Me, ReplayGuard, open, seal};
use netlyro_core::sessions::{SessionStore, WireOlm};
use netlyro_core::trust::ContactTrust;

/// Устройство пользователя вместе с его сессиями.
pub struct Dev {
    pub id: DeviceIdentity,
    pub sessions: SessionStore,
    pub guard: ReplayGuard,
}

impl Dev {
    pub fn new() -> Self {
        Self { id: DeviceIdentity::generate(), sessions: SessionStore::new(), guard: ReplayGuard::default() }
    }

    pub fn listed(&self) -> ListedDevice {
        self.id.listed()
    }
}

/// Пользователь: ключ аккаунта и устройства.
pub struct User {
    pub login: String,
    pub key: AccountKey,
    pub devs: Vec<Dev>,
    pub version: i64,
}

impl User {
    pub fn new(login: &str, devices: usize) -> Self {
        Self {
            login: login.into(),
            key: AccountKey::generate(),
            devs: (0..devices).map(|_| Dev::new()).collect(),
            version: 1,
        }
    }

    pub fn list(&self) -> DeviceList {
        DeviceList::new(&self.login, self.version, self.devs.iter().map(Dev::listed).collect())
    }

    pub fn signed(&self) -> SignedDeviceList {
        self.list().sign(&self.key)
    }

    /// То, что сервер отдаёт в `user.get`: ключ аккаунта, список, подпись.
    pub fn wire(&self) -> (String, String, String) {
        let (l, s) = self.signed().to_wire();
        (self.key.public_b64(), l, s)
    }

    /// Доверие собеседника при первом знакомстве по логину.
    pub fn trust(&self) -> ContactTrust {
        let (k, l, s) = self.wire();
        ContactTrust::first_use(&self.login, &k, &l, &s, None).expect("первое знакомство")
    }
}

/// «Сервер» выдаёт одноразовый ключ устройства `to`; `from` создаёт исходящую сессию.
pub fn connect(from: &mut Dev, to: &mut Dev) {
    let otks = to.id.one_time_keys_to_upload(0);
    to.id.mark_published();
    let otk = &otks[0];
    from.sessions.create_outbound(&from.id, &parse(&to.id.curve_b64()), &otk.key).expect("исходящая сессия");
}

pub fn parse(curve: &str) -> vodozemac::Curve25519PublicKey {
    netlyro_core::account::parse_curve(curve).unwrap()
}

/// Отправить конверт от устройства `fi` пользователя `from` устройству `ti` пользователя `to`.
pub fn send(
    from: &mut User,
    fi: usize,
    to: &User,
    ti: usize,
    kind: &str,
    body: serde_json::Value,
    ts: i64,
) -> (Envelope, WireOlm) {
    let to_dev = to.devs[ti].listed();
    let d = &mut from.devs[fi];
    let env = Envelope::new(&from.login, &d.id.id, &to.login, &to_dev.id, ts, kind, body);
    let wire = seal(&mut d.sessions, &to_dev, &env).expect("seal");
    (env, wire)
}

/// Принять конверт устройством `ti` пользователя `to` от устройства `fi` пользователя `from`.
pub fn recv(
    to: &mut User,
    ti: usize,
    from: &User,
    fi: usize,
    wire: &WireOlm,
    now: i64,
) -> netlyro_core::Result<Envelope> {
    let from_dev = from.devs[fi].listed();
    let login = to.login.clone();
    let d = &mut to.devs[ti];
    open(&mut d.sessions, Me { login: &login, device: &mut d.id }, &from.login, &from_dev, wire, &mut d.guard, now)
}
