//! What a header claims must hold for whoever relies on it.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_format::{Header, lock_byte_page};

fuzz_target!(|bytes: &[u8]| {
    if let Ok(header) = Header::parse(bytes) {
        assert!(header.page_size.is_power_of_two());
        assert!((512..=65536).contains(&header.page_size));
        assert!((480..=header.page_size).contains(&header.usable()));
        assert!(lock_byte_page(header.page_size).is_some());
        let _ = header.read_only();
    }
});
