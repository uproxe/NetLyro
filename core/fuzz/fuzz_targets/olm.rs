//! Расшифровка сообщения Olm от собеседника: произвольное сообщение (в том числе «первое», с
//! созданием новой сессии) не должно приводить к панике.
#![no_main]

use std::sync::{Mutex, OnceLock};

use libfuzzer_sys::fuzz_target;
use netlyro_core::{
    account,
    device::DeviceIdentity,
    sessions::{SessionStore, WireOlm},
};

struct State {
    me: DeviceIdentity,
    peer: vodozemac::Curve25519PublicKey,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(|| {
        let mut me = DeviceIdentity::generate();
        let _ = me.one_time_keys_to_upload(0);
        let peer = account::parse_curve(&DeviceIdentity::generate().curve_b64()).expect("ключ");
        Mutex::new(State { me, peer })
    })
}

fuzz_target!(|data: &[u8]| {
    if data.is_empty() {
        return;
    }
    // первый байт — тип сообщения, остальное — тело (как пришло бы в WireOlm, без base64)
    let wire = match serde_json::from_slice::<WireOlm>(data) {
        Ok(w) => w,
        Err(_) => WireOlm { t: data[0] % 3, body: base64_std(&data[1..]) },
    };
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    let State { me, peer } = &mut *st;
    let mut sessions = SessionStore::new();
    let _ = sessions.decrypt(me, peer, &wire);
});

fn base64_std(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n =
            (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}
