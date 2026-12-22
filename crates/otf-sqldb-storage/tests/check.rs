//! The check of a database's structure on small files made by hand. Its verdict
//! is compared with SQLite's in `referee/tests`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use otf_sqldb_storage::{Error, Lock, LockMode, MemoryStorage, Reader, Result, Role, Storage};

mod common;
use common::*;

/// Where the header keeps these numbers.
const FIRST_TRUNK: usize = 32;
const FREE_PAGES: usize = 36;
const LARGEST_ROOT: usize = 52;
const INCREMENTAL: usize = 64;

/// A database whose schema names these roots.
fn database(roots: &[(&str, u8)], pages: &[Vec<u8>]) -> MemoryStorage {
    let storage = storage(pages);
    let cells: Vec<Vec<u8>> = (1..)
        .zip(roots)
        .map(|(row, (kind, root))| {
            let text = 13 + 2 * u8::try_from(kind.len()).unwrap();
            let mut record = vec![6, text, 13, 13, 1, 13];
            record.extend(kind.as_bytes());
            record.push(*root);
            [&[u8::try_from(record.len()).unwrap(), row], &record[..]].concat()
        })
        .collect();
    let mut schema = page(13, &cells, None);
    // Page 1 starts with the file's header.
    let pointers = 8 + 2 * cells.len();
    schema.copy_within(..pointers, 100);
    storage.write(Role::Database, 100, &schema[100..]).unwrap();
    storage
}

fn set(storage: &MemoryStorage, at: usize, value: u32) {
    let at = u64::try_from(at).unwrap();
    storage
        .write(Role::Database, at, &value.to_be_bytes())
        .unwrap();
}

fn check(storage: MemoryStorage) -> Vec<String> {
    let reader = Reader::open(storage).unwrap().unwrap();
    let problems = reader.check(100).unwrap();
    problems.iter().map(ToString::to_string).collect()
}

#[track_caller]
fn finds(storage: MemoryStorage, expected: &[&str]) {
    assert_eq!(check(storage), expected);
}

/// An overflow page: the next one, and nothing else.
fn chain(next: u8) -> Vec<u8> {
    let mut bytes = vec![0; SIZE];
    bytes[3] = next;
    bytes
}

/// A table leaf with one row of 1000 bytes: 39 here, and two overflow pages
/// from page `first`.
fn long_row(first: u8) -> Vec<u8> {
    // 1000 - 39 is not a multiple of 508, so 453 of them would be too many to
    // keep here: 39 + 453 is above the 477 allowed.
    let mut cell = vec![0x87, 0x68, 1, 2];
    cell.extend([0; 38]);
    cell.extend([0, 0, 0, first]);
    page(13, &[cell], None)
}

fn trunk(next: u8, leaves: &[u8]) -> Vec<u8> {
    let mut bytes = chain(next);
    bytes[7] = u8::try_from(leaves.len()).unwrap();
    for (index, leaf) in leaves.iter().enumerate() {
        bytes[11 + index * 4] = *leaf;
    }
    bytes
}

#[test]
fn sound_files() {
    finds(database(&[], &[]), &[]);
    let pages = [
        tables(&[(3, 6)], 4),
        rows(&[1, 4]),
        rows(&[8, 9]),
        indexes(&[(6, 5)], 7),
        entries(&[1]),
        entries(&[9]),
        long_row(9),
        chain(10),
        chain(0),
        // Free.
        trunk(12, &[13]),
        trunk(0, &[]),
        vec![0xee; SIZE],
    ];
    let roots = [
        ("table", 2),
        ("index", 5),
        ("table", 8),
        ("view", 0),
        ("table", 0),
    ];
    let file = database(&roots, &pages);
    set(&file, FIRST_TRUNK, 11);
    set(&file, FREE_PAGES, 3);
    finds(file, &[]);
}

#[test]
fn how_many_problems() {
    let file = || database(&[], &[rows(&[]), rows(&[]), rows(&[])]);
    let unused = [2, 3, 4].map(|page| format!("page {page}: is not used by anything"));
    assert_eq!(check(file()), unused);
    let reader = Reader::open(file()).unwrap().unwrap();
    for limit in 0..5 {
        assert_eq!(reader.check(limit).unwrap().len(), limit.min(3));
    }
}

#[test]
fn pages_used_twice() {
    let twice = "page 2: refers to page 3, which is already in use";
    let file = database(&[("table", 2)], &[tables(&[(3, 6)], 3), rows(&[1])]);
    finds(file, &[twice]);
    let file = database(&[("table", 2), ("index", 2)], &[rows(&[1])]);
    finds(file, &["page 1: refers to page 2, which is already in use"]);
    // A loop.
    let file = database(&[("table", 2)], &[tables(&[(3, 6)], 2), rows(&[1])]);
    finds(file, &["page 2: refers to page 2, which is already in use"]);
    let file = database(&[("table", 2)], &[long_row(3), chain(3)]);
    finds(file, &["page 3: refers to page 3, which is already in use"]);
}

#[test]
fn trees() {
    let past = "page 2: refers to page 9, past the end of the database";
    let file = database(&[("table", 2)], &[tables(&[(3, 6)], 9), rows(&[1])]);
    finds(file, &[past]);
    let file = database(
        &[("table", 2)],
        &[tables(&[(3, 6)], 4), rows(&[1]), entries(&[7])],
    );
    finds(file, &["page 4: a page of the other kind of tree"]);
    let file = database(&[("index", 2)], &[rows(&[1])]);
    finds(file, &["page 2: a page of the other kind of tree"]);
    let file = database(&[("table", 2)], &[entries(&[1])]);
    finds(file, &[]);
    let file = database(
        &[("table", 2)],
        &[tables(&[(3, 6)], 4), rows(&[1]), rows(&[])],
    );
    finds(file, &["page 4: an empty page inside a tree"]);
    let uneven = [
        tables(&[(3, 6)], 4),
        rows(&[1]),
        tables(&[(5, 9)], 6),
        rows(&[8]),
        rows(&[10]),
    ];
    finds(
        database(&[("table", 2)], &uneven),
        &["page 3: a leaf at another depth than the others"],
    );
    let mut zeros = rows(&[1]);
    zeros[0] = 0;
    finds(
        database(&[("table", 2)], &[zeros]),
        &["page 2: not a B-tree page"],
    );
}

#[test]
fn a_tree_that_is_too_deep() {
    let nested = |levels: u8| {
        let mut pages: Vec<_> = (1..levels)
            .map(|level| {
                // Every other child is a leaf, which is a problem of its own.
                let (leaf, below) = (level * 2 + 1, level * 2 + 2);
                tables(&[(leaf, level)], u32::from(below))
            })
            .flat_map(|page| [page, rows(&[])])
            .collect();
        pages.push(rows(&[99]));
        check(database(&[("table", 2)], &pages))
    };
    let deep = |found: Vec<String>| found.iter().any(|what| what.contains("too deep"));
    assert!(!deep(nested(20)) && deep(nested(21)));
}

#[test]
fn row_numbers() {
    let out = |page: u8, row: u8| format!("page {page}: row number {row} is out of order");
    let one = |leaf: &[u8]| check(database(&[("table", 2)], &[rows(leaf)]));
    assert_eq!(one(&[2, 1]), [out(2, 1)]);
    assert_eq!(one(&[2, 2]), [out(2, 2)]);
    let two = |key: u8, left: &[u8], right: &[u8]| {
        let pages = [tables(&[(3, key)], 4), rows(left), rows(right)];
        check(database(&[("table", 2)], &pages))
    };
    assert_eq!(two(6, &[6], &[7]), [""; 0]);
    assert_eq!(two(6, &[7], &[8]), [out(3, 7)]);
    assert_eq!(two(6, &[1], &[6]), [out(4, 6)]);
    // Keys above the leaves.
    let pages = [
        tables(&[(3, 6), (4, 6)], 5),
        rows(&[1]),
        rows(&[6]),
        rows(&[9]),
    ];
    let found = check(database(&[("table", 2)], &pages));
    assert_eq!(found, [out(2, 6), out(4, 6)]);
    // Nothing fits between the last key and the bound from above.
    let pages = [
        tables(&[(3, 9)], 6),
        tables(&[(4, 9)], 5),
        rows(&[1]),
        rows(&[10]),
        tables(&[(7, 20)], 8),
        rows(&[11]),
        rows(&[21]),
    ];
    let found = check(database(&[("table", 2)], &pages));
    assert_eq!(found, [out(3, 9), out(5, 10)]);
}

#[test]
fn space_in_a_page() {
    let mut stray = rows(&[1]);
    stray[7] = 3;
    let file = database(&[("table", 2)], &[stray]);
    finds(file, &["page 2: 0 bytes are in no cell, but it says 3"]);
}

#[test]
fn records() {
    let without = page(13, &[vec![1, 1, 1]], None);
    let file = database(&[("table", 2)], &[without]);
    finds(file, &["page 2: a record without values"]);
    // Not even a header is what SQLite accepts.
    let nothing = page(13, &[vec![0, 1]], None);
    finds(database(&[("table", 2)], &[nothing]), &[]);

    let long = |chain: &[Vec<u8>]| {
        let pages = [&[long_row(3)], chain].concat();
        check(database(&[("table", 2)], &pages))
    };
    assert_eq!(long(&[chain(4), chain(0)]), [""; 0]);
    let short = "page 3: an overflow chain shorter than its record";
    assert_eq!(long(&[chain(0)]), [short]);
    let longer = "page 4: an overflow chain longer than its record";
    assert_eq!(long(&[chain(4), chain(5), chain(0)]), [longer]);
}

#[test]
fn the_freelist() {
    let free = |first: u32, count: u32, pages: &[Vec<u8>]| {
        let file = database(&[], pages);
        set(&file, FIRST_TRUNK, first);
        set(&file, FREE_PAGES, count);
        check(file)
    };
    assert_eq!(free(2, 2, &[trunk(0, &[3]), chain(0)]), [""; 0]);
    let wrong = "page 1: 2 pages are free, but the header says 3";
    assert_eq!(free(2, 3, &[trunk(0, &[3]), chain(0)]), [wrong]);
    let twice = "page 2: refers to page 3, which is already in use";
    assert_eq!(free(2, 3, &[trunk(0, &[3, 3]), chain(0)]), [twice]);
    let again = "page 2: refers to page 2, which is already in use";
    assert_eq!(free(2, 1, &[trunk(2, &[])]), [again]);
    let past = "page 1: refers to page 7, past the end of the database";
    assert_eq!(free(7, 1, &[]), [past]);
    let none = "page 1: 0 pages are free, but the header says 1";
    assert_eq!(free(0, 1, &[]), [none]);
    let mut full = trunk(0, &[]);
    full[7] = 127;
    let many = "page 2: a freelist page with too many entries";
    assert_eq!(free(2, 128, &[full]), [many]);
}

#[test]
fn the_schema() {
    let without = "page 1: a row of the schema without a root page";
    // A root page that is text, a negative one, and a row that ends early.
    for (at, value) in [(4, 13), (11, 0xff), (0, 4)] {
        let file = database(&[("table", 2)], &[rows(&[1])]);
        // The record is the last 12 bytes of page 1.
        let place = u64::try_from(SIZE - 12 + at).unwrap();
        file.write(Role::Database, place, &[value]).unwrap();
        finds(file, &[without]);
    }
    let file = database(&[("table", 2)], &[rows(&[1])]);
    file.write(Role::Database, 100, &[0]).unwrap();
    // Once, though the roots cannot be read either.
    finds(file, &["page 1: not a B-tree page"]);
}

/// A file with `auto_vacuum`: page 2 is the map.
fn mapped(entries: &[[u8; 2]], pages: &[Vec<u8>]) -> MemoryStorage {
    let mut map = vec![0; SIZE];
    for (index, [kind, owner]) in entries.iter().enumerate() {
        map[index * 5] = *kind;
        map[index * 5 + 4] = *owner;
    }
    let file = database(&[("table", 3)], &[&[map], pages].concat());
    set(&file, LARGEST_ROOT, 3);
    file
}

#[test]
fn the_pointer_map() {
    let pages = [
        tables(&[(4, 6)], 5),
        rows(&[1]),
        long_row(6),
        chain(7),
        chain(0),
        trunk(0, &[9]),
        chain(0),
    ];
    let mut long = pages.clone();
    // Its row number comes after those of page 4.
    let at = long[2].len() - 46 + 2;
    long[2][at] = 9;
    let right = [[1, 0], [5, 3], [5, 3], [3, 5], [4, 6], [2, 0], [2, 0]];
    let file = |entries: &[[u8; 2]]| {
        let file = mapped(entries, &long);
        set(&file, FIRST_TRUNK, 8);
        set(&file, FREE_PAGES, 2);
        file
    };
    finds(file(&right), &[]);
    for index in 0..right.len() {
        let page = index + 3;
        let wrong = format!("page 2: the pointer map is wrong about page {page}");
        for change in [[0, 1], [1, 0], [7, 0]] {
            let mut entries = right;
            entries[index][0] ^= change[0];
            entries[index][1] ^= change[1];
            assert_eq!(check(file(&entries)), [&wrong[..]], "{change:?}");
        }
    }

    let largest = file(&right);
    set(&largest, LARGEST_ROOT, 4);
    let what = "page 1: the largest root page is 3, but the header says 4";
    finds(largest, &[what]);
    let incremental = file(&right);
    set(&incremental, INCREMENTAL, 1);
    finds(incremental, &[]);
    let without = database(&[], &[]);
    set(&without, INCREMENTAL, 1);
    finds(without, &["page 1: incremental_vacuum without auto_vacuum"]);

    let inside = mapped(&[[1, 0], [5, 3]], &[tables(&[(2, 6)], 4), rows(&[7])]);
    let what = "page 3: refers to page 2, which belongs to the pointer map";
    finds(inside, &[what]);
}

/// Fails to read the second page.
struct Broken(MemoryStorage);

impl Storage for Broken {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        if at == 512 {
            return Err(Error::Io(std::io::Error::other("no")));
        }
        self.0.read(file, at, into)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        self.0.size(file)
    }
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        self.0.write(file, at, bytes)
    }
    fn sync(&self, file: Role) -> Result<()> {
        self.0.sync(file)
    }
    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        self.0.truncate(file, size)
    }
    fn remove(&self, file: Role) -> Result<()> {
        self.0.remove(file)
    }
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        self.0.lock(lock, mode)
    }
}

#[test]
fn a_failing_disk_is_not_damage() {
    let file = Broken(database(&[("table", 2)], &[rows(&[1])]));
    let reader = Reader::open(file).unwrap().unwrap();
    assert!(matches!(reader.check(9), Err(Error::Io(_))));
}

/// A WAL can claim any size for the database with a few bytes.
#[test]
fn a_huge_database_that_is_not_there() {
    use otf_sqldb_format::Checksum;
    let file = database(&[("table", 2)], &[rows(&[1])]);
    let mut page = vec![0; SIZE];
    file.read(Role::Database, 0, &mut page).unwrap();
    page[28..32].copy_from_slice(&u32::MAX.to_be_bytes());
    let mut wal = Vec::new();
    for number in [0x377f_0683_u32, 3_007_000, 512, 0, 1, 2] {
        wal.extend(number.to_be_bytes());
    }
    let mut sum = Checksum::default().over(true, &wal);
    wal.extend([sum.0.to_be_bytes(), sum.1.to_be_bytes()].concat());
    let start = [1_u32.to_be_bytes(), u32::MAX.to_be_bytes()].concat();
    sum = sum.over(true, &start).over(true, &page);
    wal.extend(&start);
    for number in [1, 2, sum.0, sum.1] {
        wal.extend(number.to_be_bytes());
    }
    wal.extend(&page);
    file.write(Role::Wal, 0, &wal).unwrap();
    let found = check(file);
    assert_eq!(found.len(), 100);
    assert_eq!(found[0], "page 3: is not used by anything");
}
