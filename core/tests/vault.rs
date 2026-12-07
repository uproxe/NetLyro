//! Хранилище файлов «Избранного»: копия зашифрована, своему устройству уходит как есть, приём с
//! продолжением, расшифровка с проверкой.

use std::io::Write;

use netlyro_core::files::{CHUNK_SIZE, TAG_SIZE};
use netlyro_core::transfer::{ChunkSource, IncomingFile};
use netlyro_core::vault::{self, SealedReader};

fn make_file(dir: &std::path::Path, name: &str, size: usize) -> std::path::PathBuf {
    let p = dir.join(name);
    let data: Vec<u8> = (0..size).map(|i| (i * 13 % 251) as u8).collect();
    std::fs::write(&p, data).unwrap();
    p
}

#[test]
fn копия_зашифрована_и_расшифровывается() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "отчёт.pdf", 5 * CHUNK_SIZE + 77);
    let a = tmp.path().join("a");
    let offer = vault::store(&src, &a, "application/pdf").unwrap();
    assert_eq!(offer.name, "отчёт.pdf");
    assert!(vault::present(&a, &offer));
    let stored = std::fs::read(vault::path(&a, &offer.id)).unwrap();
    assert_eq!(stored.len() as u64, vault::sealed_size(&offer));
    // Открытого текста в копии нет.
    let plain = std::fs::read(&src).unwrap();
    assert!(!stored.windows(64).any(|w| w == &plain[1000..1064]), "копия не зашифрована");
    assert!(!vault::part_path(&a, &offer.id).exists());

    // Расшифровать в загрузки: то же содержимое, имя занято — с номером.
    let out = tmp.path().join("загрузки");
    let p1 = vault::export(&a, &offer, &out).unwrap();
    let p2 = vault::export(&a, &offer, &out).unwrap();
    assert_eq!(p1.file_name().unwrap(), "отчёт.pdf");
    assert_eq!(p2.file_name().unwrap(), "отчёт (2).pdf");
    assert_eq!(std::fs::read(&p1).unwrap(), plain);

    // Испорченная копия не расшифровывается и ничего не оставляет.
    let mut bad = stored.clone();
    bad[CHUNK_SIZE + TAG_SIZE + 5] ^= 1;
    std::fs::write(vault::path(&a, &offer.id), &bad).unwrap();
    let out2 = tmp.path().join("ещё");
    assert!(vault::export(&a, &offer, &out2).is_err());
    assert_eq!(std::fs::read_dir(&out2).map(|d| d.count()).unwrap_or(0), 0);

    assert_eq!(vault::remove(&a, &offer.id), stored.len() as u64);
    assert!(!vault::present(&a, &offer));
}

#[test]
fn своему_устройству_как_есть_с_продолжением() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "видео.mp4", 9 * CHUNK_SIZE + 5);
    let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
    let offer = vault::store(&src, &a, "video/mp4").unwrap();

    // Устройство b: 3 куска, обрыв, хвост недописанного куска в .part.
    let mut inc = IncomingFile::open_sealed(&b, &offer).unwrap();
    let mut r = SealedReader::open(&a, &offer, 0).unwrap();
    for _ in 0..3 {
        let (i, c) = r.next_chunk().unwrap().unwrap();
        assert!(inc.push(i, &c).unwrap());
    }
    drop(inc);
    {
        let mut f = std::fs::OpenOptions::new().append(true).open(vault::part_path(&b, &offer.id)).unwrap();
        f.write_all(&[9; 100]).unwrap();
    }
    let mut inc = IncomingFile::open_sealed(&b, &offer).unwrap();
    assert_eq!(inc.next_index(), 3);
    let mut r = SealedReader::open(&a, &offer, 3).unwrap();
    while let Some((i, c)) = r.next_chunk().unwrap() {
        inc.push(i, &c).unwrap();
    }
    let p = inc.finish().unwrap();
    assert_eq!(p, vault::path(&b, &offer.id));
    // У b — та же зашифрованная копия, побайтно.
    assert_eq!(std::fs::read(&p).unwrap(), std::fs::read(vault::path(&a, &offer.id)).unwrap());
    let out = vault::export(&b, &offer, &tmp.path().join("out")).unwrap();
    assert_eq!(std::fs::read(out).unwrap(), std::fs::read(&src).unwrap());

    // Испорченный кусок в недокачанном: при продолжении он и всё после него отбрасываются.
    let c = tmp.path().join("c");
    let mut inc = IncomingFile::open_sealed(&c, &offer).unwrap();
    let mut r = SealedReader::open(&a, &offer, 0).unwrap();
    for _ in 0..5 {
        let (i, ch) = r.next_chunk().unwrap().unwrap();
        inc.push(i, &ch).unwrap();
    }
    drop(inc);
    let part = vault::part_path(&c, &offer.id);
    let mut bytes = std::fs::read(&part).unwrap();
    bytes[2 * (CHUNK_SIZE + TAG_SIZE) + 10] ^= 0x80;
    std::fs::write(&part, bytes).unwrap();
    let inc = IncomingFile::open_sealed(&c, &offer).unwrap();
    assert_eq!(inc.next_index(), 2);
    assert_eq!(std::fs::metadata(&part).unwrap().len(), 2 * (CHUNK_SIZE + TAG_SIZE) as u64);
    inc.discard();
    assert!(!part.exists());

    // Копии нет — отдавать нечего.
    assert!(SealedReader::open(&c, &offer, 0).is_err());
}

#[test]
fn пустой_файл() {
    let tmp = tempfile::tempdir().unwrap();
    let src = make_file(tmp.path(), "пусто.txt", 0);
    let a = tmp.path().join("a");
    let offer = vault::store(&src, &a, "text/plain").unwrap();
    assert_eq!(vault::sealed_size(&offer), TAG_SIZE as u64);
    let mut inc = IncomingFile::open_sealed(&tmp.path().join("b"), &offer).unwrap();
    let mut r = SealedReader::open(&a, &offer, 0).unwrap();
    while let Some((i, c)) = r.next_chunk().unwrap() {
        inc.push(i, &c).unwrap();
    }
    inc.finish().unwrap();
    let out = vault::export(&a, &offer, &tmp.path().join("out")).unwrap();
    assert_eq!(std::fs::read(out).unwrap().len(), 0);
}
