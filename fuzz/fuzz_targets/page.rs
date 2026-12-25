//! Any bytes as a B-tree, overflow and freelist page. The first byte says
//! whether it is page 1.
//!
//! An input reaches this if it is a page of a tree with a cell that can be read, or one of the freelist.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Cell, Page, PageNumber, Payload, Record, Trunk, overflow};
use otf_sqldb_fuzz::count;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let Some((first, bytes)) = bytes.split_first() else {
        return false;
    };
    let number = PageNumber::MIN.saturating_add(u32::from(*first != 0));
    let mut reached = false;
    if let Ok(page) = Page::parse(number, bytes) {
        let whole = page.check().is_ok();
        for index in 0..page.len() {
            let cell = page.cell(index);
            // Once checked, a page has no bad cell.
            assert!(cell.is_ok() || !whole);
            reached |= cell.is_ok();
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
        reached |= trunk.leaves().count() > 0;
    }
    let _ = overflow(bytes);
    reached
}

fn record(payload: Payload<'_>) {
    let size = payload.size as usize;
    assert_eq!(payload.overflow.is_none(), payload.local.len() == size);
    assert!(payload.local.len() <= size);
    if let Ok(record) = Record::parse(payload.local) {
        let _ = record.values().count();
    }
}
