//! Any bytes as a B-tree, overflow and freelist page. The first byte says
//! whether it is page 1.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_format::{Cell, Page, PageNumber, Payload, Record, Trunk, overflow};

fuzz_target!(|bytes: &[u8]| {
    let Some((first, bytes)) = bytes.split_first() else {
        return;
    };
    let number = PageNumber::MIN.saturating_add(u32::from(*first != 0));
    if let Ok(page) = Page::parse(number, bytes) {
        let whole = page.check().is_ok();
        for index in 0..page.len() {
            let cell = page.cell(index);
            // Once checked, a page has no bad cell.
            assert!(cell.is_ok() || !whole);
            match cell {
                Ok(
                    Cell::TableLeaf { payload, .. }
                    | Cell::IndexInterior { payload, .. }
                    | Cell::IndexLeaf { payload },
                ) => record(payload),
                _ => {}
            }
        }
        assert!(page.cell(page.len()).is_err());
    }
    if let Ok(trunk) = Trunk::parse(bytes) {
        assert!(trunk.leaves().count() * 4 + 8 <= bytes.len());
    }
    let _ = overflow(bytes);
});

fn record(payload: Payload<'_>) {
    let size = payload.size as usize;
    assert_eq!(payload.overflow.is_none(), payload.local.len() == size);
    assert!(payload.local.len() <= size);
    if let Ok(record) = Record::parse(payload.local) {
        let _ = record.values().count();
    }
}
