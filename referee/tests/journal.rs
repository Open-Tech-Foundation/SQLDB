//! Journals of SQLite's transactions that did not end, whole and damaged: after
//! opening, the database file must have the same bytes as when SQLite opens it.

use otf_sqldb_format::{Header, PageNumber, Trunk};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Database, MemoryStorage, Options, Role, Storage};
use rusqlite::Connection;
use sqldb_referee::pool::Scratch;
use std::path::Path;

mod common;
use common::build;

/// The database file and whether there is still a journal, after we open it.
fn ours(database: &[u8], journal: &[u8]) -> (Vec<u8>, bool) {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database).unwrap();
    storage.write(Role::Journal, 0, journal).unwrap();
    drop(Database::open(storage.another(), Options::default()));
    let size = storage.size(Role::Database).unwrap().unwrap();
    let mut bytes = vec![0; usize::try_from(size).unwrap()];
    storage.read(Role::Database, 0, &mut bytes).unwrap();
    (bytes, storage.size(Role::Journal).unwrap().is_some())
}

/// The same for SQLite.
fn theirs(path: &Path, database: &[u8], journal: &[u8]) -> (Vec<u8>, bool) {
    let beside = path.with_extension("db-journal");
    for old in [path, &beside] {
        let _ = std::fs::remove_file(old);
    }
    std::fs::write(path, database).unwrap();
    std::fs::write(&beside, journal).unwrap();
    let connection = Connection::open(path).unwrap();
    let _ = connection.execute_batch("PRAGMA synchronous = OFF");
    // Whatever it says: reading is what undoes the transaction.
    let _ = connection.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()));
    drop(connection);
    (std::fs::read(path).unwrap(), beside.exists())
}

/// Files as a program that died in the middle of a transaction leaves them.
fn unfinished(path: &Path, page_size: usize, sync: &str, change: &str) -> [Vec<u8>; 3] {
    // Large pages make large files, and the disk is what takes the time.
    let rows = if page_size > 4096 { 40 } else { 150 };
    let connection = build(path, page_size, 0, rows, false);
    let before = std::fs::read(path).unwrap();
    connection
        .execute_batch(&format!(
            "PRAGMA synchronous = {sync}; PRAGMA cache_size = 3; BEGIN; {change}"
        ))
        .unwrap();
    let journal = std::fs::read(path.with_extension("db-journal")).unwrap();
    let database = std::fs::read(path).unwrap();
    assert_ne!(database, before, "it was written before the commit");
    [before, database, journal]
}

/// Which pages differ, or a size.
fn different(left: &[u8], right: &[u8], page_size: usize) -> Vec<usize> {
    let pages = left.chunks(page_size).zip(right.chunks(page_size));
    let mut found: Vec<_> = (1..)
        .zip(pages)
        .filter(|(_, (left, right))| left != right)
        .map(|(number, _)| number)
        .collect();
    if left.len() != right.len() {
        found.push(left.len().max(right.len()));
    }
    found
}

/// The leaves of the freelist: what they hold does not matter.
fn free(database: &[u8], page_size: usize) -> Vec<usize> {
    let header = Header::parse(database).unwrap();
    let mut next = PageNumber::new(header.first_trunk);
    let mut found = Vec::new();
    while let Some(number) = next {
        let at = (number.get() as usize - 1) * page_size;
        let trunk = Trunk::parse(&database[at..at + page_size]).unwrap();
        found.extend(trunk.leaves().map(|leaf| leaf.unwrap().get() as usize));
        next = trunk.next;
    }
    found
}

fn compare(page_size: usize) {
    // In memory if there is any for files: the bytes are the same, and SQLite
    // syncs a lot.
    let scratch = Scratch::new().unwrap();
    let folder = &scratch.0;
    let changes = [
        ("FULL", "UPDATE t SET a = b, b = c"),
        ("OFF", "UPDATE t SET a = b, b = c"),
        ("NORMAL", "DELETE FROM t WHERE rowid % 3 = 0; DELETE FROM w"),
        ("FULL", "INSERT INTO t SELECT c, b, a FROM t; DROP INDEX ta"),
    ];
    // At once, as it is mostly SQLite waiting for the disk.
    std::thread::scope(|scope| {
        for (number, (sync, change)) in changes.into_iter().enumerate() {
            scope.spawn(move || one(folder, page_size, number, sync, change));
        }
    });
}

fn one(folder: &Path, page_size: usize, number: usize, sync: &str, change: &str) {
    let mut rng = Rng::new((page_size + number) as u64);
    let path = folder.join(format!("{number}.db"));
    let [before, database, journal] = unfinished(&path, page_size, sync, change);
    let copy = folder.join(format!("{number}-copy.db"));
    let undone = theirs(&copy, &database, &journal);
    let (mine, left) = ours(&database, &journal);
    assert_eq!(different(&mine, &undone.0, page_size), []);
    assert!(!left && !undone.1);
    let free = free(&before, page_size);
    let other = different(&mine, &before, page_size);
    assert!(other.iter().all(|page| free.contains(page)), "{other:?}");

    let mut other = 0;
    for _ in 0..if page_size > 4096 { 20 } else { 50 } {
        let mut damaged = journal.clone();
        match rng.index(5) {
            0 => damaged.truncate(rng.index(journal.len())),
            // The header, which has what matters most.
            1 => damaged[rng.index(28)] = [0, 1, 2, 255][rng.index(4)],
            2 => {
                // What a power cut leaves of a sector.
                let at = rng.index(journal.len()) / 512 * 512;
                let end = damaged.len().min(at + 512);
                damaged[at..end].fill(0);
            }
            _ => damaged[rng.index(journal.len())] ^= 1 << rng.index(8),
        }
        // It would make a file of that size.
        let claimed = damaged
            .get(16..20)
            .map_or(0, |bytes| u32::from_be_bytes(bytes.try_into().unwrap()));
        if claimed > 20_000 {
            continue;
        }
        let theirs = theirs(&copy, &database, &damaged);
        if theirs.0.is_empty() {
            // Undone to nothing. Then we make a new database.
            continue;
        }
        let (mine, left) = ours(&database, &damaged);
        let different = different(&mine, &theirs.0, page_size);
        assert_eq!(
            (different, left),
            (vec![], theirs.1),
            "{page_size} {number}"
        );
        other += 1;
    }
    assert!(other > 10, "{other}");
}

#[test]
fn unfinished_transactions_are_undone_as_by_sqlite() {
    std::thread::scope(|scope| {
        for page_size in [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
            scope.spawn(move || compare(page_size));
        }
    });
}
