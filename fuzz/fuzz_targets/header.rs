//! What a header claims must hold for whoever relies on it.
//!
//! An input reaches this if a header is accepted.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target, fuzzer_mutate};
use otf_sqldb_format::{Header, lock_byte_page};
use otf_sqldb_fuzz::count;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fuzz_mutator!(|data: &mut [u8], size: usize, most: usize, seed: u32| {
    let before = data[..size].to_vec();
    let mut size = fuzzer_mutate(data, size, most);
    // Mostly whole and with the bytes that never differ, or little else would be looked
    // at. Half of these keep the page size and the versions too.
    if seed % 8 > 0 && before.len() >= 100 && most >= 100 {
        if size < 100 {
            data[size..100].copy_from_slice(&before[size..100]);
            size = 100;
        }
        data[..16].copy_from_slice(b"SQLite format 3\0");
        data[21..24].copy_from_slice(&[64, 32, 32]);
        if seed % 2 == 0 {
            data[16..20].copy_from_slice(&before[16..20]);
        }
    }
    size
});

fn run(bytes: &[u8]) -> bool {
    let Ok(header) = Header::parse(bytes) else {
        return false;
    };
    assert!(header.page_size.is_power_of_two());
    assert!((512..=65536).contains(&header.page_size));
    assert!((480..=header.page_size).contains(&header.usable()));
    assert!(lock_byte_page(header.page_size).is_some());
    let _ = header.read_only();
    true
}
