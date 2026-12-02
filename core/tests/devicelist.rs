//! Подписанный список устройств и доверие к собеседникам.

mod common;

use common::*;
use netlyro_core::Error;
use netlyro_core::account::{AccountKey, DeviceList, ListedDevice, SignedDeviceList, check_curve, parse_curve};
use netlyro_core::trust::{ContactTrust, TrustEvent};
use netlyro_core::util::{b64, b64_decode};

#[test]
fn верный_список_принимается() {
    let bob = User::new("bob", 2);
    let (k, l, s) = bob.wire();
    let v = SignedDeviceList::verify(&l, &s, &netlyro_core::account::parse_ed(&k).unwrap(), "bob").unwrap();
    assert_eq!(v.list.devices.len(), 2);
    assert_eq!(v.list.version, 1);
}

#[test]
fn чужая_подпись_и_правка_отвергаются() {
    let bob = User::new("bob", 1);
    let (_, l, s) = bob.wire();
    let other = AccountKey::generate();
    assert!(matches!(SignedDeviceList::verify(&l, &s, &other.public(), "bob"), Err(Error::BadSignature)));

    // Сервер дописал своё устройство в JSON — подпись больше не сходится.
    let mut list = bob.list();
    list.devices.push(Dev::new().listed());
    let forged = b64(serde_json::to_vec(&list).unwrap());
    assert!(matches!(SignedDeviceList::verify(&forged, &s, &bob.key.public(), "bob"), Err(Error::BadSignature)));

    // Список чужого логина с верной подписью.
    assert!(matches!(SignedDeviceList::verify(&l, &s, &bob.key.public(), "mallory"), Err(Error::Invalid(_))));

    // Лишнее поле (подписанное) — тоже отказ, как на сервере.
    let raw = b64_decode(&l).unwrap();
    let mut j: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    j["extra"] = serde_json::json!(1);
    let raw = serde_json::to_vec(&j).unwrap();
    let sig = bob.key.sign(&raw).to_base64();
    assert!(SignedDeviceList::verify(&b64(&raw), &sig, &bob.key.public(), "bob").is_err());
}

#[test]
fn повтор_устройства_и_плохие_ключи_отвергаются() {
    let bob = User::new("bob", 1);
    let d = bob.devs[0].listed();
    let list = DeviceList::new("bob", 1, vec![d.clone(), d.clone()]);
    let (l, s) = list.sign(&bob.key).to_wire();
    assert!(SignedDeviceList::verify(&l, &s, &bob.key.public(), "bob").is_err());

    let weak = ListedDevice { id: d.id.clone(), curve: b64([0u8; 32]), ed: d.ed.clone() };
    let (l, s) = DeviceList::new("bob", 1, vec![weak]).sign(&bob.key).to_wire();
    assert!(matches!(SignedDeviceList::verify(&l, &s, &bob.key.public(), "bob"), Err(Error::WeakKey(_))));

    let short_id = ListedDevice { id: "short".into(), ..d };
    let (l, s) = DeviceList::new("bob", 1, vec![short_id]).sign(&bob.key).to_wire();
    assert!(SignedDeviceList::verify(&l, &s, &bob.key.public(), "bob").is_err());
}

#[test]
fn слабые_ключи_curve25519() {
    let mut one = [0u8; 32];
    one[0] = 1;
    assert!(parse_curve(&b64(one)).is_err());
    let mut high = [0u8; 32];
    high[31] = 0x80; // ноль со взведённым старшим битом
    assert!(parse_curve(&b64(high)).is_err());
    let ok = netlyro_core::device::DeviceIdentity::generate().curve_b64();
    check_curve(&parse_curve(&ok).unwrap()).unwrap();
}

#[test]
fn откат_списка_игнорируется() {
    let mut bob = User::new("bob", 2);
    let mut t = bob.trust();
    // Боб добавил третье устройство (версия 2).
    bob.devs.push(Dev::new());
    bob.version = 2;
    let (k, l2, s2) = bob.wire();
    let ev = t.update(&k, &l2, &s2);
    assert!(
        matches!(ev, TrustEvent::DevicesChanged { ref added, ref removed } if added.len() == 1 && removed.is_empty())
    );
    assert_eq!(t.list_version, 2);

    // Сервер показывает старый список (версия 1) — ничего не меняется.
    let old = DeviceList::new("bob", 1, bob.devs[..2].iter().map(Dev::listed).collect());
    let (l1, s1) = old.sign(&bob.key).to_wire();
    assert_eq!(t.update(&k, &l1, &s1), TrustEvent::Rollback { have: 2, got: 1 });
    assert_eq!(t.devices.len(), 3);

    // Та же версия с другим содержимым.
    let other = DeviceList::new("bob", 2, bob.devs[..1].iter().map(Dev::listed).collect());
    let (lo, so) = other.sign(&bob.key).to_wire();
    assert_eq!(t.update(&k, &lo, &so), TrustEvent::Conflict);
    assert_eq!(t.update(&k, &l2, &s2), TrustEvent::NoChange);
}

#[test]
fn отзыв_устройства() {
    let mut bob = User::new("bob", 3);
    let mut t = bob.trust();
    let gone = bob.devs.remove(1).listed();
    bob.version = 2;
    let (k, l, s) = bob.wire();
    assert_eq!(t.update(&k, &l, &s), TrustEvent::DevicesChanged { added: vec![], removed: vec![gone.id.clone()] });
    assert!(t.device(&gone.id).is_none());
}

#[test]
fn подмена_устройства_сервером() {
    let bob = User::new("bob", 1);
    let mut t = bob.trust();
    // Сервер «дописывает» своё устройство, подписав список своим ключом, но выдаёт старый ключ аккаунта.
    let eve = AccountKey::generate();
    let mut list = bob.list();
    list.version = 5;
    list.devices.push(Dev::new().listed());
    let (l, s) = list.sign(&eve).to_wire();
    assert_eq!(t.update(&bob.key.public_b64(), &l, &s), TrustEvent::BadSignature);
    assert_eq!(t.devices.len(), 1);
    assert_eq!(t.list_version, 1);
    assert!(t.sending_allowed());
}

#[test]
fn смена_ключа_аккаунта() {
    let mut bob = User::new("bob", 1);
    let mut t = bob.trust();
    t.mark_verified(Some(&bob.key.public_b64())).unwrap();
    assert!(t.verified);

    bob.key = AccountKey::generate();
    bob.version = 1; // новый ключ — отсчёт версий заново
    let (k, l, s) = bob.wire();
    assert_eq!(t.update(&k, &l, &s), TrustEvent::AccountKeyChanged);
    assert!(!t.sending_allowed(), "отправка приостановлена до решения пользователя");
    assert_ne!(t.account_key, k, "до подтверждения действует старый ключ");

    t.accept_key_change().unwrap();
    assert_eq!(t.account_key, k);
    assert!(!t.verified, "отметка «проверен» снята");
    assert!(t.sending_allowed());
}

#[test]
fn ключ_из_qr_должен_совпасть() {
    let bob = User::new("bob", 1);
    let (k, l, s) = bob.wire();
    let t = ContactTrust::first_use("bob", &k, &l, &s, Some(&k)).unwrap();
    assert!(t.verified, "добавлен по QR — сразу проверен");
    let other = AccountKey::generate().public_b64();
    assert!(matches!(ContactTrust::first_use("bob", &k, &l, &s, Some(&other)), Err(Error::AccountKeyChanged)));
    let mut t = ContactTrust::first_use("bob", &k, &l, &s, None).unwrap();
    assert!(!t.verified);
    assert!(t.mark_verified(Some(&other)).is_err());
    t.mark_verified(None).unwrap();
    assert!(t.verified);
}
