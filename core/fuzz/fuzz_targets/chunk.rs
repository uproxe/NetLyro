//! Кусок файла от собеседника: произвольный размер файла, номер и шифротекст не должны приводить
//! к панике (переполнения при подсчёте длины куска и т. п.).
#![no_main]

use libfuzzer_sys::fuzz_target;
use netlyro_core::{files::ChunkCipher, p2p};

fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let size = u64::from_le_bytes(data[..8].try_into().expect("8 байт"));
    let c = ChunkCipher::new(&[7u8; 32], "file", size);
    let _ = c.total();
    if let Ok((index, sealed)) = p2p::decode_chunk_frame(&data[8..]) {
        let _ = c.open(index, sealed);
        if index < c.total() {
            let _ = c.plain_len(index);
        }
    }
});
