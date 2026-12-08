//! Файлы «Избранного» на устройстве.
//!
//! Файл лежит в папке приложения зашифрованным — теми же кусками AES-256-GCM, что идут по сети
//! ([`crate::files::ChunkCipher`]). Ключ — в предложении файла, а оно — только в зашифрованной базе,
//! поэтому копия папки без базы ничего не даёт. Своему устройству куски отдаются как есть, без
//! расшифровки ([`SealedReader`]); приём — [`crate::transfer::IncomingFile::open_sealed`]. Открыть
//! файл — значит расшифровать его во временную папку или в загрузки ([`export`]). Сервер этих файлов
//! не видит и не хранит.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::files::{CHUNK_SIZE, ChunkCipher, FileHasher, FileOffer, MAX_FILE_SIZE, TAG_SIZE, sanitize_name};
use crate::transfer::{ChunkSource, FileStamp, unique_target};
use crate::util::{b64, b64_decode_array};
use crate::{Error, Result};

/// Файл хранилища.
pub fn path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.nlv"))
}

/// Недокачанный файл хранилища.
pub fn part_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.nlv.part"))
}

/// Размер файла хранилища: открытый текст и тег каждого куска.
pub fn sealed_size(offer: &FileOffer) -> u64 {
    offer.size + offer.chunks * TAG_SIZE as u64
}

/// Копия на месте и нужного размера (целостность кусков проверяет получатель и [`export`]).
pub fn present(dir: &Path, offer: &FileOffer) -> bool {
    std::fs::metadata(path(dir, &offer.id)).is_ok_and(|m| m.len() == sealed_size(offer))
}

/// Удалить копию и недокачанное. Возвращает освобождённые байты.
pub fn remove(dir: &Path, id: &str) -> u64 {
    let mut freed = 0;
    for p in [path(dir, id), part_path(dir, id)] {
        if let Ok(m) = std::fs::metadata(&p)
            && std::fs::remove_file(&p).is_ok()
        {
            freed += m.len();
        }
    }
    freed
}

/// Положить файл с диска в хранилище: один проход — SHA-256 и шифрование. Возвращает предложение
/// (с ключом); исходный файл не меняется.
pub fn store(src: &Path, dir: &Path, mime: &str) -> Result<FileOffer> {
    let stamp = FileStamp::of(src)?;
    if stamp.size > MAX_FILE_SIZE {
        return Err(Error::Invalid("файл больше 1 ГБ".into()));
    }
    let name = src.file_name().and_then(|n| n.to_str()).unwrap_or("файл");
    let (mut offer, _key) = FileOffer::new(name, stamp.size, mime, [0u8; 32])?;
    let cipher = offer.cipher()?;
    std::fs::create_dir_all(dir)?;
    let part = part_path(dir, &offer.id);
    let result = (|| -> Result<[u8; 32]> {
        let mut input = File::open(src)?;
        let mut out = BufWriter::new(File::create(&part)?);
        let mut h = FileHasher::new();
        let mut buf = vec![0u8; CHUNK_SIZE];
        for i in 0..cipher.total() {
            let len = cipher.plain_len(i);
            input
                .read_exact(&mut buf[..len])
                .map_err(|_| Error::Invalid("файл изменился во время сохранения".into()))?;
            h.update(&buf[..len]);
            out.write_all(&cipher.seal(i, &buf[..len])?)?;
        }
        let file = out.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        if FileStamp::of(src)? != stamp {
            return Err(Error::Invalid("файл изменился во время сохранения".into()));
        }
        Ok(h.finish())
    })();
    match result {
        Ok(sha) => {
            offer.sha256 = b64(sha);
            std::fs::rename(&part, path(dir, &offer.id))?;
            Ok(offer)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Куски из хранилища как есть — своему устройству.
pub struct SealedReader {
    file: File,
    cipher: ChunkCipher,
    next: u64,
}

impl SealedReader {
    pub fn open(dir: &Path, offer: &FileOffer, from: u64) -> Result<Self> {
        let cipher = offer.cipher()?;
        if from > cipher.total() {
            return Err(Error::Invalid("номер куска за концом файла".into()));
        }
        let mut file = File::open(path(dir, &offer.id))
            .map_err(|_| Error::Invalid("копии файла на этом устройстве нет".into()))?;
        if file.metadata()?.len() != sealed_size(offer) {
            return Err(Error::Invalid("копия файла на этом устройстве повреждена".into()));
        }
        file.seek(SeekFrom::Start(from * (CHUNK_SIZE + TAG_SIZE) as u64))?;
        Ok(Self { file, cipher, next: from })
    }
}

impl ChunkSource for SealedReader {
    fn next_chunk(&mut self) -> Result<Option<(u64, Vec<u8>)>> {
        if self.next >= self.cipher.total() {
            return Ok(None);
        }
        let mut sealed = vec![0u8; self.cipher.plain_len(self.next) + TAG_SIZE];
        self.file
            .read_exact(&mut sealed)
            .map_err(|_| Error::Invalid("копия файла на этом устройстве повреждена".into()))?;
        let i = self.next;
        self.next += 1;
        Ok(Some((i, sealed)))
    }
}

/// Расшифровать копию в папку `to` под именем файла (с номером, если имя занято). Каждый кусок и
/// SHA-256 всего файла проверяются; не сошлось — ничего не остаётся.
pub fn export(dir: &Path, offer: &FileOffer, to: &Path) -> Result<PathBuf> {
    let mut r = SealedReader::open(dir, offer, 0)?;
    std::fs::create_dir_all(to)?;
    let target = unique_target(to, &sanitize_name(&offer.name));
    let tmp = to.join(format!(".{}.netlyro.export", offer.id));
    let result = (|| -> Result<()> {
        let mut out = BufWriter::new(File::create(&tmp)?);
        let mut h = FileHasher::new();
        while let Some((i, sealed)) = r.next_chunk()? {
            let plain = zeroize::Zeroizing::new(r.cipher.open(i, &sealed)?);
            h.update(&plain);
            out.write_all(&plain)?;
        }
        out.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        if h.finish() != b64_decode_array::<32>(&offer.sha256)? {
            return Err(Error::Decrypt("копия файла повреждена — контрольная сумма не совпала".into()));
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            std::fs::rename(&tmp, &target)?;
            Ok(target)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}
