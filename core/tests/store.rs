//! Зашифрованная локальная база.

mod common;

use common::*;
use netlyro_core::Error;
use netlyro_core::store::{CleanupPolicy, MsgStatus, Store, StoredMessage};

const H: i64 = 3_600_000;

fn msg(id: &str, outgoing: bool, received_at: i64, body: &str) -> StoredMessage {
    StoredMessage {
        id: id.into(),
        chat: "bob".into(),
        sender: if outgoing { "alice".into() } else { "bob".into() },
        sender_device: "dev-0000000000000000".into(),
        outgoing,
        ts: received_at,
        received_at,
        kind: "msg".into(),
        body: body.into(),
        status: if outgoing { MsgStatus::Sent } else { MsgStatus::Delivered },
        delivered_at: if outgoing { None } else { Some(received_at) },
        read_at: None,
    }
}

#[test]
fn неверный_ключ_и_нет_открытого_текста_в_файле() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("netlyro.db");
    let key = [9u8; 32];
    let secret = "СЕКРЕТНОЕ-СЛОВО-ЕЖЕВИКА-48151623";
    {
        let s = Store::open(&path, &key).unwrap();
        s.insert_message(&msg("m1", false, 1000, secret)).unwrap();
        s.kv_put("account_key", b"ACCOUNT-KEY-BYTES-SHOULD-NOT-LEAK").unwrap();
    }
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        let raw = std::fs::read(&p).unwrap();
        let hay = String::from_utf8_lossy(&raw);
        assert!(!hay.contains("ЕЖЕВИКА") && !hay.contains("ACCOUNT-KEY") && !hay.contains("SQLite format"), "{p:?}");
    }
    assert!(matches!(Store::open(&path, &[8u8; 32]), Err(Error::DbKey)));
    let s = Store::open(&path, &key).unwrap();
    assert_eq!(s.message("m1").unwrap().unwrap().body, secret);
    assert!(s.integrity_ok().unwrap());
}

#[test]
fn смена_ключа_базы() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("netlyro.db");
    let (k1, k2) = ([1u8; 32], [2u8; 32]);
    {
        let s = Store::open(&path, &k1).unwrap();
        s.kv_put("x", b"1").unwrap();
        s.rekey(&k2).unwrap();
        s.kv_put("y", b"2").unwrap();
    }
    assert!(matches!(Store::open(&path, &k1), Err(Error::DbKey)));
    let s = Store::open(&path, &k2).unwrap();
    assert_eq!(s.kv_get("x").unwrap().unwrap(), b"1");
    assert_eq!(s.kv_get("y").unwrap().unwrap(), b"2");
}

#[test]
fn автоочистка() {
    let s = Store::open_in_memory(&[3u8; 32]).unwrap();
    let now = 1_000 * H;
    // Прочитано 25 ч назад — удалить при «прочитанные через 24 ч».
    s.insert_message(&msg("read-old", false, now - 30 * H, "a")).unwrap();
    s.mark_read("read-old", now - 25 * H).unwrap();
    // Прочитано час назад — оставить.
    s.insert_message(&msg("read-new", false, now - 30 * H, "b")).unwrap();
    s.mark_read("read-new", now - H).unwrap();
    // Не прочитано, доставлено 73 ч назад — удалить при «непрочитанные через 72 ч».
    s.insert_message(&msg("unread-old", false, now - 73 * H, "c")).unwrap();
    // Не прочитано, доставлено 10 ч назад — оставить.
    s.insert_message(&msg("unread-new", false, now - 10 * H, "d")).unwrap();
    // Исходящее, ещё не доставлено — никогда не удаляется автоочисткой.
    s.insert_message(&msg("out-queued", true, now - 100 * H, "e")).unwrap();
    s.outbox_add("out-queued", "bob", "dev-1111111111111111", now - 100 * H).unwrap();

    assert_eq!(s.apply_cleanup(CleanupPolicy::default(), now).unwrap(), 0, "«не удалять»");
    let p = CleanupPolicy { read_after_24h: true, unread_after_72h: false };
    assert_eq!(s.apply_cleanup(p, now).unwrap(), 1);
    assert!(s.message("read-old").unwrap().is_none());
    let p = CleanupPolicy { read_after_24h: true, unread_after_72h: true };
    assert_eq!(s.apply_cleanup(p, now).unwrap(), 1);
    assert!(s.message("unread-old").unwrap().is_none());
    for id in ["read-new", "unread-new", "out-queued"] {
        assert!(s.message(id).unwrap().is_some(), "{id}");
    }
    assert_eq!(s.outbox_for("dev-1111111111111111").unwrap(), vec!["out-queued".to_string()]);
}

#[test]
fn история_статусы_очередь() {
    let s = Store::open_in_memory(&[4u8; 32]).unwrap();
    for i in 0..10 {
        s.insert_message(&msg(&format!("m{i}"), i % 2 == 0, 1000 + i, &format!("текст {i}"))).unwrap();
    }
    let last3 = s.messages("bob", None, 3).unwrap();
    assert_eq!(last3.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m7", "m8", "m9"]);
    let before = s.messages("bob", Some(1007), 2).unwrap();
    assert_eq!(before.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m5", "m6"]);

    s.mark_delivered("m0", 5000).unwrap();
    assert_eq!(s.message("m0").unwrap().unwrap().status, MsgStatus::Delivered);
    s.mark_read("m0", 6000).unwrap();
    s.mark_delivered("m0", 7000).unwrap();
    let m0 = s.message("m0").unwrap().unwrap();
    assert_eq!(
        (m0.status, m0.delivered_at, m0.read_at),
        (MsgStatus::Read, Some(5000), Some(6000)),
        "статус не откатывается"
    );

    s.outbox_add("m2", "bob", "dev-b1", 1).unwrap();
    s.outbox_add("m4", "bob", "dev-b1", 2).unwrap();
    s.outbox_add("m4", "bob", "dev-b2", 2).unwrap();
    assert_eq!(s.outbox_for("dev-b1").unwrap(), ["m2", "m4"]);
    s.outbox_done("m2", "dev-b1").unwrap();
    s.outbox_drop_device("dev-b2").unwrap();
    assert_eq!(s.outbox_for("dev-b1").unwrap(), ["m4"]);
    assert!(s.outbox_for("dev-b2").unwrap().is_empty());

    assert!(s.mark_seen("env-1", 1).unwrap());
    assert!(!s.mark_seen("env-1", 2).unwrap());
}

#[test]
fn контакты_и_сессии() {
    let mut s = Store::open_in_memory(&[5u8; 32]).unwrap();
    let bob = User::new("bob", 2);
    let t = bob.trust();
    s.save_contact(&t, "Боб", 1).unwrap();
    assert_eq!(s.contact("bob").unwrap().unwrap(), t);
    assert_eq!(s.contacts().unwrap().len(), 1);
    assert!(s.contact("nobody").unwrap().is_none());

    let mut alice = User::new("alice", 1);
    let mut bob = bob;
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let key = [6u8; 32];
    let rows = alice.devs[0].sessions.pickle(&key);
    s.save_sessions(&rows).unwrap();
    let loaded = s.load_sessions().unwrap();
    assert_eq!(loaded.len(), 1);
    let restored = netlyro_core::sessions::SessionStore::unpickle(&loaded, &key).unwrap();
    assert!(restored.has_session(&parse(&bob.devs[0].id.curve_b64())));
    s.delete_contact("bob").unwrap();
    assert!(s.contacts().unwrap().is_empty());
}
