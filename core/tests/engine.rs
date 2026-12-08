//! Движок клиента: запросы к базе (схема версии 2) и запросы к движку без сервера.
//! Работа с сервером и между устройствами проверяется в испытании P2P (`peer/ci-p2p.sh`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use netlyro_core::client::IceServer;
use netlyro_core::engine::db::{Db, FileRow, JEvent, Msg};
use netlyro_core::engine::{self, Config, KeySource, Output, RtcHost};
use netlyro_core::p2p::IceCandidate;
use netlyro_core::store::{CleanupPolicy, MsgStatus, SAVED_CHAT, Store};
use netlyro_core::{Error, Result};

fn msg(id: &str, outgoing: bool, lamport: i64, at: i64) -> Msg {
    Msg {
        id: id.into(),
        chat: "bob".into(),
        sender: if outgoing { "alice".into() } else { "bob".into() },
        sender_device: "dev-0000000000000000".into(),
        outgoing,
        ts: at,
        received_at: at,
        kind: "text".into(),
        body: format!("текст {id}"),
        status: if outgoing { MsgStatus::Queued as i64 } else { MsgStatus::Delivered as i64 },
        delivered_at: if outgoing { None } else { Some(at) },
        read_at: None,
        lamport,
        edited_at: None,
    }
}

fn ev(source: &str, seq: i64, kind: &str, msg_id: &str) -> JEvent {
    JEvent {
        source: source.into(),
        seq,
        at: seq * 10,
        kind: kind.into(),
        msg_id: msg_id.into(),
        body: json!({"id": msg_id}),
    }
}

fn store() -> Store {
    Store::open_in_memory(&[7u8; 32]).unwrap()
}

#[test]
fn сообщения_порядок_и_повтор() {
    let s = store();
    let db = Db(&s);
    for (i, id) in ["c", "a", "b"].iter().enumerate() {
        assert!(db.msg_insert(&msg(id, i % 2 == 0, 10 - i as i64, 1000)).unwrap());
    }
    assert!(!db.msg_insert(&msg("a", false, 1, 1000)).unwrap(), "повтор не добавляется");
    let list: Vec<String> = db.msg_list("bob", None, 50).unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(list, ["b", "a", "c"], "по номерам Лэмпорта");
    let older: Vec<String> = db.msg_list("bob", Some(10), 50).unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(older, ["b", "a"]);
    let last: Vec<String> = db.msg_list("bob", None, 1).unwrap().into_iter().map(|m| m.id).collect();
    assert_eq!(last, ["c"], "последняя страница");
    assert_eq!(db.max_lamport().unwrap(), 10);
}

#[test]
fn статус_только_растёт() {
    let s = store();
    let db = Db(&s);
    db.msg_insert(&msg("m", true, 1, 1)).unwrap();
    assert!(db.msg_status("m", MsgStatus::Sent, 2).unwrap());
    assert!(db.msg_status("m", MsgStatus::Delivered, 3).unwrap());
    assert!(!db.msg_status("m", MsgStatus::Sent, 4).unwrap(), "назад нельзя");
    assert!(db.msg_status("m", MsgStatus::Read, 5).unwrap());
    assert!(!db.msg_status("m", MsgStatus::Delivered, 6).unwrap());
    let m = db.msg_get("m").unwrap().unwrap();
    assert_eq!((m.status, m.delivered_at, m.read_at), (3, Some(3), Some(5)));
    // Прочитано сразу, без отдельного «доставлено»: время доставки заполняется.
    db.msg_insert(&msg("n", true, 2, 1)).unwrap();
    assert!(db.msg_status("n", MsgStatus::Read, 7).unwrap());
    let n = db.msg_get("n").unwrap().unwrap();
    assert_eq!((n.status, n.delivered_at, n.read_at), (3, Some(7), Some(7)));
}

#[test]
fn удалённое_не_возвращается() {
    let s = store();
    let db = Db(&s);
    db.msg_insert(&msg("x", false, 1, 1)).unwrap();
    db.journal_add(&ev("a", 1, "m", "x")).unwrap();
    db.pending_add("r1", "bob", "dev-b", "msg", &json!({"id": "x"}), "x", 1).unwrap();
    assert!(db.msg_delete("x", 2).unwrap());
    assert!(db.is_tombstoned("x").unwrap());
    assert!(!db.msg_insert(&msg("x", false, 1, 1)).unwrap(), "удалённое из чужого журнала не появляется");
    assert!(db.journal_for("x").unwrap().is_empty(), "следы в журнале удалены");
    assert_eq!(db.pending_count("dev-b").unwrap(), 0, "очередь очищена");
}

#[test]
fn прочитано_до_номера() {
    let s = store();
    let db = Db(&s);
    for i in 1..=5 {
        db.msg_insert(&msg(&format!("in{i}"), false, i, i)).unwrap();
    }
    db.msg_insert(&msg("out", true, 6, 6)).unwrap();
    let ids = db.mark_read_upto("bob", 3, 100).unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(db.unread("bob").unwrap().len(), 2);
    assert!(db.mark_read_upto("bob", 3, 200).unwrap().is_empty(), "повторно — ничего");
    let sums = db.chat_summaries().unwrap();
    let (last, unread) = &sums["bob"];
    assert_eq!(last.as_ref().unwrap().id, "out");
    assert_eq!(*unread, 2);
    assert!(db.msg_read_one("in5", 300).unwrap());
    assert!(!db.msg_read_one("out", 300).unwrap(), "своё не отмечается");
}

#[test]
fn журнал_по_водяным_знакам() {
    let s = store();
    let db = Db(&s);
    for i in 1..=5 {
        assert!(db.journal_add(&ev("a", i, "m", &format!("a{i}"))).unwrap());
    }
    for i in 1..=3 {
        db.journal_add(&ev("b", i, "st", &format!("b{i}"))).unwrap();
    }
    assert!(!db.journal_add(&ev("a", 1, "m", "a1")).unwrap(), "повтор");
    let wm: HashMap<String, i64> = [("a".to_owned(), 2)].into();
    assert_eq!(db.journal_count_after(&wm).unwrap(), 6);
    let all: Vec<(String, i64)> = db.journal_after(&wm, 100).unwrap().into_iter().map(|e| (e.source, e.seq)).collect();
    let want: Vec<(String, i64)> = [("a", 3), ("a", 4), ("a", 5), ("b", 1), ("b", 2), ("b", 3)]
        .into_iter()
        .map(|(s, n)| (s.to_owned(), n))
        .collect();
    assert_eq!(all, want);
    let part: Vec<(String, i64)> = db.journal_after(&wm, 4).unwrap().into_iter().map(|e| (e.source, e.seq)).collect();
    assert_eq!(part.len(), 4, "по порядку внутри источника, без пропусков");
    assert_eq!(part[3], ("b".to_owned(), 1));
    let done: HashMap<String, i64> = [("a".to_owned(), 5), ("b".to_owned(), 3)].into();
    assert_eq!(db.journal_count_after(&done).unwrap(), 0);
}

#[test]
fn аватарка_в_журнале_остаётся_последняя() {
    // Новая аватарка убирает прежние события «av», но не саму себя — даже если её время меньше текущего
    // (запись в базу заняла время): иначе аватарка не дойдёт до своих устройств.
    let s = store();
    let db = Db(&s);
    db.journal_add(&ev("a", 1, "av", "avatar")).unwrap();
    db.journal_add(&ev("b", 1, "av", "avatar")).unwrap();
    db.journal_add(&ev("a", 2, "m", "m2")).unwrap();
    db.journal_add(&ev("a", 3, "av", "avatar")).unwrap();
    assert_eq!(db.journal_prune_kind_except("av", "a", 3).unwrap(), 2);
    let all: Vec<(String, i64)> =
        db.journal_after(&HashMap::new(), 100).unwrap().into_iter().map(|e| (e.source, e.seq)).collect();
    assert_eq!(all, vec![("a".to_owned(), 2), ("a".to_owned(), 3)]);
}

#[test]
fn очередь_доставки() {
    let s = store();
    let db = Db(&s);
    db.pending_add("r1", "bob", "d1", "msg", &json!({"id": "m1", "rid": "r1"}), "m1", 1).unwrap();
    db.pending_add("r2", "bob", "d1", "read", &json!({"ids": ["x"], "rid": "r2"}), "", 2).unwrap();
    db.pending_add("r3", "bob", "d2", "msg", &json!({"id": "m1", "rid": "r3"}), "m1", 1).unwrap();
    let p = db.pending_for("d1").unwrap();
    assert_eq!(p.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["r1", "r2"]);
    assert_eq!(db.pending_done("r1", "d2").unwrap(), None, "подтверждение от другого устройства не считается");
    assert_eq!(db.pending_done("r1", "d1").unwrap(), Some(("msg".to_owned(), "m1".to_owned())));
    assert_eq!(db.pending_for_msg("m1").unwrap(), 1);
    db.pending_drop_device("d2").unwrap();
    assert_eq!(db.pending_for_msg("m1").unwrap(), 0);
}

#[test]
fn файлы_и_автоочистка() {
    let s = store();
    let db = Db(&s);
    const H: i64 = 3_600_000;
    let now = 1000 * H;
    let mut read = msg("read", false, 1, now - 30 * H);
    read.read_at = Some(now - 25 * H);
    db.msg_insert(&read).unwrap();
    db.msg_insert(&msg("fresh", false, 2, now - H)).unwrap();
    db.msg_insert(&msg("old", false, 3, now - 80 * H)).unwrap();
    db.file_put(&FileRow {
        id: "f1".into(),
        chat: "bob".into(),
        msg_id: "old".into(),
        outgoing: false,
        offer: "{}".into(),
        peer: "d1".into(),
        path: String::new(),
        stamp: String::new(),
        state: "offered".into(),
        bytes: 0,
        error: String::new(),
        updated_at: 0,
    })
    .unwrap();
    assert_eq!(db.files_by_state(&["offered"]).unwrap().len(), 1);
    assert_eq!(db.cleanup(true, false, now).unwrap(), 1, "прочитанное больше суток назад");
    assert_eq!(db.cleanup(false, true, now).unwrap(), 1, "непрочитанное больше 72 часов");
    assert!(db.file_get("f1").unwrap().is_none(), "файл удалён вместе с сообщением");
    assert!(db.msg_get("fresh").unwrap().is_some());
}

#[test]
fn избранное_не_очищается() {
    const H: i64 = 3_600_000;
    let now = 1000 * H;
    let fill = |db: &Db| {
        // Заметка и сохранённое из переписки (отправитель — собеседник) — давно, «доставлены» и прочитаны.
        for (i, (id, sender)) in [("note", "alice"), ("from-bob", "bob")].into_iter().enumerate() {
            let mut m = msg(id, true, i as i64 + 1, now - 100 * H);
            m.chat = SAVED_CHAT.into();
            m.sender = sender.into();
            m.status = MsgStatus::Delivered as i64;
            m.delivered_at = Some(now - 100 * H);
            db.msg_insert(&m).unwrap();
        }
        let mut read = msg("read", false, 3, now - 100 * H);
        read.read_at = Some(now - 90 * H);
        db.msg_insert(&read).unwrap();
        db.msg_insert(&msg("old", false, 4, now - 100 * H)).unwrap();
    };
    let left = |db: &Db| -> Vec<String> {
        let mut ids: Vec<String> = ["bob", SAVED_CHAT]
            .iter()
            .flat_map(|c| db.msg_list(c, None, 50).unwrap().into_iter().map(|m| m.id))
            .collect();
        ids.sort();
        ids
    };

    // Движок (со следами в журнале).
    let s = store();
    let db = Db(&s);
    fill(&db);
    assert_eq!(db.cleanup(true, true, now).unwrap(), 2, "удалены только сообщения переписки");
    assert_eq!(left(&db), ["from-bob", "note"]);
    let sums = db.chat_summaries().unwrap();
    assert_eq!(sums[SAVED_CHAT].1, 0, "в Избранном нет непрочитанных");
    assert!(sums[SAVED_CHAT].0.is_some());

    // Хранилище — те же правила.
    let s = store();
    let db = Db(&s);
    fill(&db);
    assert_eq!(s.apply_cleanup(CleanupPolicy { read_after_24h: true, unread_after_72h: true }, now).unwrap(), 2);
    assert_eq!(left(&db), ["from-bob", "note"]);
}

// ---------- движок без сервера ----------

struct NoRtc;

#[async_trait]
impl RtcHost for NoRtc {
    async fn create(&self, _: &str, _: &[IceServer], _: bool) -> Result<()> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn offer(&self, _: &str) -> Result<String> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn answer(&self, _: &str, _: &str) -> Result<String> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn set_answer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
    async fn add_candidate(&self, _: &str, _: &IceCandidate) -> Result<()> {
        Ok(())
    }
    async fn open_channel(&self, _: &str, _: &str) -> Result<()> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn send_text(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn send_binary(&self, _: &str, _: &str, _: &[u8]) -> Result<()> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn close_channel(&self, _: &str, _: &str) {}
    async fn close(&self, _: &str) {}
    async fn create_call(&self, _: &str, _: &[IceServer], _: bool) -> Result<()> {
        Err(Error::Net("нет WebRTC".into()))
    }
    async fn set_muted(&self, _: &str, _: bool) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<Value>>);

impl Output for Events {
    fn emit(&self, v: Value) {
        self.0.lock().unwrap().push(v);
    }
}

#[test]
fn движок_без_аккаунта() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config {
        data_dir: dir.path().join("data"),
        download_dir: dir.path().join("downloads"),
        device_name: "тест".into(),
        platform: "linux".into(),
        key: KeySource::Provided(Zeroizing::new([5u8; 32])),
        relay_only: false,
    };
    let out = Arc::new(Events::default());
    let h = engine::start(cfg, Arc::new(NoRtc), out.clone()).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let st = h.request("state", json!({})).await.unwrap();
        assert!(st["account"].is_null());
        assert_eq!(st["connected"], false);

        let l = h
            .request("link.parse", json!({"url": "netlyro://join?s=chat.example.org%3A8443&t=abc&fp=AAAA"}))
            .await
            .unwrap();
        assert_eq!(l["server"], "chat.example.org:8443");
        assert_eq!(l["invite"], "abc");
        assert!(h.request("link.parse", json!({"url": "https://example.org"})).await.is_err());

        assert!(h.request("messages.send", json!({"chat": "bob", "text": "привет"})).await.is_err());
        assert!(
            h.request("messages.send", json!({"chat": SAVED_CHAT, "text": "заметка"})).await.is_err(),
            "нет аккаунта"
        );
        assert!(h.request("messages.save", json!({"id": "нет"})).await.is_err());
        assert!(h.request("files.send", json!({"chat": SAVED_CHAT, "path": "/etc/hostname"})).await.is_err());
        let st = h.request("storage.info", json!({})).await.unwrap();
        assert_eq!(st["saved_files"], 0);
        assert_eq!(st["auto"], true, "автоскачивание Избранного включено сразу");
        assert_eq!(h.request("settings.get", json!({})).await.unwrap()["saved_auto"], true);
        assert!(h.request("avatars.get", json!({"login": "bob"})).await.is_err(), "нет аккаунта");
        // «Журнал работы»: последние строки движка и версия.
        engine::tracing_log("проверка журнала");
        let log = h.request("log.get", json!({})).await.unwrap();
        assert_eq!(log["version"], env!("CARGO_PKG_VERSION"));
        let lines = log["lines"].as_array().unwrap();
        assert!(lines.iter().any(|l| l["s"] == "проверка журнала" && l["t"].as_u64().unwrap_or(0) > 0), "{log}");
        assert!(h.request("link.cancel", json!({})).await.is_ok(), "отмена без привязки — не ошибка");
        assert!(h.request("нет.такого", json!({})).await.is_err());
        let s = h.request("settings.get", json!({})).await.unwrap();
        assert!(s["download_dir"].as_str().unwrap().ends_with("downloads"));

        // Ответ мосту приходит событием с тем же идентификатором.
        h.request_with_id("state", json!({}), json!(42));
        for _ in 0..50 {
            if out.0.lock().unwrap().iter().any(|v| v["t"] == "reply" && v["id"] == 42) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(out.0.lock().unwrap().iter().any(|v| v["t"] == "reply" && v["id"] == 42 && v["ok"].is_object()));
    });
    assert!(h.shutdown_wait(std::time::Duration::from_secs(10)), "движок не остановился");
}
