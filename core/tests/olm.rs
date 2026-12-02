//! Сквозное шифрование сообщений Olm и проверки конверта.

mod common;

use common::*;
use netlyro_core::Error;
use netlyro_core::device::DeviceIdentity;
use netlyro_core::envelope::{Envelope, Me, ReplayGuard, kind, open, seal};
use netlyro_core::sessions::SessionStore;
use netlyro_core::store::{MsgStatus, Store, StoredMessage};
use netlyro_core::util::now_ms;
use serde_json::json;

#[test]
fn переписка_в_обе_стороны() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();

    let (env, wire) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": "привет"}), now);
    assert!(wire.is_prekey(), "первое сообщение несёт одноразовый ключ");
    let got = recv(&mut bob, 0, &alice, 0, &wire, now).unwrap();
    assert_eq!(got, env);

    // Ответ уже обычным сообщением, а дальше обе стороны продолжают по очереди.
    for i in 0..20 {
        let (e, w) = send(&mut bob, 0, &alice, 0, kind::MSG, json!({"text": format!("ответ {i}")}), now);
        assert!(!w.is_prekey());
        assert_eq!(recv(&mut alice, 0, &bob, 0, &w, now).unwrap(), e);
        let (e, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": format!("ещё {i}")}), now);
        assert_eq!(recv(&mut bob, 0, &alice, 0, &w, now).unwrap(), e);
    }
}

#[test]
fn сервер_не_видит_текст() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let secret = "Совершенно секретно: встреча в 18:00";
    let (_, wire) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": secret}), now_ms());
    let raw = netlyro_core::util::b64_decode(&wire.body).unwrap();
    let as_text = String::from_utf8_lossy(&raw);
    assert!(!as_text.contains("секретно") && !as_text.contains("18:00") && !wire.body.contains("alice"));
}

#[test]
fn повтор_отвергается() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let (_, first) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"n": 1}), now);
    recv(&mut bob, 0, &alice, 0, &first, now).unwrap();
    assert!(recv(&mut bob, 0, &alice, 0, &first, now).is_err(), "повтор первого сообщения");

    let (_, w) = send(&mut bob, 0, &alice, 0, kind::MSG, json!({"n": 2}), now);
    recv(&mut alice, 0, &bob, 0, &w, now).unwrap();
    let (_, w2) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"n": 3}), now);
    recv(&mut bob, 0, &alice, 0, &w2, now).unwrap();
    assert!(recv(&mut bob, 0, &alice, 0, &w2, now).is_err(), "повтор обычного сообщения");
}

#[test]
fn повтор_конверта_ловит_журнал() {
    let mut g = ReplayGuard::default();
    let now = now_ms();
    let e = Envelope::new("a", "dev-aaaaaaaaaaaaaaa", "b", "dev-bbbbbbbbbbbbbbb", now, kind::MSG, json!({}));
    g.check(&e, now).unwrap();
    assert!(matches!(g.check(&e, now), Err(Error::Replay)));
}

#[test]
fn подмена_байта_обнаруживается() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": "раз"}), now);
    let mut raw = netlyro_core::util::b64_decode(&w.body).unwrap();
    let mid = raw.len() / 2;
    raw[mid] ^= 0x01;
    let mut bad = w.clone();
    bad.body = netlyro_core::util::b64(&raw);
    assert!(recv(&mut bob, 0, &alice, 0, &bad, now).is_err());
    // Оригинал после этого всё ещё расшифровывается.
    recv(&mut bob, 0, &alice, 0, &w, now).unwrap();
}

#[test]
fn чужому_устройству_не_расшифровать() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 2);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": "только для первого"}), now);
    // Сервер переслал сообщение второму устройству Боба.
    assert!(recv(&mut bob, 1, &alice, 0, &w, now).is_err());
}

#[test]
fn адрес_в_конверте_проверяется() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 2);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    // Конверт, адресованный второму устройству, зашифрован для первого (так поступил бы злоумышленник
    // с ключами отправителя, но он не смог бы сделать даже этого) — получатель отвергает.
    let to0 = bob.devs[0].listed();
    let env = Envelope::new("alice", &alice.devs[0].id.id, "bob", &bob.devs[1].id.id, now, kind::MSG, json!({}));
    assert!(matches!(seal(&mut alice.devs[0].sessions, &to0, &env), Err(Error::WrongRecipient)));
    let plain = serde_json::to_vec(&env).unwrap();
    let w = alice.devs[0].sessions.encrypt(&parse(&to0.curve), &plain).unwrap();
    assert!(matches!(recv(&mut bob, 0, &alice, 0, &w, now), Err(Error::WrongRecipient)));
}

#[test]
fn нельзя_выдать_себя_за_другого_отправителя() {
    // Мэллори — настоящий контакт Боба, но пишет конверт от имени Алисы.
    let alice = User::new("alice", 1);
    let mut mallory = User::new("mallory", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut mallory.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let to = bob.devs[0].listed();
    let env = Envelope::new("alice", &alice.devs[0].id.id, "bob", &to.id, now, kind::MSG, json!({"text": "я Алиса"}));
    let w = seal(&mut mallory.devs[0].sessions, &to, &env).unwrap();
    // Боб знает, что сообщение пришло по сессии с устройством Мэллори.
    let r = recv(&mut bob, 0, &mallory, 0, &w, now);
    assert!(matches!(r, Err(Error::Invalid(_))), "{r:?}");
    // А если Боб по ошибке примет его за сообщение Алисы — не расшифрует: ключ сессии другой.
    assert!(recv(&mut bob, 0, &alice, 0, &w, now).is_err());
}

#[test]
fn сигнализация_с_истёкшим_временем_отвергается() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::RTC_OFFER, json!({"sdp": "v=0"}), now - 61_000);
    assert!(matches!(recv(&mut bob, 0, &alice, 0, &w, now), Err(Error::Stale)));
    // Обычное сообщение может прийти позже (очередь неотправленного).
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"text": "вчерашнее"}), now - 86_400_000);
    assert!(recv(&mut bob, 0, &alice, 0, &w, now).is_ok());
}

#[test]
fn одновременное_начало_сессий() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    // Оба начали сессию одновременно — у каждого по исходящей сессии.
    {
        let (a, b) = (&mut alice.devs[0], &mut bob.devs[0]);
        connect(a, b);
        connect(b, a);
    }
    let now = now_ms();
    let (ea, wa) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"n": "a"}), now);
    let (eb, wb) = send(&mut bob, 0, &alice, 0, kind::MSG, json!({"n": "b"}), now);
    assert_eq!(recv(&mut bob, 0, &alice, 0, &wa, now).unwrap(), ea);
    assert_eq!(recv(&mut alice, 0, &bob, 0, &wb, now).unwrap(), eb);
    // После этого переписка продолжается в обе стороны.
    for i in 0..5 {
        let (e, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"i": i}), now);
        assert_eq!(recv(&mut bob, 0, &alice, 0, &w, now).unwrap(), e);
        let (e, w) = send(&mut bob, 0, &alice, 0, kind::MSG, json!({"i": i}), now);
        assert_eq!(recv(&mut alice, 0, &bob, 0, &w, now).unwrap(), e);
    }
}

#[test]
fn несколько_устройств_и_без_дублей() {
    // У Алисы два устройства, у Боба два. Сообщение уходит каждому устройству Боба и второму своему.
    let mut alice = User::new("alice", 2);
    let mut bob = User::new("bob", 2);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    connect(&mut alice.devs[0], &mut bob.devs[1]);
    {
        let (a0, a1) = alice.devs.split_at_mut(1);
        connect(&mut a0[0], &mut a1[0]);
    }
    let now = now_ms();
    let base = Envelope::new("alice", &alice.devs[0].id.id, "bob", "", now, kind::MSG, json!({"text": "всем"}));

    let stores: Vec<Store> = (0..2).map(|_| Store::open_in_memory(&[7u8; 32]).unwrap()).collect();
    for ti in 0..2 {
        let to = bob.devs[ti].listed();
        let env = base.for_device("bob", &to.id);
        let w = seal(&mut alice.devs[0].sessions, &to, &env).unwrap();
        let got = recv(&mut bob, ti, &alice, 0, &w, now).unwrap();
        assert_eq!(got.id, base.id, "идентификатор одинаков на всех устройствах");
        let m = stored(&got, false, now);
        assert!(stores[ti].insert_message(&m).unwrap());
        // Тот же конверт повторно (например, пришёл ещё и при синхронизации) — без дубля.
        assert!(!stores[ti].insert_message(&m).unwrap());
    }
    // Копия своему второму устройству.
    let me1 = alice.devs[1].listed();
    let env = base.for_device("alice", &me1.id);
    let w = seal(&mut alice.devs[0].sessions, &me1, &env).unwrap();
    let a0 = alice.devs[0].listed();
    let d1 = &mut alice.devs[1];
    let got = open(&mut d1.sessions, Me { login: "alice", device: &mut d1.id }, "alice", &a0, &w, &mut d1.guard, now)
        .unwrap();
    assert_eq!(got.id, base.id);
}

fn stored(e: &Envelope, outgoing: bool, now: i64) -> StoredMessage {
    StoredMessage {
        id: e.id.clone(),
        chat: if outgoing { e.to_user.clone() } else { e.from_user.clone() },
        sender: e.from_user.clone(),
        sender_device: e.from_device.clone(),
        outgoing,
        ts: e.ts,
        received_at: now,
        kind: e.kind.clone(),
        body: e.body.to_string(),
        status: MsgStatus::Delivered,
        delivered_at: Some(now),
        read_at: None,
    }
}

#[test]
fn сохранение_и_восстановление_сессий() {
    let mut alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    connect(&mut alice.devs[0], &mut bob.devs[0]);
    let now = now_ms();
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"n": 1}), now);
    recv(&mut bob, 0, &alice, 0, &w, now).unwrap();

    // Боб «перезапускается»: устройство и сессии — из зашифрованных копий.
    let key = [42u8; 32];
    let dev_pickle = bob.devs[0].id.pickle(&key);
    let sess = bob.devs[0].sessions.pickle(&key);
    assert!(!dev_pickle.contains(&bob.devs[0].id.curve_b64()), "копия зашифрована");
    bob.devs[0].id = DeviceIdentity::unpickle(&dev_pickle, &key).unwrap();
    bob.devs[0].sessions = SessionStore::unpickle(&sess, &key).unwrap();
    assert!(DeviceIdentity::unpickle(&dev_pickle, &[1u8; 32]).is_err(), "чужой ключ не подходит");

    let (e, w) = send(&mut bob, 0, &alice, 0, kind::MSG, json!({"n": 2}), now);
    assert_eq!(recv(&mut alice, 0, &bob, 0, &w, now).unwrap(), e);
    let (e, w) = send(&mut alice, 0, &bob, 0, kind::MSG, json!({"n": 3}), now);
    assert_eq!(recv(&mut bob, 0, &alice, 0, &w, now).unwrap(), e);
}

#[test]
fn подпись_входа_проверяется_ключом_устройства() {
    let d = DeviceIdentity::generate();
    let ts = 1_765_000_000;
    let sig = d.login_signature("alice", ts);
    let ed = netlyro_core::account::parse_ed(&d.ed_b64()).unwrap();
    let s = vodozemac::Ed25519Signature::from_base64(&sig).unwrap();
    ed.verify(&netlyro_core::account::login_message("alice", &d.id, ts), &s).unwrap();
    assert_eq!(netlyro_core::account::login_message("alice", "dev", 5), b"netlyro-login-v1\nalice\ndev\n5".to_vec());
}

#[test]
fn одноразовые_ключи_и_резервный() {
    let mut d = DeviceIdentity::generate();
    let k = d.one_time_keys_to_upload(0);
    assert_eq!(k.len(), netlyro_core::device::OTK_TARGET);
    d.mark_published();
    assert!(d.one_time_keys_to_upload(netlyro_core::device::OTK_TARGET).is_empty());
    assert!(d.fallback_key(false).is_none(), "резервного ключа ещё нет");
    let f1 = d.fallback_key(true).unwrap();
    assert_eq!(d.fallback_key(false).unwrap(), f1, "пока не опубликован, тот же");
    let f2 = d.fallback_key(true).unwrap();
    assert_ne!(f2, f1);
    // Сессия по резервному ключу тоже работает.
    let mut a = Dev::new();
    let mut b = Dev { id: d, sessions: SessionStore::new(), guard: ReplayGuard::default() };
    let fb = b.id.fallback_key(false).unwrap();
    a.sessions.create_outbound(&a.id, &parse(&b.id.curve_b64()), &fb.key).unwrap();
    let w = a.sessions.encrypt(&parse(&b.id.curve_b64()), b"x").unwrap();
    assert_eq!(b.sessions.decrypt(&mut b.id, &parse(&a.id.curve_b64()), &w).unwrap(), b"x");
}

#[test]
fn подмена_сигнализации_сервером() {
    // Сервер хочет встать посередине звонка: создаёт своё устройство, берёт одноразовый ключ Боба
    // и шлёт ему offer со своим отпечатком DTLS «от имени» устройства Алисы.
    let alice = User::new("alice", 1);
    let mut bob = User::new("bob", 1);
    let mut eve = Dev::new();
    let otk = bob.devs[0].id.one_time_keys_to_upload(0)[0].key.clone();
    bob.devs[0].id.mark_published();
    let bob_curve = parse(&bob.devs[0].id.curve_b64());
    eve.sessions.create_outbound(&eve.id, &bob_curve, &otk).unwrap();
    let now = now_ms();
    let sdp = "v=0\r\na=fingerprint:sha-256 EV:E0:00\r\n";
    let env = Envelope::new(
        "alice",
        &alice.devs[0].id.id,
        "bob",
        &bob.devs[0].id.id,
        now,
        kind::RTC_OFFER,
        json!({"sdp": sdp}),
    );
    let w = seal(&mut eve.sessions, &bob.devs[0].listed(), &env).unwrap();
    // Боб расшифровывает ключом устройства Алисы из подписанного списка — не выходит.
    let r = recv(&mut bob, 0, &alice, 0, &w, now);
    assert!(matches!(r, Err(Error::Decrypt(_))), "{r:?}");

    // Настоящий offer Алисы проходит, и отпечаток DTLS берётся из него.
    let mut alice = alice;
    let otk = bob.devs[0].id.one_time_keys_to_upload(0)[0].key.clone();
    bob.devs[0].id.mark_published();
    let a0 = &mut alice.devs[0];
    a0.sessions.create_outbound(&a0.id, &bob_curve, &otk).unwrap();
    let real = "v=0\r\na=fingerprint:sha-256 AA:BB:CC\r\n";
    let (_, w) = send(&mut alice, 0, &bob, 0, kind::RTC_OFFER, json!({"sdp": real}), now);
    let got = recv(&mut bob, 0, &alice, 0, &w, now).unwrap();
    let fp = netlyro_core::envelope::sdp_fingerprint(got.body["sdp"].as_str().unwrap());
    assert_eq!(fp.as_deref(), Some("sha-256 AA:BB:CC"));
}
