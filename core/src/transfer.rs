//! Передача файла с диска на диск с продолжением после обрыва.
//!
//! Отправитель читает файл кусками и шифрует их на лету; получатель пишет расшифрованное в
//! `<имя>.part` и после последнего куска сверяет SHA-256 всего файла. В памяти только текущий кусок.
//!
//! После обрыва получатель смотрит длину `.part`, отбрасывает недописанный кусок, заново
//! считает SHA-256 записанного и просит продолжить с первого недостающего куска. Если исходный
//! файл у отправителя изменился (размер или время изменения), передача отменяется.
//!
//! Файлы «Избранного» между своими устройствами идут так же, только хранятся зашифрованными:
//! отправитель читает готовые куски ([`crate::vault::SealedReader`]), получатель пишет их как есть
//! ([`IncomingFile::open_sealed`]), проверив каждый.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::files::{CHUNK_SIZE, ChunkCipher, FileHasher, FileOffer, TAG_SIZE, sanitize_name, total_chunks};
use crate::util::b64_decode_array;
use crate::{Error, Result};

/// Отметка о файле отправителя: по ней видно, что файл не менялся.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified_ms: i64,
}

impl FileStamp {
    pub fn of(path: &Path) -> Result<Self> {
        let m = std::fs::metadata(path)?;
        let modified_ms = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ok(Self { size: m.len(), modified_ms })
    }
}

/// Исходящий файл: предложение, ключ и откуда читать.
#[derive(Clone, Serialize, Deserialize)]
pub struct OutgoingFile {
    pub path: PathBuf,
    pub stamp: FileStamp,
    pub offer: FileOffer,
}

impl std::fmt::Debug for OutgoingFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutgoingFile").field("path", &self.path).field("id", &self.offer.id).finish_non_exhaustive()
    }
}

impl OutgoingFile {
    /// Подготовить файл к отправке: прочитать один раз потоком и посчитать SHA-256.
    pub fn prepare(path: &Path, mime: &str) -> Result<Self> {
        let stamp = FileStamp::of(path)?;
        let mut f = File::open(path)?;
        let mut h = FileHasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        if h.len() != stamp.size || FileStamp::of(path)? != stamp {
            return Err(Error::Invalid("файл изменился во время подготовки".into()));
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("файл");
        let (offer, _key) = FileOffer::new(name, stamp.size, mime, h.finish())?;
        Ok(Self { path: path.to_owned(), stamp, offer })
    }

    /// Файл на месте и не менялся.
    pub fn unchanged(&self) -> bool {
        FileStamp::of(&self.path).is_ok_and(|s| s == self.stamp)
    }

    /// Чтение кусков начиная с `from`.
    pub fn reader(&self, from: u64) -> Result<ChunkReader> {
        if !self.unchanged() {
            return Err(Error::Invalid("файл изменился или удалён".into()));
        }
        let cipher = self.offer.cipher()?;
        if from > cipher.total() {
            return Err(Error::Invalid("номер куска за концом файла".into()));
        }
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(from * CHUNK_SIZE as u64))?;
        Ok(ChunkReader { file, cipher, next: from, buf: vec![0u8; CHUNK_SIZE] })
    }
}

/// Источник кусков для отправки: `(номер, шифротекст)` по порядку, `None` — конец.
pub trait ChunkSource: Send {
    fn next_chunk(&mut self) -> Result<Option<(u64, Vec<u8>)>>;
}

impl ChunkSource for ChunkReader {
    fn next_chunk(&mut self) -> Result<Option<(u64, Vec<u8>)>> {
        ChunkReader::next_chunk(self)
    }
}

/// Читает и шифрует куски по порядку.
pub struct ChunkReader {
    file: File,
    cipher: ChunkCipher,
    next: u64,
    buf: Vec<u8>,
}

impl ChunkReader {
    /// Следующий кусок: `(номер, шифротекст)`; `None` — файл кончился.
    pub fn next_chunk(&mut self) -> Result<Option<(u64, Vec<u8>)>> {
        if self.next >= self.cipher.total() {
            return Ok(None);
        }
        let len = self.cipher.plain_len(self.next);
        self.file
            .read_exact(&mut self.buf[..len])
            .map_err(|_| Error::Invalid("файл изменился во время отправки".into()))?;
        let sealed = self.cipher.seal(self.next, &self.buf[..len])?;
        let i = self.next;
        self.next += 1;
        Ok(Some((i, sealed)))
    }

    pub fn total(&self) -> u64 {
        self.cipher.total()
    }

    /// Сколько кусков уже прочитано (номер следующего).
    pub fn position(&self) -> u64 {
        self.next
    }
}

/// Входящий файл: пишется в `.part`, после проверки переименовывается.
pub struct IncomingFile {
    offer: FileOffer,
    cipher: ChunkCipher,
    part: PathBuf,
    target: PathBuf,
    file: File,
    hasher: FileHasher,
    next: u64,
    /// В хранилище «Избранного»: на диск идут куски как есть (зашифрованными).
    sealed: bool,
}

impl IncomingFile {
    /// Путь `.part` для предложения в каталоге загрузок.
    pub fn part_path(dir: &Path, offer: &FileOffer) -> PathBuf {
        dir.join(format!(".{}.netlyro.part", offer.id))
    }

    /// Начать приём в хранилище «Избранного» (`dir`) или продолжить по недокачанному: каждый уже
    /// записанный кусок проверяется заново, испорченный и всё после него отбрасываются.
    pub fn open_sealed(dir: &Path, offer: &FileOffer) -> Result<Self> {
        let cipher = offer.cipher()?;
        std::fs::create_dir_all(dir)?;
        let part = crate::vault::part_path(dir, &offer.id);
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&part)?;
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = FileHasher::new();
        let (mut next, mut pos) = (0u64, 0u64);
        while next < cipher.total() {
            let l = (cipher.plain_len(next) + TAG_SIZE) as u64;
            if pos + l > len {
                break;
            }
            let mut sealed = vec![0u8; l as usize];
            file.read_exact(&mut sealed)?;
            let Ok(plain) = cipher.open(next, &sealed) else { break };
            hasher.update(&plain);
            pos += l;
            next += 1;
        }
        file.set_len(pos)?;
        file.seek(SeekFrom::Start(pos))?;
        let target = crate::vault::path(dir, &offer.id);
        Ok(Self { offer: offer.clone(), cipher, part, target, file, hasher, next, sealed: true })
    }

    /// Начать приём или продолжить по существующему `.part`.
    pub fn open(dir: &Path, offer: &FileOffer) -> Result<Self> {
        let cipher = offer.cipher()?;
        std::fs::create_dir_all(dir)?;
        let part = Self::part_path(dir, offer);
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&part)?;
        let len = file.metadata()?.len();
        // Целые куски; недописанный последний отбрасываем.
        let total = total_chunks(offer.size);
        let mut next = (len / CHUNK_SIZE as u64).min(total);
        if next == total && len != offer.size {
            next = total.saturating_sub(1);
        }
        let keep = (next * CHUNK_SIZE as u64).min(offer.size);
        file.set_len(keep)?;
        // SHA-256 уже записанного.
        file.seek(SeekFrom::Start(0))?;
        let mut hasher = FileHasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        let mut left = keep;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                return Err(Error::Invalid(".part короче ожидаемого".into()));
            }
            hasher.update(&buf[..n]);
            left -= n as u64;
        }
        file.seek(SeekFrom::Start(keep))?;
        // Свободное имя выбирается при переименовании (finish), здесь — только желаемое.
        let target = dir.join(sanitize_name(&offer.name));
        Ok(Self { offer: offer.clone(), cipher, part, target, file, hasher, next, sealed: false })
    }

    /// С какого куска продолжать.
    pub fn next_index(&self) -> u64 {
        self.next
    }

    pub fn total(&self) -> u64 {
        self.cipher.total()
    }

    /// Получено байт.
    pub fn received_bytes(&self) -> u64 {
        self.hasher.len()
    }

    /// Принять кусок. Номер должен быть следующим по порядку; повтор уже записанного
    /// (после переподключения) пропускается.
    pub fn push(&mut self, index: u64, sealed: &[u8]) -> Result<bool> {
        if index < self.next {
            return Ok(false);
        }
        if index != self.next {
            return Err(Error::Decrypt(format!("ожидался кусок {}, пришёл {index}", self.next)));
        }
        let plain = Zeroizing::new(self.cipher.open(index, sealed)?);
        self.file.write_all(if self.sealed { sealed } else { &plain[..] })?;
        self.hasher.update(&plain);
        self.next += 1;
        Ok(true)
    }

    pub fn is_complete(&self) -> bool {
        self.next == self.cipher.total()
    }

    /// Завершить: проверить SHA-256 и переименовать. Не совпало — `.part` удаляется.
    pub fn finish(mut self) -> Result<PathBuf> {
        if !self.is_complete() || self.hasher.len() != self.offer.size {
            return Err(Error::Decrypt("файл получен не полностью".into()));
        }
        self.file.flush()?;
        self.file.sync_all()?;
        let expected = b64_decode_array::<32>(&self.offer.sha256)?;
        let got = std::mem::take(&mut self.hasher).finish();
        drop(self.file);
        if got != expected {
            let _ = std::fs::remove_file(&self.part);
            return Err(Error::Decrypt("контрольная сумма файла не совпала — файл удалён".into()));
        }
        if self.sealed {
            if self.target.exists() {
                // Копия уже была (приняли заново) — заменить.
                std::fs::remove_file(&self.target)?;
            }
            std::fs::rename(&self.part, &self.target)?;
            return Ok(self.target);
        }
        let dir = self.target.parent().unwrap_or(Path::new("."));
        let name = self.target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        rename_unique(&self.part, dir, &name)
    }

    /// Отказ или отмена: удалить `.part`.
    pub fn discard(self) {
        let part = self.part.clone();
        drop(self.file);
        let _ = std::fs::remove_file(part);
    }
}

/// `name` под номером: 1 — как есть, 2 — «отчёт (2).pdf» и дальше.
fn numbered(name: &str, i: u32) -> String {
    if i < 2 {
        return name.to_owned();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({i}).{ext}"),
        _ => format!("{name} ({i})"),
    }
}

/// Переименовать готовый файл `from` в папке `dir` под первым свободным именем «отчёт.pdf», «отчёт (2).pdf»…
/// Имя выбирается сейчас, а не в начале приёма: два одноимённых файла, принятые одновременно, не затирают
/// друг друга. Не вышло под этим именем — пробуется следующее: на Android 11+ в общей папке «Загрузки» файл
/// другого приложения (или прошлой установки NetLyro) не виден, а занять его имя нельзя.
pub(crate) fn rename_unique(from: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    let mut failures = 0;
    for i in 1.. {
        let target = dir.join(numbered(name, i));
        if target.exists() {
            continue;
        }
        match std::fs::rename(from, &target) {
            Ok(()) => return Ok(target),
            Err(e) => {
                failures += 1;
                if failures >= 20 || !from.exists() {
                    return Err(e.into());
                }
            }
        }
    }
    unreachable!()
}
