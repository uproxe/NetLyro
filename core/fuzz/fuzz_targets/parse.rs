//! Разбор данных от сервера и собеседника: сигнализация, кадры каналов, конверты и их тела,
//! ссылки на контакт, QR-код и первое сообщение привязки устройства. Ни одна строка не должна
//! приводить к панике — только к ошибке.
#![no_main]

use libfuzzer_sys::fuzz_target;
use netlyro_core::{account, envelope, files, link, p2p, safety, sessions};

fuzz_target!(|data: &[u8]| {
    let s = String::from_utf8_lossy(data);
    let s = s.as_ref();

    if let Ok(w) = p2p::decode_signal(s) {
        let _ = w.is_prekey();
    }
    let _ = p2p::decode_msg_frame(s);
    let _ = p2p::decode_chunk_frame(data);
    let _ = p2p::file_id_from_label(s);
    let _ = p2p::candidate_type(s);
    let _ = envelope::sdp_fingerprint(s);
    let _ = files::sanitize_name(s);
    let _ = account::valid_device_id(s);
    let _ = account::parse_ed(s);
    let _ = account::parse_curve(s);

    if let Ok(env) = serde_json::from_slice::<envelope::Envelope>(data) {
        let mut guard = envelope::ReplayGuard::new(60_000, 16);
        let _ = guard.check(&env, 0);
        let _ = guard.check(&env, i64::MAX / 2);
    }
    if let Ok(c) = serde_json::from_slice::<p2p::CallBody>(data) {
        let _ = c.check();
    }
    let _ = serde_json::from_slice::<p2p::RtcBody>(data);
    let _ = serde_json::from_slice::<p2p::FileControl>(data);
    let _ = serde_json::from_slice::<sessions::WireOlm>(data);
    let _ = serde_json::from_slice::<account::DeviceList>(data);
    if let Ok(offer) = serde_json::from_slice::<files::FileOffer>(data) {
        let _ = files::total_chunks(offer.size);
    }
    let _ = serde_json::from_slice::<link::LinkMsg>(data);

    let _ = safety::ContactLink::parse(s);
    let _ = safety::codes_match("1234 5678", s);
    let _ = link::LinkInitiator::start(s, Some("abc"), "user");
    let _ = link::LinkInitiator::start(s, None, "user");
    let mut r = link::LinkRecipient::new("abc", "user");
    let _ = r.receive_initial(s);
});
