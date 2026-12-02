//! Добавление устройства через канал ECIES.

mod common;

use common::*;
use netlyro_core::Error;
use netlyro_core::account::DeviceList;
use netlyro_core::link::{LinkInitiator, LinkMsg, LinkRecipient, crockford_decode, crockford_encode};
use netlyro_core::state::AccountState;

/// Полный сценарий: новое устройство показывает QR, доверенное сканирует.
#[test]
fn привязка_по_qr() {
    let alice = User::new("alice", 1);
    let new_dev = Dev::new();
    let link_id = "link-0123456789abcdef";
    // Запрос, который сервер переслал доверенному устройству (`link.request`).
    let from_server = new_dev.listed();

    let mut g = LinkRecipient::new(link_id, "alice");
    let (mut s, initial) = LinkInitiator::start(&g.qr(), Some(link_id), "alice").unwrap();
    let hello = g.receive_initial(&initial).unwrap();
    assert_eq!(hello, LinkMsg::Hello { link_id: link_id.into(), login: "alice".into() });

    // До ввода кода новое устройство ничего не отправляет.
    assert!(matches!(g.send(&LinkMsg::Done), Err(Error::NotConfirmed)));
    g.confirm_code(&s.check_code()).unwrap();

    let confirmed = g.send(&LinkMsg::Confirmed { device: new_dev.listed(), name: "Ноутбук".into() }).unwrap();
    let LinkMsg::Confirmed { device, name } = s.receive(&confirmed).unwrap() else {
        panic!("ожидалось подтверждение")
    };
    assert_eq!(name, "Ноутбук");
    LinkInitiator::check_device(&device, &from_server).unwrap();

    // Доверенное устройство подписывает новый список и передаёт ключ аккаунта.
    let mut devices: Vec<_> = alice.devs.iter().map(Dev::listed).collect();
    devices.push(device.clone());
    let new_list = DeviceList::new("alice", 2, devices).sign(&alice.key);
    let bundle = LinkInitiator::bundle(&alice.key, "alice", "u1", &new_list, AccountState::default());
    let data = s.send(&bundle).unwrap();
    let LinkMsg::Bundle(b) = g.receive(&data).unwrap() else { panic!("ожидался пакет") };
    let key = b.verify(&new_dev.listed(), "alice").unwrap();
    assert_eq!(key.public_b64(), alice.key.public_b64());
    assert!(format!("{b:?}").contains('…'), "закрытый ключ не попадает в журнал");
    assert!(b.verify(&new_dev.listed(), "bob").is_err());
    assert!(b.verify(&Dev::new().listed(), "alice").is_err(), "устройства нет в списке");

    let done = g.send(&LinkMsg::Done).unwrap();
    assert_eq!(s.receive(&done).unwrap(), LinkMsg::Done);
}

#[test]
fn неверный_код_закрывает_канал() {
    let mut g = LinkRecipient::new("link-0123456789abcdef", "alice");
    let (s, initial) = LinkInitiator::start(&g.qr(), None, "alice").unwrap();
    g.receive_initial(&initial).unwrap();
    let right: u8 = s.check_code().parse().unwrap();
    let wrong = format!("{:02}", (right + 1) % 100);
    assert!(matches!(g.confirm_code(&wrong), Err(Error::CodeMismatch)));
    // Второй попытки нет — перебор кодов невозможен.
    assert!(g.confirm_code(&s.check_code()).is_err());
    assert!(g.send(&LinkMsg::Done).is_err());
}

#[test]
fn подмена_канала_сервером_обнаруживается() {
    // Сервер перехватил QR-код и открыл свой канал к новому устройству.
    let link_id = "link-0123456789abcdef";
    loop {
        let mut g = LinkRecipient::new(link_id, "alice");
        let (real, _real_initial) = LinkInitiator::start(&g.qr(), Some(link_id), "alice").unwrap();
        let (eve, eve_initial) = LinkInitiator::start(&g.qr(), Some(link_id), "alice").unwrap();
        if eve.check_code() == real.check_code() {
            continue; // совпадение 1 из 100 — берём другой случай
        }
        g.receive_initial(&eve_initial).unwrap();
        // Пользователь вводит код с экрана своего доверенного устройства.
        assert!(matches!(g.confirm_code(&real.check_code()), Err(Error::CodeMismatch)));
        break;
    }
}

#[test]
fn подмена_ключей_нового_устройства_обнаруживается() {
    let real = Dev::new().listed();
    let fake = Dev::new().listed();
    assert!(LinkInitiator::check_device(&real, &fake).is_err());
}

#[test]
fn qr_от_другого_запроса_и_ручной_код() {
    let mut g = LinkRecipient::new("link-AAAAAAAAAAAAAAAA", "alice");
    assert!(LinkInitiator::start(&g.qr(), Some("link-BBBBBBBBBBBBBBBB"), "alice").is_err());

    // Без камеры: 52 символа вручную, запрос выбран на экране.
    let code = g.manual_code();
    assert_eq!(code.chars().filter(|c| *c != '-').count(), 52);
    assert!(LinkInitiator::start(&code, None, "alice").is_err(), "без выбранного запроса нельзя");
    let typed = code.to_lowercase().replace('-', " ");
    let (s, initial) = LinkInitiator::start(&typed, Some("link-AAAAAAAAAAAAAAAA"), "alice").unwrap();
    g.receive_initial(&initial).unwrap();
    g.confirm_code(&s.check_code()).unwrap();

    // Приветствие для другого аккаунта отвергается.
    let mut g2 = LinkRecipient::new("link-AAAAAAAAAAAAAAAA", "alice");
    let (_, initial) = LinkInitiator::start(&g2.qr(), None, "mallory").unwrap();
    assert!(g2.receive_initial(&initial).is_err());
}

#[test]
fn crockford_туда_и_обратно() {
    for n in 0..20u8 {
        let k: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(n));
        let s = crockford_encode(&k);
        assert_eq!(s.len(), 52);
        assert_eq!(crockford_decode(&s).unwrap(), k);
        // Похожие буквы читаются как цифры.
        let swapped = s.replace('0', "O").replace('1', "l");
        assert_eq!(crockford_decode(&swapped).unwrap(), k);
    }
    assert!(crockford_decode("UUUU").is_err());
}
