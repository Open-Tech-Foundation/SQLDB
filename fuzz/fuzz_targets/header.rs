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
    // at. Three in four have a page size, versions and an encoding that exist.
    if seed % 8 > 0 && before.len() >= 100 && most >= 100 {
        if size < 100 {
            data[size..100].copy_from_slice(&before[size..100]);
            size = 100;
        }
        data[..16].copy_from_slice(b"SQLite format 3\0");
        data[21..24].copy_from_slice(&[64, 32, 32]);
        // A wrong one of these would be handed on to all that is made of this one.
        let pick = |shift: u32, of: u32| (seed >> shift) % of;
        if pick(3, 4) > 0 {
            let page = [2, 4, 8, 16, 32, 64, 128, 0][pick(5, 8) as usize];
            data[16..18].copy_from_slice(&[page, u8::from(page == 0)]);
            data[18] = 1 + pick(8, 2) as u8;
            data[19] = 1 + pick(9, 2) as u8;
            data[44..48].copy_from_slice(&(1 + pick(10, 4)).to_be_bytes());
            data[56..60].copy_from_slice(&(1 + pick(12, 3)).to_be_bytes());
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
