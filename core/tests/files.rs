//! Шифрование файлов по кускам.

use netlyro_core::files::{CHUNK_SIZE, ChunkCipher, FileHasher, FileOffer, FileReceiver, sanitize_name, total_chunks};
use netlyro_core::util::random_id;

fn data(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

fn offer_for(content: &[u8]) -> FileOffer {
    let mut h = FileHasher::new();
    h.update(content);
    FileOffer::new("отчёт.pdf", content.len() as u64, "application/pdf", h.finish()).unwrap().0
}

fn send_all(offer: &FileOffer, content: &[u8]) -> Vec<Vec<u8>> {
    let c = offer.cipher().unwrap();
    let chunks: Vec<&[u8]> = if content.is_empty() { vec![&[][..]] } else { content.chunks(CHUNK_SIZE).collect() };
    chunks.iter().enumerate().map(|(i, p)| c.seal(i as u64, p).unwrap()).collect()
}

#[test]
fn передача_разных_размеров() {
    for n in [0, 1, CHUNK_SIZE - 1, CHUNK_SIZE, CHUNK_SIZE + 1, 5 * CHUNK_SIZE, 300_001] {
        let content = data(n);
        let offer = offer_for(&content);
        assert_eq!(offer.chunks, total_chunks(n as u64));
        let sealed = send_all(&offer, &content);
        let mut r = FileReceiver::new(&offer).unwrap();
        let mut got = Vec::new();
        for (i, s) in sealed.iter().enumerate() {
            got.extend(r.push(i as u64, s).unwrap());
        }
        assert!(r.is_complete());
        r.finish().unwrap();
        assert_eq!(got, content, "размер {n}");
    }
}

#[test]
fn подмена_перестановка_обрезка() {
    let content = data(4 * CHUNK_SIZE + 10);
    let offer = offer_for(&content);
    let sealed = send_all(&offer, &content);

    // Подмена байта.
    let mut bad = sealed[1].clone();
    bad[5] ^= 1;
    let mut r = FileReceiver::new(&offer).unwrap();
    r.push(0, &sealed[0]).unwrap();
    assert!(r.push(1, &bad).is_err());

    // Перестановка: кусок 2 под номером 1.
    let c = offer.cipher().unwrap();
    assert!(c.open(1, &sealed[2]).is_err());
    // Получатель принимает только следующий по порядку.
    let mut r = FileReceiver::new(&offer).unwrap();
    assert!(r.push(1, &sealed[1]).is_err());

    // Обрезка: последний кусок не пришёл.
    let mut r = FileReceiver::new(&offer).unwrap();
    for (i, s) in sealed.iter().enumerate().take(sealed.len() - 1) {
        r.push(i as u64, s).unwrap();
    }
    assert!(!r.is_complete());
    assert!(r.finish().is_err());

    // Кусок от другого файла с тем же ключом не подходит (идентификатор файла в AAD).
    let key = netlyro_core::util::b64_decode_array::<32>(&offer.key).unwrap();
    let other = ChunkCipher::new(&key, &random_id(16), content.len() as u64);
    let foreign = other.seal(0, &content[..CHUNK_SIZE]).unwrap();
    assert!(c.open(0, &foreign).is_err());

    // Неверная контрольная сумма в предложении.
    let mut wrong = offer.clone();
    wrong.sha256 = netlyro_core::util::b64([0u8; 32]);
    let mut r = FileReceiver::new(&wrong).unwrap();
    for (i, s) in sealed.iter().enumerate() {
        r.push(i as u64, s).unwrap();
    }
    assert!(r.finish().is_err());
}

#[test]
fn ограничения_предложения() {
    let h = [0u8; 32];
    assert!(FileOffer::new("big", (1 << 30) + 1, "x", h).is_err());
    let (mut o, _) = FileOffer::new("a", 100, "x", h).unwrap();
    o.chunks = 5;
    assert!(o.cipher().is_err(), "число кусков не сходится с размером");
}

#[test]
fn имя_файла_без_путей() {
    assert_eq!(sanitize_name("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_name("C:\\Windows\\evil.exe"), "evil.exe");
    assert_eq!(sanitize_name(".bashrc"), "bashrc");
    assert_eq!(sanitize_name("a\u{0}b:c?.txt"), "abc.txt");
    assert_eq!(sanitize_name("  "), "файл");
    assert_eq!(sanitize_name("Фото 2026.jpg"), "Фото 2026.jpg");
}

/// Передача 1 ГБ потоком: память не растёт с размером файла.
/// Запуск: `cargo test --release --test files -- --ignored`.
#[test]
#[ignore]
fn один_гигабайт_потоком() {
    let size: u64 = 1 << 30;
    let mut h = FileHasher::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    let total = total_chunks(size);
    for i in 0..total {
        fill(&mut buf, i);
        h.update(&buf);
    }
    let (offer, _) = FileOffer::new("big.bin", size, "application/octet-stream", h.finish()).unwrap();
    let c = offer.cipher().unwrap();
    let mut r = FileReceiver::new(&offer).unwrap();
    let start = std::time::Instant::now();
    for i in 0..total {
        fill(&mut buf, i);
        let s = c.seal(i, &buf).unwrap();
        let p = r.push(i, &s).unwrap();
        assert_eq!(p.len(), CHUNK_SIZE);
    }
    r.finish().unwrap();
    let secs = start.elapsed().as_secs_f64();
    eprintln!("1 ГиБ: шифрование + расшифровка за {secs:.1} с ({:.0} МБ/с)", 1024.0 / secs);
    if let Some(kb) = peak_rss_kb() {
        eprintln!("пик памяти процесса: {} МБ", kb / 1024);
        assert!(kb < 64 * 1024, "память не должна зависеть от размера файла: {kb} КБ");
    }
}

fn fill(buf: &mut [u8], i: u64) {
    let b = i.to_le_bytes();
    for (j, x) in buf.iter_mut().enumerate() {
        *x = b[j % 8] ^ (j as u8);
    }
}

fn peak_rss_kb() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/status").ok()?;
    s.lines().find(|l| l.starts_with("VmHWM:"))?.split_whitespace().nth(1)?.parse().ok()
}
