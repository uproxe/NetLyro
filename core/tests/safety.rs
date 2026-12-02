//! Защитный код и ссылки контактов.

use netlyro_core::account::AccountKey;
use netlyro_core::safety::{ContactLink, codes_match, format_code, half, safety_code};

#[test]
fn код_одинаков_у_обоих() {
    let a = AccountKey::generate().public_b64();
    let b = AccountKey::generate().public_b64();
    let ab = safety_code("alice", &a, "bob", &b).unwrap();
    let ba = safety_code("bob", &b, "alice", &a).unwrap();
    assert_eq!(ab, ba);
    assert_eq!(ab.len(), 60);
    assert!(ab.chars().all(|c| c.is_ascii_digit()));
    assert!(codes_match(&ab, &format_code(&ab)));
    assert_eq!(format_code(&ab).split(' ').count(), 12);
}

#[test]
fn код_меняется_при_смене_ключа_или_логина() {
    let a = AccountKey::generate().public_b64();
    let b = AccountKey::generate().public_b64();
    let c = AccountKey::generate().public_b64();
    let base = safety_code("alice", &a, "bob", &b).unwrap();
    assert_ne!(base, safety_code("alice", &a, "bob", &c).unwrap());
    assert_ne!(base, safety_code("alice", &a, "bob2", &b).unwrap());
    assert!(!codes_match(&base, &safety_code("alice", &a, "bob", &c).unwrap()));
    assert!(!codes_match(&base, "123"));
}

#[test]
fn половина_детерминирована() {
    // Фиксированный ключ — фиксированный результат (защита от случайной смены алгоритма).
    let key = AccountKey::from_bytes(&[5u8; 32]).public_b64();
    let h1 = half("alice", &key).unwrap();
    let h2 = half("alice", &key).unwrap();
    assert_eq!(h1, h2);
    assert_eq!(h1.len(), 30);
}

#[test]
fn ссылка_контакта() {
    let key = AccountKey::generate().public_b64();
    let link = ContactLink {
        server: "chat.example.ru:8443".into(),
        login: "alice.k".into(),
        account_key: key.clone(),
        fp: None,
    };
    let url = link.to_url().unwrap();
    assert!(url.starts_with("netlyro://contact?s=chat.example.ru:8443&u=alice.k&k="));
    assert_eq!(ContactLink::parse(&url).unwrap(), link);

    let with_fp = ContactLink { fp: Some("AbC-_123".into()), ..link.clone() };
    assert_eq!(ContactLink::parse(&with_fp.to_url().unwrap()).unwrap(), with_fp);

    assert!(ContactLink::parse("https://evil.example/").is_err());
    assert!(ContactLink::parse("netlyro://contact?s=a&u=b").is_err());
    assert!(ContactLink::parse("netlyro://contact?s=a&u=b&k=AAAA").is_err());
    assert!(ContactLink::parse("netlyro://contact?s=a%2&u=b&k=x").is_err());
}
