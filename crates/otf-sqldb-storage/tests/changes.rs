//! What a transaction changes in memory, and what it remembers of what it read.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use otf_sqldb_format::ReadOnly;
use otf_sqldb_storage::{
    Error, Lock, LockMode, MemoryStorage, Reader, Result, Role, Source, Storage,
};

mod common;
use common::*;

/// Counts the pages read, and can claim to be a larger file than it is.
struct Watched {
    inner: MemoryStorage,
    reads: AtomicU64,
    size: Option<u64>,
}

impl Watched {
    fn new(inner: MemoryStorage) -> Self {
        Self {
            inner,
            reads: AtomicU64::new(0),
            size: None,
        }
    }
}

impl Storage for &Watched {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        if file == Role::Database && into.len() >= SIZE {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.read(file, at, into)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        match self.size {
            Some(size) if file == Role::Database => Ok(Some(size)),
            _ => self.inner.size(file),
        }
    }
    fn write(&self, _: Role, _: u64, _: &[u8]) -> Result<()> {
        Err(Error::Unsupported("writing in this test"))
    }
    fn sync(&self, _: Role) -> Result<()> {
        Err(Error::Unsupported("writing in this test"))
    }
    fn truncate(&self, _: Role, _: u64) -> Result<()> {
        Err(Error::Unsupported("writing in this test"))
    }
    fn remove(&self, _: Role) -> Result<()> {
        Err(Error::Unsupported("writing in this test"))
    }
    fn lock(&self, _: Lock, _: LockMode) -> Result<bool> {
        Ok(true)
    }
}

/// A table on pages 2 to 4.
fn table() -> MemoryStorage {
    storage(&[tables(&[(3, 6)], 4), rows(&[1, 4]), rows(&[8, 9])])
}

fn numbers<S: Source>(source: &S) -> Vec<i64> {
    let mut cursor = otf_sqldb_storage::Cursor::on_table(source, number(2));
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        found.push(cursor.rowid().unwrap().unwrap());
        on = cursor.forward().unwrap();
    }
    found
}

#[test]
fn only_the_transaction_sees_its_changes() {
    let watched = Watched::new(table());
    let reader = Reader::open(&watched).unwrap().unwrap();
    let before = reader.page(number(4)).unwrap();
    let mut changes = reader.changes().unwrap();
    changes
        .change(number(4))
        .unwrap()
        .copy_from_slice(&rows(&[7, 8, 9]));
    assert_eq!(numbers(&changes), [1, 4, 7, 8, 9]);
    assert_eq!(numbers(&reader), [1, 4, 8, 9]);
    assert_eq!(before[..], rows(&[8, 9])[..]);
    // Someone who still holds a changed page keeps it as it was.
    let held = changes.page(number(4)).unwrap();
    changes.change(number(4)).unwrap()[0] = 0;
    assert_eq!(held[..], rows(&[7, 8, 9])[..]);
    // Damage done to a page that was checked before is found.
    let mut cursor = changes.table(number(2));
    assert!(cursor.last().is_err());
    drop(changes);
    assert_eq!(numbers(&reader.changes().unwrap()), [1, 4, 8, 9]);
}

#[test]
fn what_was_read() {
    let file = table();
    let reader = Reader::open(file).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    assert_eq!(changes.read(), []);
    changes.table(number(2)).first().unwrap();
    assert_eq!(changes.read(), [number(2), number(3)]);
    // Neither a new page nor one whose content does not matter.
    let added = changes.add().unwrap();
    changes.renew(number(4)).unwrap();
    changes.page(added).unwrap();
    changes.change(number(4)).unwrap();
    assert_eq!(changes.read(), [number(2), number(3)]);
    // To change a page is to have seen it. That one is absent was seen too.
    changes.change(number(1)).unwrap();
    assert!(changes.page(number(9)).is_err());
    assert_eq!(changes.read(), [1, 2, 3, 9].map(number));
    let changed: Vec<_> = changes.changed().map(|(number, _)| number).collect();
    assert_eq!(changed, [1, 4, 5].map(number));
}

#[test]
fn new_pages() {
    let file = table();
    // Reserved bytes: 4 at the end of every page.
    file.write(Role::Database, 20, &[4]).unwrap();
    file.write(Role::Database, 2 * SIZE as u64 - 4, &[1, 2, 3, 4])
        .unwrap();
    let reader = Reader::open(file).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    assert_eq!(changes.add().unwrap(), number(5));
    assert_eq!(changes.add().unwrap(), number(6));
    assert_eq!((changes.pages(), reader.pages()), (6, 4));
    assert_eq!(changes.page(number(6)).unwrap()[..], [0; SIZE - 4]);
    for impossible in [7, 1000] {
        assert!(changes.change(number(impossible)).is_err());
        assert!(changes.renew(number(impossible)).is_err());
    }
    // What is reserved is kept, and cannot be reached by a change.
    let bytes = changes.change(number(2)).unwrap();
    assert_eq!(bytes.len(), SIZE - 4);
    bytes.fill(9);
    changes.renew(number(3)).unwrap().fill(8);
    let changed: BTreeMap<_, _> = changes.changed().collect();
    assert_eq!(changed[&number(2)][SIZE - 5..], [9, 1, 2, 3, 4]);
    assert_eq!(changed[&number(3)][SIZE - 5..], [8, 0, 0, 0, 0]);
    assert_eq!(changed.len(), 4);
}

/// A file of this many pages of 65536 bytes, of which only the first is there.
fn huge(pages: u32) -> Watched {
    let file = MemoryStorage::new();
    let mut first = vec![0; 65536];
    storage(&[]).read(Role::Database, 0, &mut first).unwrap();
    first[16..18].copy_from_slice(&[0, 1]);
    first[28..32].copy_from_slice(&pages.to_be_bytes());
    file.write(Role::Database, 0, &first).unwrap();
    let mut watched = Watched::new(file);
    watched.size = Some(u64::from(pages) * 65536);
    watched
}

#[test]
fn the_lock_byte_page_is_skipped() {
    let watched = huge(16383);
    let reader = Reader::open(&watched).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    let added: Vec<_> = (0..3).map(|_| changes.add().unwrap().get()).collect();
    assert_eq!(added, [16384, 16386, 16387]);
    assert!(changes.renew(number(16385)).is_err());
    assert!(changes.change(number(16385)).is_err());
}

#[test]
fn the_largest_database() {
    let watched = huge(u32::MAX - 2);
    let reader = Reader::open(&watched).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    assert_eq!(changes.add().unwrap().get(), u32::MAX - 1);
    assert!(matches!(changes.add(), Err(Error::Full)));
    assert_eq!(changes.pages(), u32::MAX - 1);
}

#[test]
fn files_that_are_only_read() {
    for (at, value, expected) in [
        (18, 3, ReadOnly::WriteVersion),
        (55, 2, ReadOnly::AutoVacuum),
        (47, 1, ReadOnly::SchemaFormat),
    ] {
        let file = table();
        file.write(Role::Database, at, &[value]).unwrap();
        let reader = Reader::open(file).unwrap().unwrap();
        let error = reader.changes().unwrap_err();
        assert!(matches!(error, Error::ReadOnly(why) if why == expected));
        assert!(error.to_string().starts_with("read-only: "), "{error}");
    }
}

#[test]
fn pages_are_read_once() {
    let watched = Watched::new(table());
    let reader = Reader::open(&watched).unwrap().unwrap();
    for _ in 0..5 {
        numbers(&reader);
    }
    assert_eq!(watched.reads.load(Ordering::Relaxed), 3);
    // With room for one page only, the answers are the same.
    let small = Watched::new(table());
    let reader = Reader::with_cache(&small, 0).unwrap().unwrap();
    for _ in 0..5 {
        assert_eq!(numbers(&reader), [1, 4, 8, 9]);
    }
    assert!(small.reads.load(Ordering::Relaxed) > 5);
}

#[test]
fn what_cannot_be_read_is_not_kept() {
    let file = table();
    let reader = Reader::open(file.another()).unwrap().unwrap();
    file.truncate(Role::Database, 3 * SIZE as u64).unwrap();
    assert!(reader.page(number(4)).is_err());
    file.write(Role::Database, 3 * SIZE as u64, &rows(&[8, 9]))
        .unwrap();
    assert!(reader.page(number(4)).is_ok());
}

/// Any order of changes gives what a plain list of pages would.
#[test]
fn against_a_model() {
    for seed in 1..60_u32 {
        let count = 40;
        let pages: Vec<Vec<u8>> = (0..count).map(|n| vec![n; SIZE]).collect();
        let watched = Watched::new(storage(&pages));
        let reader = Reader::with_cache(&watched, SIZE * (seed as usize % 50))
            .unwrap()
            .unwrap();
        let mut first = vec![0; SIZE];
        (&watched).read(Role::Database, 0, &mut first).unwrap();
        let before: Vec<Vec<u8>> = [&[first][..], &pages].concat();
        let (mut model, mut read, mut changed) = (before.clone(), BTreeSet::new(), BTreeSet::new());
        let mut changes = reader.changes().unwrap();
        let mut next = seed;
        for step in 0..400_u32 {
            next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let page = (next >> 16) as usize % model.len();
            let at = number(u32::try_from(page + 1).unwrap());
            let mark = step.to_be_bytes();
            match (next >> 8) % 8 {
                0 => {
                    changes.renew(at).unwrap()[..4].copy_from_slice(&mark);
                    model[page] = [&mark[..], &[0; SIZE - 4]].concat();
                    changed.insert(at);
                }
                1 => {
                    let added = changes.add().unwrap();
                    model.push(vec![0; SIZE]);
                    assert_eq!(added.get() as usize, model.len());
                    changed.insert(added);
                }
                2 | 3 => {
                    if !changed.contains(&at) {
                        read.insert(at);
                    }
                    changes.change(at).unwrap()[8..12].copy_from_slice(&mark);
                    model[page][8..12].copy_from_slice(&mark);
                    changed.insert(at);
                }
                _ => {
                    if !changed.contains(&at) {
                        read.insert(at);
                    }
                    assert_eq!(changes.page(at).unwrap()[..], model[page][..]);
                }
            }
        }
        assert_eq!(changes.read(), read.into_iter().collect::<Vec<_>>());
        let written: Vec<_> = changes.changed().collect();
        assert_eq!(written.len(), changed.len());
        for (at, bytes) in written {
            assert_eq!(bytes, &model[at.get() as usize - 1][..]);
        }
        for (page, bytes) in (1..).zip(&before) {
            assert_eq!(reader.page(number(page)).unwrap()[..], bytes[..]);
        }
    }
}
