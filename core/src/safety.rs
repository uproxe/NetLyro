//! Защитный код (как «код безопасности» в Signal) и личная ссылка на контакт.
//!
//! Защитный код — 60 цифр: по 30 от ключа аккаунта каждого из двоих. Половины
//! упорядочиваются, поэтому у обоих код одинаковый. Совпал при сверке — между
//! собеседниками нет подмены ключей.

use sha2::{Digest, Sha512};

use crate::account::parse_ed;
use crate::util::{b64_decode, b64url};
use crate::{Error, Result};

const ITERATIONS: usize = 5200;
const VERSION: [u8; 2] = [0, 1];

/// 30 цифр для одного аккаунта.
pub fn half(login: &str, account_key: &str) -> Result<String> {
    let key = parse_ed(account_key)?;
    let key = key.as_bytes();
    let mut h = Sha512::new();
    h.update(VERSION);
    h.update(key);
    h.update(login.as_bytes());
    let mut digest: [u8; 64] = [0; 64];
    digest.copy_from_slice(&h.finalize());
    for _ in 1..ITERATIONS {
        let mut h = Sha512::new();
        h.update(digest);
        h.update(key);
        digest.copy_from_slice(&h.finalize());
    }
    let mut out = String::with_capacity(30);
    for chunk in digest[..30].chunks(5) {
        let mut v: u64 = 0;
        for b in chunk {
            v = (v << 8) | u64::from(*b);
        }
        out.push_str(&format!("{:05}", v % 100_000));
    }
    Ok(out)
}

/// Защитный код пары: 60 цифр, одинаковый у обоих.
pub fn safety_code(my_login: &str, my_key: &str, their_login: &str, their_key: &str) -> Result<String> {
    let a = half(my_login, my_key)?;
    let b = half(their_login, their_key)?;
    Ok(if a <= b { a + &b } else { b + &a })
}

/// Код для показа: 12 групп по 5 цифр.
pub fn format_code(code: &str) -> String {
    code.as_bytes().chunks(5).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect::<Vec<_>>().join(" ")
}

/// Сравнение введённого кода с вычисленным (пробелы и дефисы не важны).
pub fn codes_match(expected: &str, entered: &str) -> bool {
    let clean: String = entered.chars().filter(char::is_ascii_digit).collect();
    let exp: String = expected.chars().filter(char::is_ascii_digit).collect();
    exp.len() == 60 && clean == exp
}

/// Личная ссылка или QR-код контакта: сервер, логин, ключ аккаунта.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactLink {
    /// Адрес сервера: `host` или `host:port`.
    pub server: String,
    pub login: String,
    /// Ключ аккаунта, base64.
    pub account_key: String,
    /// Отпечаток SPKI сервера для самоподписанного сертификата (base64url), если есть.
    pub fp: Option<String>,
}

impl ContactLink {
    /// `netlyro://contact?s=…&u=…&k=…[&fp=…]`
    pub fn to_url(&self) -> Result<String> {
        let key = parse_ed(&self.account_key)?;
        let mut s = format!(
            "netlyro://contact?s={}&u={}&k={}",
            pct_encode(&self.server),
            pct_encode(&self.login),
            b64url(key.as_bytes())
        );
        if let Some(fp) = &self.fp {
            s.push_str("&fp=");
            s.push_str(&pct_encode(fp));
        }
        Ok(s)
    }

    /// Разбор ссылки.
    pub fn parse(url: &str) -> Result<Self> {
        let rest = url
            .trim()
            .strip_prefix("netlyro://contact?")
            .ok_or_else(|| Error::Invalid("это не ссылка на контакт NetLyro".into()))?;
        let (mut server, mut login, mut key, mut fp) = (None, None, None, None);
        for pair in rest.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = pct_decode(v)?;
            match k {
                "s" => server = Some(v),
                "u" => login = Some(v),
                "k" => key = Some(v),
                "fp" => fp = Some(v),
                _ => {}
            }
        }
        let server = server.filter(|s| !s.is_empty()).ok_or_else(|| Error::Invalid("нет сервера".into()))?;
        let login = login.filter(|s| !s.is_empty()).ok_or_else(|| Error::Invalid("нет логина".into()))?;
        let key = key.ok_or_else(|| Error::Invalid("нет ключа".into()))?;
        let raw: [u8; 32] = b64_decode(&key)?.try_into().map_err(|_| Error::Invalid("длина ключа".into()))?;
        let ed = vodozemac::Ed25519PublicKey::from_slice(&raw).map_err(|e| Error::Invalid(e.to_string()))?;
        Ok(Self { server, login, account_key: ed.to_base64(), fp })
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex =
                    std::str::from_utf8(&b[i + 1..i + 3]).map_err(|_| Error::Invalid("кодировка ссылки".into()))?;
                out.push(u8::from_str_radix(hex, 16).map_err(|_| Error::Invalid("кодировка ссылки".into()))?);
                i += 3;
            }
            b'%' => return Err(Error::Invalid("кодировка ссылки".into())),
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| Error::Invalid("кодировка ссылки".into()))
}
