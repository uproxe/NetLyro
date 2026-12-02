//! Образец данных для перекрёстной проверки с сервером на Go.
//! Если задана NETLYRO_FIXTURE_OUT, образец записывается в этот файл, и тест сервера
//! `TestRustFixture` проверяет его своим кодом (подписи, формат списка, строка входа).

mod common;

use common::*;
use netlyro_core::account::DeviceList;
use netlyro_core::util::b64;

#[test]
fn образец_для_сервера() {
    let alice = User::new("alice", 3);
    let (account_key, list, sig) = alice.wire();
    let ts: i64 = 1_765_000_000;
    let dev = &alice.devs[0].id;
    let login_sig = dev.login_signature("alice", ts);

    // Список, подписанный верно, но с лишним устройством после подписи — сервер должен отвергнуть.
    let mut forged = alice.list();
    forged.devices.push(Dev::new().listed());
    let forged_list = b64(serde_json::to_vec(&forged).unwrap());

    // Список со «слабым» ключом Curve25519, подписанный верно, — сервер тоже должен отвергнуть.
    let mut weak = alice.list();
    weak.devices[0].curve = b64([0u8; 32]);
    let weak_signed = weak.sign(&alice.key);
    let (weak_list, weak_sig) = weak_signed.to_wire();

    // Проверяем образец и своим кодом.
    let key = netlyro_core::account::parse_ed(&account_key).unwrap();
    netlyro_core::account::SignedDeviceList::verify(&list, &sig, &key, "alice").unwrap();
    assert!(netlyro_core::account::SignedDeviceList::verify(&forged_list, &sig, &key, "alice").is_err());
    assert!(netlyro_core::account::SignedDeviceList::verify(&weak_list, &weak_sig, &key, "alice").is_err());
    let _: DeviceList = serde_json::from_slice(&netlyro_core::util::b64_decode(&list).unwrap()).unwrap();

    let fixture = serde_json::json!({
        "login": "alice",
        "account_key": account_key,
        "list": list,
        "sig": sig,
        "version": 1,
        "devices": alice.devs.iter().map(|d| d.listed()).collect::<Vec<_>>(),
        "device_id": dev.id,
        "device_ed": dev.ed_b64(),
        "ts": ts,
        "login_sig": login_sig,
        "forged_list": forged_list,
        "weak_list": weak_list,
        "weak_sig": weak_sig,
    });
    if let Ok(path) = std::env::var("NETLYRO_FIXTURE_OUT") {
        std::fs::write(&path, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
        eprintln!("образец записан в {path}");
    }
}
