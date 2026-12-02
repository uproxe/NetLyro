//! Зашифрованное состояние аккаунта.

use netlyro_core::account::AccountKey;
use netlyro_core::state::{AccountState, MAX_STATE, StateContact};
use netlyro_core::store::CleanupPolicy;

fn sample() -> AccountState {
    AccountState {
        contacts: vec![StateContact {
            login: "bob".into(),
            account_key: AccountKey::generate().public_b64(),
            verified: true,
            name: "Боб с работы".into(),
        }],
        cleanup: CleanupPolicy { read_after_24h: true, unread_after_72h: false },
        updated: 1_765_000_000_000,
    }
}

#[test]
fn шифрование_и_расшифровка() {
    let key = AccountKey::generate();
    let st = sample();
    let blob = st.seal(&key).unwrap();
    assert!(!blob.contains("bob"));
    let raw = netlyro_core::util::b64_decode(&blob).unwrap();
    assert!(!String::from_utf8_lossy(&raw).contains("Боб"));
    assert_eq!(AccountState::open(&blob, &key).unwrap(), st);
    // Каждый раз новое одноразовое число.
    assert_ne!(st.seal(&key).unwrap(), blob);
}

#[test]
fn чужой_ключ_и_подмена() {
    let key = AccountKey::generate();
    let blob = sample().seal(&key).unwrap();
    assert!(AccountState::open(&blob, &AccountKey::generate()).is_err());
    let mut raw = netlyro_core::util::b64_decode(&blob).unwrap();
    raw[20] ^= 1;
    assert!(AccountState::open(&netlyro_core::util::b64(&raw), &key).is_err());
    assert!(AccountState::open("AAAA", &key).is_err());
}

#[test]
fn предел_размера() {
    let key = AccountKey::generate();
    let mut st = sample();
    let c = st.contacts[0].clone();
    while serde_json::to_vec(&st).unwrap().len() <= MAX_STATE {
        st.contacts.push(c.clone());
    }
    assert!(st.seal(&key).is_err());
    st.contacts.pop();
    let blob = st.seal(&key).unwrap();
    assert!(netlyro_core::util::b64_decode(&blob).unwrap().len() <= 64 * 1024, "влезает в предел сервера");
}
