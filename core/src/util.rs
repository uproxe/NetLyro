//! Мелочи: случайные байты, base64, время.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};

use crate::{Error, Result};

/// Случайные байты из генератора ОС.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("генератор случайных чисел ОС недоступен");
    b
}

/// Случайный идентификатор: `n` байт в base64url без дополнения.
pub fn random_id(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("генератор случайных чисел ОС недоступен");
    URL_SAFE_NO_PAD.encode(b)
}

/// base64 (стандартный алфавит, без дополнения) — как у ключей vodozemac.
pub fn b64(data: impl AsRef<[u8]>) -> String {
    STANDARD_NO_PAD.encode(data)
}

/// base64url без дополнения — для ссылок и идентификаторов.
pub fn b64url(data: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Разбирает base64 в любом распространённом варианте (как сервер).
pub fn b64_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    for e in [&STANDARD_NO_PAD, &STANDARD, &URL_SAFE_NO_PAD, &URL_SAFE] {
        if let Ok(b) = e.decode(s) {
            return Ok(b);
        }
    }
    Err(Error::Invalid("не base64".into()))
}

/// Разбирает base64 ровно в `N` байт.
pub fn b64_decode_array<const N: usize>(s: &str) -> Result<[u8; N]> {
    let v = b64_decode(s)?;
    v.as_slice().try_into().map_err(|_| Error::Invalid(format!("ожидалось {N} байт, получено {}", v.len())))
}

/// Текущее время, миллисекунды Unix.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}
