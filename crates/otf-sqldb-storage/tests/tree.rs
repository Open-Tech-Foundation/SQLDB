//! Changing tables and indexes, against a model and our own check.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use otf_sqldb_format::{Collation, Header, KeyPart, PageNumber, Record, Value, write_record};
use otf_sqldb_storage::{
    Changes, Error, Lock, LockMode, MemoryStorage, Reader, Result, Role, Source, Storage,
};

mod common;
use common::*;

const SCHEMA: PageNumber = PageNumber::MIN;

fn schema_row(kind: &str, name: &str, root: PageNumber) -> Vec<u8> {
    write_record(&[
        Value::Text(kind.as_bytes()),
        Value::Text(name.as_bytes()),
        Value::Text(b"t"),
        Value::Integer(root.get().into()),
        Value::Text(b"CREATE"),
    ])
}

/// A database with a table at page 2 and an index at page 3, both empty.
/// `reserved` bytes of each page are not to be used.
fn empty(reserved: u8) -> MemoryStorage {
    let file = storage(&[rows(&[]), entries(&[])]);
    for page in 0..3_u8 {
        let start = if page == 0 { 100 } else { 0 };
        let content = u16::try_from(SIZE).unwrap() - u16::from(reserved);
        let at = u64::from(page) * SIZE as u64 + start + 5;
        file.write(Role::Database, at, &content.to_be_bytes())
            .unwrap();
    }
    file.write(Role::Database, 20, &[reserved]).unwrap();
    change(&file, |changes| {
        changes.put_row(SCHEMA, 1, &schema_row("table", "t", number(2)))?;
        changes.put_row(SCHEMA, 2, &schema_row("index", "i", number(3)))
    });
    file
}

/// One transaction. Its result must be sound.
fn change<T>(
    file: &MemoryStorage,
    act: impl FnOnce(&mut Changes<MemoryStorage>) -> Result<T>,
) -> T {
    let reader = Reader::open(file.another()).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    let result = act(&mut changes).unwrap();
    changes.seal().unwrap();
    for (number, bytes) in changes.changed() {
        let at = u64::from(number.get() - 1) * SIZE as u64;
        file.write(Role::Database, at, bytes).unwrap();
    }
    let after = Reader::open(file.another()).unwrap().unwrap();
    assert_eq!(after.pages(), changes.pages());
    assert_eq!(after.check(9).unwrap(), []);
    result
}

fn header(file: &MemoryStorage) -> Header {
    let mut bytes = [0; 100];
    file.read(Role::Database, 0, &mut bytes).unwrap();
    Header::parse(&bytes).unwrap()
}

fn key(record: &[u8]) -> Vec<KeyPart<'_>> {
    let values = Record::parse(record).unwrap().values();
    values
        .map(|value| KeyPart {
            value: value.unwrap(),
            collation: Collation::Binary,
            descending: false,
        })
        .collect()
}

type Rows = Vec<(i64, Vec<u8>)>;

fn table_rows<S: Source>(source: &S, root: PageNumber) -> Rows {
    let mut cursor = otf_sqldb_storage::Cursor::on_table(source, root);
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        let record = cursor.record().unwrap().unwrap().into_owned();
        found.push((cursor.rowid().unwrap().unwrap(), record));
        on = cursor.forward().unwrap();
    }
    found
}

fn index_entries<S: Source>(source: &S, root: PageNumber) -> Vec<Vec<u8>> {
    let mut cursor = otf_sqldb_storage::Cursor::on_index(source, root);
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        found.push(cursor.record().unwrap().unwrap().into_owned());
        on = cursor.forward().unwrap();
    }
    found
}

struct Random(u32);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (self.0 >> 12) as usize % limit
    }

    /// Mostly small, now and then over several pages.
    fn size(&mut self) -> usize {
        match self.below(8) {
            0 => self.below(2000),
            1 | 2 => self.below(500),
            _ => self.below(40),
        }
    }
}

fn blob(size: usize) -> Vec<u8> {
    write_record(&[Value::Blob(&vec![0xab; size])])
}

/// An index entry that sorts by `n`, whatever its size.
fn entry(n: i64, size: usize) -> Vec<u8> {
    write_record(&[Value::Integer(n), Value::Blob(&vec![0xcd; size])])
}

#[test]
fn against_a_model() {
    for seed in 1..=12_u32 {
        let mut random = Random(seed);
        let file = empty(if seed % 3 == 0 { 32 } else { 0 });
        let (mut rows, mut entries) = (BTreeMap::new(), BTreeMap::new());
        for round in 0..24 {
            // Grows, then shrinks to nothing.
            let removing = if round < 12 { 25 } else { 85 };
            change(&file, |changes| {
                for _ in 0..80 {
                    let n = i64::try_from(random.below(400)).unwrap() - 200;
                    if random.below(100) < removing {
                        // One that is there, if any is above.
                        let n = rows.range(n..).next().map_or(n, |(n, _)| *n);
                        let there = rows.remove(&n).is_some();
                        assert_eq!(changes.remove_row(number(2), n)?, there);
                        let there = entries.remove(&n);
                        let of = there.clone().unwrap_or_else(|| entry(n, 0));
                        let found = changes.remove_entry(number(3), &key(&of)[..1])?;
                        assert_eq!(found, there.is_some());
                    } else {
                        let record = blob(random.size());
                        let there = rows.insert(n, record.clone()).is_some();
                        assert_eq!(changes.put_row(number(2), n, &record)?, there);
                        let record = entry(n, random.size());
                        let there = entries.insert(n, record.clone()).is_some();
                        let found = changes.put_entry(number(3), &key(&record)[..1], &record)?;
                        assert_eq!(found, there);
                    }
                }
                // Seen by the transaction itself, before it ends.
                let expected: Rows = rows.clone().into_iter().collect();
                assert_eq!(table_rows(changes, number(2)), expected);
                Ok(())
            });
            let reader = Reader::open(file.another()).unwrap().unwrap();
            let expected: Rows = rows.clone().into_iter().collect();
            assert_eq!(table_rows(&reader, number(2)), expected);
            let expected: Vec<_> = entries.values().cloned().collect();
            assert_eq!(index_entries(&reader, number(3)), expected);
        }
        change(&file, |changes| {
            for n in rows.keys() {
                assert!(changes.remove_row(number(2), *n)?);
            }
            for record in entries.values() {
                assert!(changes.remove_entry(number(3), &key(record))?);
            }
            Ok(())
        });
        // Only the schema and the two roots are left.
        let header = header(&file);
        assert_eq!(header.free_pages, header.pages.unwrap() - 3);
    }
}

#[test]
fn records_of_every_size() {
    let file = empty(0);
    let sizes = (0..1100).chain([5000, 100_000]);
    change(&file, |changes| {
        for (n, size) in (0..).zip(sizes.clone()) {
            changes.put_row(number(2), n, &blob(size))?;
            let record = entry(-n, size);
            changes.put_entry(number(3), &key(&record), &record)?;
        }
        Ok(())
    });
    let reader = Reader::open(file.another()).unwrap().unwrap();
    let expected: Rows = (0..).zip(sizes.clone().map(blob)).collect();
    assert_eq!(table_rows(&reader, number(2)), expected);
    let numbered = (0..).zip(sizes).map(|(n, size)| entry(-n, size));
    let mut expected: Vec<_> = numbered.collect();
    expected.reverse();
    assert_eq!(index_entries(&reader, number(3)), expected);
}

/// The part of the bytes in a tree's pages that is in use.
fn filled(file: &MemoryStorage, payload: usize) -> f64 {
    let header = header(file);
    let pages = header.pages.unwrap() - header.free_pages - 3;
    payload as f64 / (f64::from(pages) * SIZE as f64)
}

#[test]
fn how_full_pages_are() {
    let count = 4000_i64;
    let record = blob(40);
    let size = |record: &[u8]| (record.len() + 5) * 4000;

    let file = empty(0);
    change(&file, |changes| {
        (0..count).try_for_each(|n| changes.put_row(number(2), n, &record).map(drop))
    });
    assert!(filled(&file, size(&record)) > 0.9);

    let file = empty(0);
    change(&file, |changes| {
        (0..count).try_for_each(|n| {
            let record = entry(1000 + n, 40);
            changes
                .put_entry(number(3), &key(&record), &record)
                .map(drop)
        })
    });
    // A split sends one entry up and one to the new page, so 9 of 10 stay.
    assert!(filled(&file, size(&entry(1000, 40))) > 0.85);

    // In no order.
    let file = empty(0);
    change(&file, |changes| {
        (0..count).try_for_each(|n| {
            let n = n * 2689 % count;
            changes.put_row(number(2), n, &record).map(drop)
        })
    });
    assert!(filled(&file, size(&record)) > 0.7);

    // Those that are left after most are removed share pages.
    change(&file, |changes| {
        (0..count)
            .filter(|n| n % 10 != 0)
            .try_for_each(|n| changes.remove_row(number(2), n).map(drop))
    });
    assert!(filled(&file, size(&record) / 10) > 0.35);
}

#[test]
fn a_schema_over_many_pages() {
    let file = empty(0);
    let names: Vec<_> = (3..200).map(|n| format!("table_{n}")).collect();
    let mut roots = Vec::new();
    change(&file, |changes| {
        for (n, name) in (3..).zip(&names) {
            let root = changes.create_table()?;
            changes.put_row(SCHEMA, n, &schema_row("table", name, root))?;
            changes.put_row(root, 7, &blob(600))?;
            roots.push(root);
        }
        Ok(())
    });
    assert_eq!(header(&file).free_pages, 0);
    // One at a time, as page 1 can be left with a single child.
    for (n, root) in (3..).zip(&roots) {
        change(&file, |changes| {
            assert!(changes.remove_row(SCHEMA, n)?);
            changes.drop_tree(*root)
        });
    }
    let header = header(&file);
    assert_eq!(header.free_pages, header.pages.unwrap() - 3);
    let reader = Reader::open(file.another()).unwrap().unwrap();
    assert_eq!(table_rows(&reader, SCHEMA).len(), 2);
}

#[test]
fn free_pages_are_used_again() {
    let file = empty(0);
    let fill = |changes: &mut Changes<MemoryStorage>| {
        for n in 0..300 {
            changes.put_row(number(2), n, &blob(700))?;
            let record = entry(n, 700);
            changes.put_entry(number(3), &key(&record), &record)?;
        }
        Ok(())
    };
    change(&file, fill);
    let pages = header(&file).pages;
    for _ in 0..3 {
        change(&file, |changes| {
            assert_eq!(changes.clear(number(2))?, 300);
            assert_eq!(changes.clear(number(3))?, 300);
            Ok(())
        });
        let reader = Reader::open(file.another()).unwrap().unwrap();
        assert_eq!(table_rows(&reader, number(2)), []);
        assert!(index_entries(&reader, number(3)).is_empty());
        let now = header(&file);
        assert_eq!((now.pages, now.free_pages), (pages, pages.unwrap() - 3));
        change(&file, fill);
        assert_eq!((header(&file).pages, header(&file).free_pages), (pages, 0));
    }
}

#[test]
fn pages_that_only_became_free_are_not_written() {
    let file = empty(0);
    change(&file, |changes| {
        (0..300).try_for_each(|n| changes.put_row(number(2), n, &blob(400)).map(drop))
    });
    let reader = Reader::open(file.another()).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    for n in 0..300 {
        changes.put_row(number(2), n, &blob(401)).unwrap();
    }
    changes.clear(number(2)).unwrap();
    changes.seal().unwrap();
    // The header, the root and trunks of 120 pages each.
    assert!(changes.changed().len() <= 6);
}

#[test]
fn nothing_changed_is_nothing_to_write() {
    let file = empty(0);
    let before = header(&file);
    let reader = Reader::open(file.another()).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    assert!(!changes.remove_row(number(2), 5).unwrap());
    assert!(!changes.remove_entry(number(3), &key(&entry(5, 1))).unwrap());
    changes.seal().unwrap();
    assert_eq!(changes.changed().len(), 0);
    change(&file, |changes| changes.put_row(number(2), 1, &blob(1)));
    let after = header(&file);
    assert_eq!(after.change_counter, before.change_counter + 1);
}

#[test]
fn what_is_refused() {
    let file = empty(0);
    let reader = Reader::open(file.another()).unwrap().unwrap();
    let mut changes = reader.changes().unwrap();
    let large = vec![0; 1 << 31];
    let result = changes.put_row(number(2), 1, &large);
    assert!(matches!(result, Err(Error::TooLarge)));
    assert!(changes.drop_tree(SCHEMA).is_err());
    // The wrong kind of tree, or none.
    assert!(changes.put_row(number(3), 1, &blob(1)).is_err());
    assert!(
        changes
            .put_entry(number(2), &key(&entry(1, 1)), &entry(1, 1))
            .is_err()
    );
    assert!(changes.clear(number(9)).is_err());
    // None of these left anything half done.
    assert!(!changes.put_row(number(2), 1, &blob(1)).unwrap());
}

/// Fails to read after so many pages.
struct Failing {
    inner: MemoryStorage,
    left: AtomicU64,
}

impl Storage for &Failing {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        let left = self.left.load(Ordering::Relaxed);
        let left = left.checked_sub(1);
        let left = left.ok_or_else(|| Error::from(std::io::Error::other("planned")))?;
        self.left.store(left, Ordering::Relaxed);
        self.inner.read(file, at, into)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        self.inner.size(file)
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

/// After any failed read, a transaction either is as it was or refuses to go on.
#[test]
fn a_failure_at_every_read() {
    let file = empty(0);
    change(&file, |changes| {
        for n in 0..400 {
            changes.put_row(number(2), n, &blob(100))?;
        }
        // Some free pages, so that taking one has to read.
        (0..40).try_for_each(|n| changes.remove_row(number(2), n).map(drop))
    });
    let (mut before, mut broken) = (0, 0);
    for reads in 0.. {
        let failing = Failing {
            inner: file.another(),
            left: AtomicU64::new(reads),
        };
        let Ok(reader) = Reader::with_cache(&failing, 0) else {
            continue;
        };
        let reader = reader.unwrap();
        let mut changes = reader.changes().unwrap();
        let mut all = || -> Result<()> {
            changes.remove_row(number(2), 200)?;
            changes.put_row(number(2), 210, &blob(3000))?;
            changes.put_row(number(2), 220, &blob(0))?;
            changes.clear(number(2)).map(drop)
        };
        let result = all();
        failing.left.store(1000, Ordering::Relaxed);
        match result {
            Ok(()) => break,
            Err(error) => assert!(matches!(error, Error::Io(_)), "{error}"),
        }
        match changes.put_row(number(2), 5, &blob(5)) {
            Ok(_) => {
                changes.seal().unwrap();
                before += 1;
            }
            Err(error) => {
                assert!(matches!(error, Error::Broken));
                assert!(matches!(changes.seal(), Err(Error::Broken)));
                assert!(matches!(changes.clear(number(3)), Err(Error::Broken)));
                broken += 1;
            }
        }
    }
    assert!(before > 5 && broken > 0, "{before} {broken}");
}

#[test]
fn damaged_chains_and_freelists() {
    let file = empty(0);
    change(&file, |changes| changes.put_row(number(2), 1, &blob(1500)));
    // Its chain is 4, 5: to an end too early, too late, a loop, and page 1.
    for (page, link) in [(4, 0), (5, 3), (5, 4), (4, 4), (4, 1), (4, 99)] {
        let copy = MemoryStorage::new();
        let mut bytes = vec![0; 5 * SIZE + 500];
        let size = file.read(Role::Database, 0, &mut bytes).unwrap();
        bytes.truncate(size);
        let at = (page - 1) * SIZE;
        bytes[at..at + 4].copy_from_slice(&u32::to_be_bytes(link));
        copy.write(Role::Database, 0, &bytes).unwrap();
        let reader = Reader::open(copy).unwrap().unwrap();
        let mut changes = reader.changes().unwrap();
        assert!(changes.remove_row(number(2), 1).is_err(), "{page} {link}");
        assert!(changes.put_row(number(2), 1, &blob(1)).is_err());
        assert!(changes.clear(number(2)).is_err());
        assert_eq!(changes.changed().len(), 0);
        changes.put_row(number(2), 2, &blob(1)).unwrap();
    }
    // A freelist that lists page 1, or is longer than it says.
    for (at, value) in [(3 * SIZE + 8, 1), (36, 0)] {
        let file = empty(0);
        change(&file, |changes| changes.put_row(number(2), 1, &blob(1500)));
        change(&file, |changes| {
            // The one row there is.
            assert_eq!(changes.clear(number(2))?, 1);
            Ok(())
        });
        assert_eq!(header(&file).first_trunk, 4);
        file.write(Role::Database, at as u64, &u32::to_be_bytes(value))
            .unwrap();
        let reader = Reader::open(file).unwrap().unwrap();
        let mut changes = reader.changes().unwrap();
        assert!(changes.put_row(number(2), 1, &blob(1500)).is_err());
        assert!(matches!(changes.seal(), Err(Error::Broken)));
    }
}
