//! Протокол прямого соединения и передача файла с продолжением.

use netlyro_core::files::{CHUNK_SIZE, TAG_SIZE};
use netlyro_core::p2p::*;
use netlyro_core::sessions::WireOlm;
use netlyro_core::transfer::{IncomingFile, OutgoingFile};

#[test]
fn встречный_вызов() {
    let (a, b) = ("AAAAAAAAAAAAAAAAAAAAAA", "BBBBBBBBBBBBBBBBBBBBBB");
    assert!(is_polite(a, b) && !is_polite(b, a));
    assert_eq!(on_offer(a, b, None, "c1"), OfferAction::Accept);
    assert_eq!(on_offer(a, b, Some(("c1", true)), "c1"), OfferAction::Renegotiate);
    // Оба начали одновременно: уступает устройство с меньшим идентификатором.
    assert_eq!(on_offer(a, b, Some(("mine", false)), "theirs"), OfferAction::YieldAndAccept);
    assert_eq!(on_offer(b, a, Some(("mine", false)), "theirs"), OfferAction::Ignore);
    // Собеседник заменяет установленное соединение (сменилась сеть) — принимаем.
    assert_eq!(on_offer(b, a, Some(("old", true)), "new"), OfferAction::YieldAndAccept);
}

#[test]
fn конверты_звонка() {
    let ice = IceCandidate {
        candidate: "candidate:1 1 udp 2130706431 10.0.0.2 50000 typ host".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
        username_fragment: None,
    };
    let b = CallBody::new("звонок-1").conn("c1").candidate(ice);
    let v = serde_json::to_value(&b).unwrap();
    assert_eq!(v["call"], "звонок-1");
    assert!(v.get("sdp").is_none() && v.get("reason").is_none(), "пустые поля не передаются: {v}");
    let back: CallBody = serde_json::from_value(v).unwrap();
    assert_eq!(back, b);
    back.check().unwrap();
    // Лишние поля и слишком длинные номера отвергаются.
    assert!(serde_json::from_value::<CallBody>(serde_json::json!({"call": "x", "лишнее": 1})).is_err());
    assert!(CallBody::new(&"x".repeat(65)).check().is_err());
    assert!(CallBody::new("").check().is_err());
    assert!(CallBody::new("x").conn("").check().is_err());
    assert!(CallBody::new("x").reason(&"r".repeat(65)).check().is_err());
}

// Входящий звонит дольше, чем ждёт ответа вызывающий.
const _: () = assert!(CALL_RING_SECS < CALL_INCOMING_SECS);

#[test]
fn кадры_и_сигнализация() {
    let w = WireOlm { t: 1, body: "QUJD".into() };
    assert_eq!(decode_signal(&encode_signal(&w)).unwrap(), w);
    assert_eq!(decode_msg_frame(&encode_msg_frame(&w)).unwrap(), w);
    assert!(decode_signal("не base64").is_err());

    let sealed = vec![7u8; CHUNK_SIZE + TAG_SIZE];
    let f = encode_chunk_frame(42, &sealed);
    assert_eq!(f.len(), 8 + CHUNK_SIZE + TAG_SIZE);
    let (i, s) = decode_chunk_frame(&f).unwrap();
    assert_eq!((i, s), (42, sealed.as_slice()));
    assert!(decode_chunk_frame(&f[..10]).is_err());
    assert!(decode_chunk_frame(&[0u8; 8 + CHUNK_SIZE + TAG_SIZE + 1]).is_err());

    assert_eq!(file_id_from_label(&file_channel_label("abc")), Some("abc"));
    assert_eq!(file_id_from_label("msg"), None);
    assert_eq!(candidate_type("candidate:1 1 udp 2130706431 10.0.0.2 50000 typ host"), Some("host"));
    assert_eq!(
        candidate_type("candidate:2 1 udp 16777215 11.0.0.1 49170 typ relay raddr 0.0.0.0 rport 0"),
        Some("relay")
    );

    let c = IceCandidate {
        candidate: "candidate:1".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
        username_fragment: None,
    };
    let j = serde_json::to_value(&c).unwrap();
    assert_eq!(j["sdpMLineIndex"], 0);
    assert_eq!(j["sdpMid"], "0");
    let body = RtcBody::ice("conn1", c.clone());
    let back: RtcBody = serde_json::from_value(serde_json::to_value(&body).unwrap()).unwrap();
    assert_eq!(back.candidate, Some(c));
}

fn make_file(dir: &std::path::Path, name: &str, size: usize) -> std::path::PathBuf {
    let p = dir.join(name);
    let data: Vec<u8> = (0..size).map(|i| (i * 7 % 253) as u8).collect();
    std::fs::write(&p, data).unwrap();
    p
}

#[test]
fn передача_с_обрывом_и_продолжением() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "отчёт.bin", 10 * CHUNK_SIZE + 123);
    let out = OutgoingFile::prepare(&src, "application/octet-stream").unwrap();
    let dl = tmp.path().join("загрузки");

    // Первая попытка: 4 куска, затем «обрыв» посередине пятого (недописанный кусок в .part).
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    let mut r = out.reader(0).unwrap();
    for _ in 0..4 {
        let (i, c) = r.next_chunk().unwrap().unwrap();
        assert!(inc.push(i, &c).unwrap());
    }
    drop(inc);
    {
        use std::io::Write;
        let part = IncomingFile::part_path(&dl, &out.offer);
        let mut f = std::fs::OpenOptions::new().append(true).open(part).unwrap();
        f.write_all(&[1, 2, 3, 4, 5]).unwrap();
    }

    // После переподключения: продолжить с 4-го куска.
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    assert_eq!(inc.next_index(), 4);
    let mut r = out.reader(inc.next_index()).unwrap();
    // Повтор уже полученного куска (пришёл дважды) пропускается.
    let mut r0 = out.reader(3).unwrap();
    let (i3, c3) = r0.next_chunk().unwrap().unwrap();
    assert!(!inc.push(i3, &c3).unwrap());
    while let Some((i, c)) = r.next_chunk().unwrap() {
        inc.push(i, &c).unwrap();
    }
    assert!(inc.is_complete());
    let saved = inc.finish().unwrap();
    assert_eq!(saved.file_name().unwrap(), "отчёт.bin");
    assert_eq!(std::fs::read(&saved).unwrap(), std::fs::read(&src).unwrap());
    assert!(!IncomingFile::part_path(&dl, &out.offer).exists());

    // Второй такой же файл получает другое имя.
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    let mut r = out.reader(0).unwrap();
    while let Some((i, c)) = r.next_chunk().unwrap() {
        inc.push(i, &c).unwrap();
    }
    assert_eq!(inc.finish().unwrap().file_name().unwrap(), "отчёт (2).bin");
}

#[test]
fn одноимённые_файлы_одновременно_не_затирают_друг_друга() {
    let tmp = tempfile::tempdir().unwrap();
    let a = make_file(tmp.path(), "конфиг.netloom", CHUNK_SIZE + 10);
    let other = tmp.path().join("b");
    std::fs::create_dir_all(&other).unwrap();
    let b = make_file(&other, "конфиг.netloom", 100);
    let oa = OutgoingFile::prepare(&a, "x").unwrap();
    let ob = OutgoingFile::prepare(&b, "x").unwrap();
    let dl = tmp.path().join("dl");
    // Оба начали приниматься, пока имя ещё свободно.
    let mut ia = IncomingFile::open(&dl, &oa.offer).unwrap();
    let mut ib = IncomingFile::open(&dl, &ob.offer).unwrap();
    for (inc, out) in [(&mut ia, &oa), (&mut ib, &ob)] {
        let mut r = out.reader(0).unwrap();
        while let Some((i, c)) = r.next_chunk().unwrap() {
            inc.push(i, &c).unwrap();
        }
    }
    let pb = ib.finish().unwrap();
    let pa = ia.finish().unwrap();
    assert_eq!(pb.file_name().unwrap(), "конфиг.netloom");
    assert_eq!(pa.file_name().unwrap(), "конфиг (2).netloom");
    assert_eq!(std::fs::read(&pa).unwrap(), std::fs::read(&a).unwrap());
    assert_eq!(std::fs::read(&pb).unwrap(), std::fs::read(&b).unwrap());
}

#[test]
fn пропуск_куска_и_порча_part() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "a.bin", 3 * CHUNK_SIZE);
    let out = OutgoingFile::prepare(&src, "x").unwrap();
    let dl = tmp.path().join("dl");
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    let mut r = out.reader(0).unwrap();
    let (_, c0) = r.next_chunk().unwrap().unwrap();
    let (i1, c1) = r.next_chunk().unwrap().unwrap();
    assert!(inc.push(i1, &c1).is_err(), "кусок 1 раньше куска 0");
    inc.push(0, &c0).unwrap();
    inc.push(i1, &c1).unwrap();
    drop(inc);

    // .part испорчен на диске — итоговая проверка SHA-256 это ловит и удаляет файл.
    let part = IncomingFile::part_path(&dl, &out.offer);
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[10] ^= 0xff;
    std::fs::write(&part, bytes).unwrap();
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    let mut r = out.reader(inc.next_index()).unwrap();
    while let Some((i, c)) = r.next_chunk().unwrap() {
        inc.push(i, &c).unwrap();
    }
    assert!(inc.finish().is_err());
    assert!(!part.exists());
}

#[test]
fn изменённый_файл_не_отправляется() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "b.bin", 2 * CHUNK_SIZE);
    let out = OutgoingFile::prepare(&src, "x").unwrap();
    assert!(out.unchanged());
    std::fs::write(&src, b"changed").unwrap();
    assert!(!out.unchanged());
    assert!(out.reader(0).is_err());
}

#[test]
fn пустой_файл() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "пусто.txt", 0);
    let out = OutgoingFile::prepare(&src, "text/plain").unwrap();
    let dl = tmp.path().join("dl");
    let mut inc = IncomingFile::open(&dl, &out.offer).unwrap();
    let mut r = out.reader(0).unwrap();
    let (i, c) = r.next_chunk().unwrap().unwrap();
    inc.push(i, &c).unwrap();
    assert!(r.next_chunk().unwrap().is_none());
    let p = inc.finish().unwrap();
    assert_eq!(std::fs::metadata(p).unwrap().len(), 0);
}
