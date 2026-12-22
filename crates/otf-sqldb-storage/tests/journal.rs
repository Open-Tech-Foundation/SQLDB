//! Undoing a transaction that SQLite left unfinished, from journals made by
//! hand. `referee/tests/journal.rs` compares with SQLite on real ones.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation
)]

use otf_sqldb_storage::{Database, Error, MemoryStorage, Options, Reader, Role, Storage};

mod common;
use common::*;

const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

fn header(records: u32, pages: u32, page_size: u32) -> Vec<u8> {
    let mut bytes = MAGIC.to_vec();
    for word in [records, 77, pages, SIZE as u32, page_size] {
        bytes.extend(word.to_be_bytes());
    }
    bytes.resize(SIZE, 0);
    bytes
}

fn entry(number: u32, page: &[u8]) -> Vec<u8> {
    let sum = 77 + u32::from(page[312]) + u32::from(page[112]);
    [&number.to_be_bytes(), page, &sum.to_be_bytes()].concat()
}

fn content(file: &MemoryStorage) -> Vec<u8> {
    let size = file.size(Role::Database).unwrap().unwrap();
    let mut bytes = vec![0; usize::try_from(size).unwrap()];
    file.read(Role::Database, 0, &mut bytes).unwrap();
    bytes
}

/// Four pages, changed and with one more, and what they were before.
fn changed() -> (MemoryStorage, Vec<u8>) {
    let file = storage(&[tables(&[(3, 6)], 4), rows(&[1, 4]), rows(&[8, 9])]);
    let before = content(&file);
    for page in 1..5 {
        file.write(Role::Database, page * SIZE as u64, &[0xee; SIZE])
            .unwrap();
    }
    (file, before)
}

fn page(bytes: &[u8], number: usize) -> &[u8] {
    &bytes[(number - 1) * SIZE..number * SIZE]
}

/// What the database file is after opening it with this journal.
fn undone(journal: &[u8]) -> Vec<u8> {
    let (file, _) = changed();
    file.write(Role::Journal, 0, journal).unwrap();
    let opened = Database::open(file.another(), Options::default());
    assert_eq!(file.size(Role::Journal).unwrap(), None);
    drop(opened);
    content(&file)
}

#[test]
fn a_whole_transaction() {
    let (_, before) = changed();
    let all: Vec<_> = (2..=4).map(|n| entry(n as u32, page(&before, n))).collect();
    let all = all.concat();
    assert_eq!(undone(&[header(3, 4, 512), all.clone()].concat()), before);
    // By a program that does not sync, and one from before 3.5.8.
    assert_eq!(
        undone(&[header(u32::MAX, 4, 512), all.clone()].concat()),
        before
    );
    assert_eq!(undone(&[header(3, 4, 0), all.clone()].concat()), before);
    // In two parts, each at the start of a sector.
    let record = SIZE + 8;
    let mut parts = [header(2, 4, 512), all[..2 * record].to_vec()].concat();
    parts.resize(parts.len().next_multiple_of(SIZE), 0);
    // The size in a later header does not count.
    parts.extend(header(1, 99, 512));
    parts.extend(&all[2 * record..]);
    assert_eq!(undone(&parts), before);
    // A page the transaction added, with any checksum, is passed over.
    let mut added = [header(4, 4, 512), entry(5, &[1; SIZE]), all].concat();
    added[SIZE + 4 + SIZE] ^= 1;
    assert_eq!(undone(&added), before);
}

#[test]
fn it_ends_at_the_first_record_that_is_not_whole() {
    let (_, before) = changed();
    let two = entry(2, page(&before, 2));
    let three = entry(3, page(&before, 3));
    let mut expected = before.clone();
    expected[2 * SIZE..].fill(0xee);
    let mut wrong = three.clone();
    wrong[4 + 312] ^= 1;
    for rest in [
        wrong,
        three[..three.len() - 1].to_vec(),
        entry(0, page(&before, 3)),
        Vec::new(),
    ] {
        let journal = [header(3, 4, 512), two.clone(), rest].concat();
        assert_eq!(undone(&journal), expected);
    }
    // No more than it says, and nothing after that but a header.
    let journal = [header(1, 4, 512), two.clone(), three].concat();
    assert_eq!(undone(&journal), expected);
}

#[test]
fn a_journal_that_was_never_begun() {
    let (file, _) = changed();
    let before = content(&file);
    for journal in [
        &[1; 600][..],
        &MAGIC,
        &header(3, 4, 512)[..100],
        &header(3, 4, 513),
    ] {
        assert_eq!(undone(journal), before);
    }
    // One that is finished with is left alone.
    let mut zeros = header(3, 4, 512);
    zeros[..28].fill(0);
    file.write(Role::Journal, 0, &zeros).unwrap();
    drop(Database::open(file.another(), Options::default()));
    assert_eq!(content(&file), before);
    assert_eq!(file.size(Role::Journal).unwrap(), Some(SIZE as u64));
}

#[test]
fn a_size_cut_or_restored() {
    let (_, before) = changed();
    // The transaction made the database: there was none.
    let new = undone(&header(0, 0, 512));
    assert_eq!(new.len(), 4096);
    // It cut off the end.
    let (file, _) = changed();
    file.truncate(Role::Database, 2 * SIZE as u64).unwrap();
    let all: Vec<_> = (2..=4).map(|n| entry(n as u32, page(&before, n))).collect();
    file.write(
        Role::Journal,
        0,
        &[header(3, 4, 512), all.concat()].concat(),
    )
    .unwrap();
    drop(Database::open(file.another(), Options::default()).unwrap());
    assert_eq!(content(&file), before);
}

#[test]
fn a_transaction_over_several_files() {
    let (file, before) = changed();
    let name = b"/a/b-mj123";
    let sum: u32 = name.iter().map(|byte| u32::from(*byte)).sum();
    let end = [
        &[0, 0x20, 0, 1],
        &name[..],
        &10_u32.to_be_bytes(),
        &sum.to_be_bytes(),
        &MAGIC,
    ];
    let journal = [header(1, 4, 512), entry(2, page(&before, 2)), end.concat()].concat();
    file.write(Role::Journal, 0, &journal).unwrap();
    let now = content(&file);
    let error = Database::open(file.another(), Options::default()).unwrap_err();
    assert!(matches!(error, Error::Unsupported(_)));
    assert!(error.to_string().contains("several files"));
    // Nothing was touched, so SQLite can still do it.
    assert_eq!(content(&file), now);
    assert_eq!(
        file.size(Role::Journal).unwrap(),
        Some(journal.len() as u64)
    );
    // Only reading changes nothing either, and says why it cannot.
    let error = Reader::open(file).unwrap_err();
    assert!(error.to_string().contains("unfinished transaction"));
}
