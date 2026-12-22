//! Cursors on small trees made by hand, most of them damaged in ways that no
//! engine writes. Files that SQLite wrote are read in `referee/tests`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use otf_sqldb_format::{Collation, KeyPart, PageNumber, Value};
use otf_sqldb_storage::{Cursor, Error, MemoryStorage, Reader, Result, Role, Storage};

const SIZE: usize = 512;

fn number(page: u32) -> PageNumber {
    PageNumber::new(page).unwrap()
}

/// A B-tree page with these cells. `right` makes it an interior one.
fn page(flag: u8, cells: &[Vec<u8>], right: Option<u32>) -> Vec<u8> {
    let mut bytes = vec![0; SIZE];
    bytes[0] = flag;
    bytes[3..5].copy_from_slice(&u16::try_from(cells.len()).unwrap().to_be_bytes());
    let mut pointer = 8;
    if let Some(right) = right {
        bytes[8..12].copy_from_slice(&right.to_be_bytes());
        pointer = 12;
    }
    let mut at = SIZE;
    for cell in cells {
        at -= cell.len().max(4);
        bytes[at..at + cell.len()].copy_from_slice(cell);
        bytes[pointer..pointer + 2].copy_from_slice(&u16::try_from(at).unwrap().to_be_bytes());
        pointer += 2;
    }
    bytes[5..7].copy_from_slice(&u16::try_from(at).unwrap().to_be_bytes());
    bytes
}

/// A table leaf whose rows each hold their own number.
fn rows(numbers: &[u8]) -> Vec<u8> {
    let cells: Vec<_> = numbers.iter().map(|n| vec![3, *n, 2, 1, *n]).collect();
    page(13, &cells, None)
}

/// A table page: children with the largest row in each, and the right one.
fn tables(children: &[(u8, u8)], right: u32) -> Vec<u8> {
    let cell = |(child, row): &(u8, u8)| vec![0, 0, 0, *child, *row];
    page(
        5,
        &children.iter().map(cell).collect::<Vec<_>>(),
        Some(right),
    )
}

fn entries(numbers: &[u8]) -> Vec<u8> {
    let cells: Vec<_> = numbers.iter().map(|n| vec![3, 2, 1, *n]).collect();
    page(10, &cells, None)
}

fn indexes(children: &[(u8, u8)], right: u32) -> Vec<u8> {
    let cell = |(child, n): &(u8, u8)| vec![0, 0, 0, *child, 3, 2, 1, *n];
    page(
        2,
        &children.iter().map(cell).collect::<Vec<_>>(),
        Some(right),
    )
}

/// A database of these pages, the first of which is page 2.
fn storage(pages: &[Vec<u8>]) -> MemoryStorage {
    let mut first = vec![0; SIZE];
    first[..16].copy_from_slice(b"SQLite format 3\0");
    first[16..24].copy_from_slice(&[2, 0, 1, 1, 0, 64, 32, 32]);
    first[31] = u8::try_from(pages.len() + 1).unwrap();
    first[47] = 4;
    first[59] = 1;
    first[100] = 13;
    first[105] = 2;
    let storage = MemoryStorage::new();
    let bytes = [&[first], pages].concat().concat();
    storage.write(Role::Database, 0, &bytes).unwrap();
    storage
}

fn open(pages: &[Vec<u8>]) -> Reader<MemoryStorage> {
    Reader::open(storage(pages)).unwrap().unwrap()
}

/// The values from the current entry to the end.
fn rest(cursor: &mut Cursor<'_, MemoryStorage>, forward: bool) -> Result<Vec<u8>> {
    let mut found = Vec::new();
    while let Some(record) = cursor.record()? {
        found.push(*record.last().unwrap());
        assert!(found.len() < 10_000, "a scan without an end");
        if forward {
            cursor.forward()?;
        } else {
            cursor.backward()?;
        }
    }
    Ok(found)
}

fn ascending(cursor: &mut Cursor<'_, MemoryStorage>) -> Result<Vec<u8>> {
    cursor.first()?;
    rest(cursor, true)
}

fn descending(cursor: &mut Cursor<'_, MemoryStorage>) -> Result<Vec<u8>> {
    cursor.last()?;
    rest(cursor, false)
}

#[track_caller]
fn fails<T: std::fmt::Debug>(result: Result<T>, page: u32, why: &str) {
    let error = result.unwrap_err();
    assert!(
        matches!(error, Error::Page(number, _) if number == page),
        "{error}"
    );
    assert!(error.to_string().contains(why), "{error}");
}

fn key(value: i64) -> [KeyPart<'static>; 1] {
    [KeyPart {
        value: Value::Integer(value),
        collation: Collation::Binary,
        descending: false,
    }]
}

#[test]
fn a_table_of_two_levels() {
    // Row 6 was the largest of page 3, and has been deleted since.
    let reader = open(&[tables(&[(3, 6)], 4), rows(&[1, 4]), rows(&[8, 9])]);
    let mut cursor = reader.table(number(2));
    assert!(!cursor.is_on_entry() && !cursor.forward().unwrap() && !cursor.backward().unwrap());
    assert_eq!(ascending(&mut cursor).unwrap(), [1, 4, 8, 9]);
    assert_eq!(descending(&mut cursor).unwrap(), [9, 8, 4, 1]);
    for (row, after) in [
        (0, 1),
        (1, 1),
        (2, 4),
        (4, 4),
        (5, 8),
        (6, 8),
        (7, 8),
        (9, 9),
    ] {
        assert_eq!(cursor.seek_row(row).unwrap(), row == after, "{row}");
        assert_eq!(cursor.rowid().unwrap(), Some(after), "{row}");
    }
    assert!(!cursor.seek_row(10).unwrap() && !cursor.is_on_entry());
    assert_eq!(
        (cursor.rowid().unwrap(), cursor.record_size().unwrap()),
        (None, 0)
    );
    // Turning round.
    cursor.seek_row(8).unwrap();
    assert!(cursor.backward().unwrap() && cursor.rowid().unwrap() == Some(4));
    assert!(cursor.forward().unwrap() && cursor.rowid().unwrap() == Some(8));
    assert!(cursor.seek_key(&key(1)).is_err() && !cursor.is_on_entry());
}

#[test]
fn an_index_has_entries_inside() {
    let reader = open(&[
        indexes(&[(3, 3), (4, 6)], 5),
        entries(&[1, 2]),
        entries(&[4, 5]),
        entries(&[7, 7, 7, 8]),
    ]);
    let mut cursor = reader.index(number(2));
    let all = [1, 2, 3, 4, 5, 6, 7, 7, 7, 8];
    assert_eq!(ascending(&mut cursor).unwrap(), all);
    let reversed: Vec<_> = all.into_iter().rev().collect();
    assert_eq!(descending(&mut cursor).unwrap(), reversed);
    for start in 0..=9_u8 {
        let found = cursor.seek_key(&key(start.into())).unwrap();
        assert_eq!(found, all.contains(&start));
        let expected: Vec<_> = all.into_iter().filter(|n| *n >= start).collect();
        assert_eq!(rest(&mut cursor, true).unwrap(), expected, "{start}");
        cursor.seek_after(&key(start.into())).unwrap();
        let expected: Vec<_> = all.into_iter().filter(|n| *n > start).collect();
        assert_eq!(rest(&mut cursor, true).unwrap(), expected, "{start}");
    }
    // Turning round on an entry inside.
    cursor.seek_key(&key(3)).unwrap();
    assert!(cursor.forward().unwrap() && cursor.backward().unwrap());
    assert_eq!(rest(&mut cursor, false).unwrap(), [3, 2, 1]);
    assert!(cursor.rowid().unwrap().is_none());
    assert!(cursor.seek_row(1).is_err());
}

#[test]
fn empty_trees() {
    let reader = open(&[rows(&[]), entries(&[])]);
    let mut table = reader.table(PageNumber::MIN);
    assert!(!table.first().unwrap() && !table.last().unwrap() && !table.seek_row(1).unwrap());
    let mut index = reader.index(number(3));
    assert!(!index.first().unwrap() && !index.seek_key(&key(1)).unwrap());
    assert!(!index.seek_after(&key(1)).unwrap());
}

#[test]
fn a_tree_that_contains_itself() {
    let pages = [tables(&[(2, 9)], 2), indexes(&[(3, 9)], 3)];
    let reader = open(&pages);
    let (mut table, mut index) = (reader.table(number(2)), reader.index(number(3)));
    let twice = "a tree that uses a page twice";
    fails(ascending(&mut table), 2, twice);
    fails(descending(&mut table), 2, twice);
    fails(table.seek_row(5), 2, twice);
    fails(index.seek_key(&key(5)), 3, twice);
    assert!(!table.is_on_entry() && !index.is_on_entry());
    // With enough other pages, the depth ends it.
    let reader = open(&[&pages[..], &vec![rows(&[1]); 60]].concat());
    fails(ascending(&mut reader.table(number(2))), 2, "too deep");
}

#[test]
fn children_that_are_the_same_page() {
    // Six levels of 40 children each, all the same: 40⁶ leaves in 7 pages.
    let level = |below| indexes(&[(below, 5); 40], below.into());
    let reader = open(&[
        level(3),
        level(4),
        level(5),
        level(6),
        level(7),
        level(8),
        entries(&[5]),
    ]);
    let mut cursor = reader.index(number(2));
    let error = "a tree that uses a page twice";
    assert!(
        ascending(&mut cursor)
            .unwrap_err()
            .to_string()
            .contains(error)
    );
    assert!(
        descending(&mut cursor)
            .unwrap_err()
            .to_string()
            .contains(error)
    );
    // In a table the row numbers give it away.
    let reader = open(&[tables(&[(3, 5)], 3), rows(&[5])]);
    fails(
        ascending(&mut reader.table(number(2))),
        3,
        "rows out of order",
    );
    fails(
        descending(&mut reader.table(number(2))),
        3,
        "rows out of order",
    );
}

#[test]
fn pages_that_do_not_belong() {
    let table = |right| {
        ascending(&mut open(&[tables(&[(3, 1)], right), rows(&[1]), rows(&[])]).table(number(2)))
    };
    fails(table(9), 9, "past the end of the database");
    fails(table(4), 4, "a page without entries inside a tree");
    fails(table(1), 2, "impossible page");
    let reader = open(&[tables(&[(3, 1)], 3), entries(&[1])]);
    fails(
        ascending(&mut reader.table(number(2))),
        3,
        "another kind of tree",
    );
    fails(reader.index(number(2)).last(), 2, "another kind of tree");
    fails(
        reader.table(number(7)).first(),
        7,
        "past the end of the database",
    );
    // Only page 1 can be left with one child and no entry.
    let reader = open(&[tables(&[], 3), rows(&[1])]);
    fails(reader.table(number(2)).first(), 2, "a page without entries");
    let storage = storage(&[rows(&[1, 2])]);
    let mut root = [0; 12];
    (root[0], root[5], root[11]) = (5, 2, 2);
    storage.write(Role::Database, 100, &root).unwrap();
    let reader = Reader::open(storage).unwrap().unwrap();
    let mut schema = reader.table(PageNumber::MIN);
    assert_eq!(ascending(&mut schema).unwrap(), [1, 2]);
    assert_eq!(descending(&mut schema).unwrap(), [2, 1]);
}

/// A row of 1000 bytes, of which 39 are in its page: filling the last overflow
/// page would leave 492, more than the 477 allowed. So the chain has 2 pages.
fn large(first: u8, chain: &[u8]) -> Reader<MemoryStorage> {
    let mut cell = vec![0x87, 0x68, 1];
    cell.resize(3 + 39, 7);
    cell.extend([0, 0, 0, first]);
    let mut pages = vec![page(13, &[cell], None)];
    for next in chain {
        let mut bytes = vec![8; SIZE];
        bytes[..4].copy_from_slice(&[0, 0, 0, *next]);
        pages.push(bytes);
    }
    open(&pages)
}

#[test]
fn overflow_chains() {
    let read = |reader: &Reader<MemoryStorage>| {
        let mut cursor = reader.table(number(2));
        assert!(cursor.first().unwrap());
        assert_eq!(cursor.record_size().unwrap(), 1000);
        cursor.record().map(|record| record.unwrap().into_owned())
    };
    let record = read(&large(3, &[4, 0])).unwrap();
    assert_eq!(record, [vec![7; 39], vec![8; 961]].concat());
    fails(
        read(&large(3, &[3, 0])),
        3,
        "an overflow chain that is too long",
    );
    fails(
        read(&large(3, &[4, 5, 0])),
        4,
        "an overflow chain that is too long",
    );
    fails(
        read(&large(3, &[0, 0])),
        3,
        "an overflow chain that is too short",
    );
    fails(
        read(&large(99, &[4, 0])),
        99,
        "past the end of the database",
    );
}

#[test]
fn a_record_larger_than_the_database() {
    // It claims 2³¹ − 1 bytes, which must not be allocated. Filling the
    // last overflow page would leave 39 + 476 here, which is too many: 39 stay.
    assert_eq!((0x7fff_ffff - 39) % 508, 476);
    let mut cell = vec![0x87, 0xff, 0xff, 0xff, 0x7f, 1];
    cell.resize(6 + 39, 0);
    cell.extend([0, 0, 0, 3]);
    let reader = open(&[page(13, &[cell], None), vec![0; SIZE]]);
    let mut cursor = reader.table(number(2));
    assert!(cursor.first().unwrap());
    assert_eq!(cursor.record_size().unwrap(), 0x7fff_ffff);
    fails(cursor.record(), 2, "a record larger than the database");
}

#[test]
fn what_cannot_be_opened() {
    assert!(Reader::open(MemoryStorage::new()).unwrap().is_none());
    let empty = MemoryStorage::new();
    empty.truncate(Role::Database, 0).unwrap();
    assert!(Reader::open(empty).unwrap().is_none());

    let file = storage(&[rows(&[1])]);
    file.truncate(Role::Database, 512).unwrap();
    fails(Reader::open(file).map(|_| ()), 1, "the file is cut short");
    let file = storage(&[rows(&[1])]);
    file.truncate(Role::Database, 99).unwrap();
    fails(Reader::open(file).map(|_| ()), 1, "not a database");
    // The last page is there only in part. That matters when it is read.
    let file = storage(&[rows(&[1])]);
    file.truncate(Role::Database, 1000).unwrap();
    let reader = Reader::open(file).unwrap().unwrap();
    assert_eq!((reader.pages(), reader.header().page_size), (2, 512));
    fails(reader.table(number(2)).first(), 2, "cut short");
}

#[test]
fn what_would_show_an_old_state() {
    let file = storage(&[rows(&[1])]);
    file.write(Role::Wal, 0, &[1]).unwrap();
    assert!(matches!(Reader::open(file), Err(Error::Unsupported(_))));
    let file = storage(&[rows(&[1])]);
    file.write(Role::Journal, 0, &[0xd9]).unwrap();
    assert!(matches!(Reader::open(file), Err(Error::Unsupported(_))));
    // An empty WAL, and a journal that is finished with.
    let file = storage(&[rows(&[1])]);
    file.truncate(Role::Wal, 0).unwrap();
    file.write(Role::Journal, 0, &[0; 28]).unwrap();
    assert!(Reader::open(file).unwrap().is_some());
}

#[test]
fn the_lock_byte_page() {
    // At 1 GiB, and so page 16385 of 65536 bytes. The file is mostly a hole.
    struct Sparse(MemoryStorage);
    impl Storage for Sparse {
        fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
            self.0.read(file, at, into)?;
            Ok(if file == Role::Database {
                into.len()
            } else {
                0
            })
        }
        fn size(&self, file: Role) -> Result<Option<u64>> {
            Ok((file == Role::Database).then_some(20_000 * 65536))
        }
        fn write(&self, _: Role, _: u64, _: &[u8]) -> Result<()> {
            Ok(())
        }
        fn sync(&self, _: Role) -> Result<()> {
            Ok(())
        }
        fn truncate(&self, _: Role, _: u64) -> Result<()> {
            Ok(())
        }
        fn remove(&self, _: Role) -> Result<()> {
            Ok(())
        }
        fn lock(&self, _: otf_sqldb_storage::Lock, _: otf_sqldb_storage::LockMode) -> Result<bool> {
            Ok(true)
        }
    }
    let file = storage(&[]);
    file.write(Role::Database, 16, &[0, 1]).unwrap();
    // Out of date, so the size comes from the file.
    file.write(Role::Database, 28, &[0; 4]).unwrap();
    let reader = Reader::open(Sparse(file)).unwrap().unwrap();
    assert_eq!(reader.pages(), 20_000);
    fails(reader.page(number(16385)), 16385, "kept free for locks");
    assert!(reader.page(number(16384)).is_ok() && reader.page(number(16386)).is_ok());
}
