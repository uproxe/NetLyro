//! Шифрование файлов по кускам.
//!
//! Для каждого файла — свой случайный ключ AES-256-GCM. Ключ, размер, число кусков и SHA-256
//! всего файла уходят собеседнику внутри Olm (в сообщении `msg` с предложением файла). Куски по 16 КиБ идут по
//! DataChannel; номер куска и общее число кусков входят в одноразовое число и в
//! дополнительные данные AEAD, поэтому подмена, перестановка, повтор и обрезка обнаруживаются.
//! Память не зависит от размера файла: в ней только текущий кусок.

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Nonce, Payload};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::util::{b64, b64_decode_array, random_bytes, random_id};
use crate::{Error, Result};

/// Размер куска открытого текста.
pub const CHUNK_SIZE: usize = 16 * 1024;
/// Добавка AES-GCM к каждому куску.
pub const TAG_SIZE: usize = 16;
/// Предел размера файла по ТЗ — 1 ГБ (берём 1 ГиБ).
pub const MAX_FILE_SIZE: u64 = 1 << 30;

const AAD_PREFIX: &[u8] = b"netlyro-file-v1";

/// Сколько кусков в файле такого размера (у пустого файла — один пустой кусок).
pub fn total_chunks(size: u64) -> u64 {
    if size == 0 { 1 } else { size.div_ceil(CHUNK_SIZE as u64) }
}

/// Предложение файла — уходит внутри Olm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileOffer {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub chunks: u64,
    /// SHA-256 всего файла, base64.
    pub sha256: String,
    /// Ключ AES-256-GCM, base64.
    pub key: String,
}

impl FileOffer {
    /// Новое предложение: случайные идентификатор и ключ. SHA-256 считается заранее
    /// (потоково, см. [`FileHasher`]).
    pub fn new(name: &str, size: u64, mime: &str, sha256: [u8; 32]) -> Result<(Self, Zeroizing<[u8; 32]>)> {
        if size > MAX_FILE_SIZE {
            return Err(Error::Invalid("файл больше 1 ГБ".into()));
        }
        let key = Zeroizing::new(random_bytes::<32>());
        let offer = Self {
            id: random_id(16),
            name: sanitize_name(name),
            size,
            mime: mime.chars().take(100).collect(),
            chunks: total_chunks(size),
            sha256: b64(sha256),
            key: b64(*key),
        };
        Ok((offer, key))
    }

    /// Проверка полученного предложения и шифр для приёма.
    pub fn cipher(&self) -> Result<ChunkCipher> {
        if self.size > MAX_FILE_SIZE
            || self.chunks != total_chunks(self.size)
            || self.id.is_empty()
            || self.id.len() > 64
        {
            return Err(Error::Invalid("поля предложения файла".into()));
        }
        let key = Zeroizing::new(b64_decode_array::<32>(&self.key)?);
        Ok(ChunkCipher::new(&key, &self.id, self.size))
    }

    /// Ожидаемый SHA-256.
    pub fn expected_sha256(&self) -> Result<[u8; 32]> {
        b64_decode_array::<32>(&self.sha256)
    }
}

/// Имя файла без путей и управляющих символов (защита от «../../» в имени).
pub fn sanitize_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .take(200)
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim().to_owned();
    if cleaned.is_empty() { "файл".to_owned() } else { cleaned }
}

/// Шифр кусков одного файла.
pub struct ChunkCipher {
    aead: Aes256Gcm,
    file_id: String,
    size: u64,
    total: u64,
}

impl ChunkCipher {
    pub fn new(key: &[u8; 32], file_id: &str, size: u64) -> Self {
        let aead = Aes256Gcm::new_from_slice(key).expect("длина ключа 32");
        Self { aead, file_id: file_id.to_owned(), size, total: total_chunks(size) }
    }

    /// Сколько кусков.
    pub fn total(&self) -> u64 {
        self.total
    }

    /// Ожидаемая длина открытого текста куска `index`.
    pub fn plain_len(&self, index: u64) -> usize {
        if index + 1 < self.total { CHUNK_SIZE } else { (self.size - (self.total - 1) * CHUNK_SIZE as u64) as usize }
    }

    fn nonce(index: u64) -> Nonce<Aes256Gcm> {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&index.to_be_bytes());
        Nonce::<Aes256Gcm>::from(n)
    }

    fn aad(&self, index: u64) -> Vec<u8> {
        let id = self.file_id.as_bytes();
        let mut a = Vec::with_capacity(AAD_PREFIX.len() + 2 + id.len() + 16);
        a.extend_from_slice(AAD_PREFIX);
        a.extend_from_slice(&(id.len() as u16).to_be_bytes());
        a.extend_from_slice(id);
        a.extend_from_slice(&index.to_be_bytes());
        a.extend_from_slice(&self.total.to_be_bytes());
        a
    }

    /// Зашифровать кусок.
    pub fn seal(&self, index: u64, plain: &[u8]) -> Result<Vec<u8>> {
        if index >= self.total || plain.len() != self.plain_len(index) {
            return Err(Error::Invalid("номер или длина куска".into()));
        }
        let aad = self.aad(index);
        self.aead
            .encrypt(&Self::nonce(index), Payload { msg: plain, aad: &aad })
            .map_err(|_| Error::Invalid("шифрование куска".into()))
    }

    /// Расшифровать кусок; подмена, чужой номер или другой файл — ошибка.
    pub fn open(&self, index: u64, sealed: &[u8]) -> Result<Vec<u8>> {
        if index >= self.total || sealed.len() != self.plain_len(index) + TAG_SIZE {
            return Err(Error::Decrypt("номер или длина куска".into()));
        }
        let aad = self.aad(index);
        self.aead
            .decrypt(&Self::nonce(index), Payload { msg: sealed, aad: &aad })
            .map_err(|_| Error::Decrypt("кусок файла повреждён или подменён".into()))
    }
}

/// Потоковый SHA-256 файла.
#[derive(Default)]
pub struct FileHasher {
    h: Sha256,
    len: u64,
}

impl FileHasher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, data: &[u8]) {
        self.h.update(data);
        self.len += data.len() as u64;
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn finish(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(&self.h.finalize());
        out
    }
}

/// Приём файла: куски строго по порядку, в конце — проверка длины и SHA-256.
pub struct FileReceiver {
    cipher: ChunkCipher,
    next: u64,
    hasher: FileHasher,
    expected: [u8; 32],
    size: u64,
}

impl FileReceiver {
    pub fn new(offer: &FileOffer) -> Result<Self> {
        Ok(Self {
            cipher: offer.cipher()?,
            next: 0,
            hasher: FileHasher::new(),
            expected: offer.expected_sha256()?,
            size: offer.size,
        })
    }

    /// Номер следующего ожидаемого куска (для докачки после обрыва).
    pub fn next_index(&self) -> u64 {
        self.next
    }

    /// Принять кусок; возвращает открытый текст для записи на диск.
    pub fn push(&mut self, index: u64, sealed: &[u8]) -> Result<Vec<u8>> {
        if index != self.next {
            return Err(Error::Decrypt(format!("ожидался кусок {}, пришёл {index}", self.next)));
        }
        let plain = self.cipher.open(index, sealed)?;
        self.hasher.update(&plain);
        self.next += 1;
        Ok(plain)
    }

    /// Все ли куски получены.
    pub fn is_complete(&self) -> bool {
        self.next == self.cipher.total()
    }

    /// Завершение: файл целиком совпал с отправленным.
    pub fn finish(self) -> Result<()> {
        if !self.is_complete() || self.hasher.len() != self.size {
            return Err(Error::Decrypt("файл получен не полностью".into()));
        }
        if self.hasher.finish() != self.expected {
            return Err(Error::Decrypt("контрольная сумма файла не совпала".into()));
        }
        Ok(())
    }
}
