//! Databases with a WAL that SQLite wrote, whole and damaged: the state we read
//! must be the one SQLite recovers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use otf_sqldb_format::{Checksum, WalHeader};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{MemoryStorage, Reader, Result, Role, Source, Storage};
use rusqlite::Connection;

mod common;
use common::{Row, TREES, build, columns, cursor, directory, roots, scan, select};

type Trees = BTreeMap<&'static str, Vec<Row>>;

/// The size in pages, and every tree.
fn ours(database: &[u8], wal: &[u8]) -> Result<(u32, Trees)> {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database)?;
    storage.write(Role::Wal, 0, wal)?;
    let reader = Reader::open(storage)?.expect("an empty database");
    let roots = roots(&reader)?;
    let mut trees = Trees::new();
    for (tree, _) in TREES {
        let mut cursor = cursor(&reader, tree, roots[tree]);
        trees.insert(tree, scan(&mut cursor, true, columns(tree))?);
    }
    Ok((reader.pages(), trees))
}

fn theirs(connection: &Connection) -> (u32, Trees) {
    let pages = connection.query_row("PRAGMA page_count", [], |row| row.get(0));
    let trees = TREES.map(|(tree, query)| (tree, select(connection, query)));
    (pages.unwrap(), trees.into())
}

/// Opens copies of the files with SQLite, as after a crash. `None` when it finds
/// them damaged.
fn recovered(path: &Path, database: &[u8], wal: &[u8]) -> Option<(u32, Trees)> {
    std::fs::write(path, database).unwrap();
    std::fs::write(path.with_extension("db-wal"), wal).unwrap();
    let _ = std::fs::remove_file(path.with_extension("db-shm"));
    let connection = Connection::open(path).unwrap();
    let _ = connection.execute_batch("PRAGMA synchronous = OFF");
    let check = "PRAGMA integrity_check(1)";
    let verdict: rusqlite::Result<String> = connection.query_row(check, [], |row| row.get(0));
    (verdict.as_deref() == Ok("ok")).then(|| theirs(&connection))
}

fn files(path: &Path) -> (Vec<u8>, Vec<u8>) {
    let wal = std::fs::read(path.with_extension("db-wal")).unwrap();
    (std::fs::read(path).unwrap(), wal)
}

/// The page of each frame written since the WAL last started again.
fn frames(wal: &[u8]) -> Vec<u32> {
    let size = WalHeader::parse(wal).unwrap().unwrap().page_size as usize;
    let current = |frame: &&[u8]| frame[8..16] == wal[16..24];
    let frames = wal[WalHeader::SIZE..].chunks_exact(size + 24);
    let number = |frame: &[u8]| u32::from_be_bytes(frame[..4].try_into().unwrap());
    frames.take_while(current).map(number).collect()
}

fn seal(bytes: &mut [u8], sum: Checksum) {
    bytes[..4].copy_from_slice(&sum.0.to_be_bytes());
    bytes[4..8].copy_from_slice(&sum.1.to_be_bytes());
}

/// The same WAL as a machine of the other byte order writes it.
fn swapped(wal: &[u8]) -> Vec<u8> {
    let mut wal = wal.to_vec();
    wal[3] ^= 1;
    let big = wal[3] & 1 == 1;
    let mut sum = Checksum::default().over(big, &wal[..24]);
    seal(&mut wal[24..], sum);
    let size = WalHeader::parse(&wal).unwrap().unwrap().page_size as usize;
    for frame in wal[WalHeader::SIZE..].chunks_exact_mut(size + 24) {
        sum = sum.over(big, &frame[..8]).over(big, &frame[24..]);
        seal(&mut frame[16..], sum);
    }
    wal
}

fn agrees(page_size: usize, reserved: u8) {
    let path = directory(&format!("log-{page_size}-{reserved}")).join("a.db");
    let rows = if page_size > 4096 { 150 } else { 600 };
    let connection = build(&path, page_size, reserved, rows, true);
    // The last checkpoint may have copied everything.
    let change = "INSERT INTO t VALUES (1, 2, 3); INSERT INTO w VALUES (-1, 'j', 'v')";
    connection.execute_batch(change).unwrap();
    let (database, wal) = files(&path);
    let expected = theirs(&connection);
    assert!(expected.1.values().all(|rows| rows.len() > 50));
    assert!(ours(&database, &wal).unwrap() == expected);
    // Without the WAL it is another state, or none at all.
    assert!(ours(&database, &[]).ok().as_ref() != Some(&expected));

    let copy = path.with_file_name("b.db");
    let current = frames(&wal).len() * (page_size + 24) + WalHeader::SIZE;
    let swapped = swapped(&wal[..current]);
    assert!(recovered(&copy, &database, &swapped).as_ref() == Some(&expected));
    assert!(ours(&database, &swapped).unwrap() == expected);
}

#[test]
fn every_page_size() {
    for size in [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
        agrees(size, 0);
    }
}

#[test]
fn reserved_bytes() {
    agrees(1024, 255);
    agrees(4096, 28);
}

/// Cuts and changes a WAL anywhere, and tears the pages that a checkpoint would
/// have been writing.
fn damaged(name: &str, seed: u64, change: &str) {
    let path = directory(name).join("a.db");
    let connection = build(&path, 512, 0, 60, true);
    connection.execute_batch(change).unwrap();
    let (database, wal) = files(&path);
    let newest = theirs(&connection);
    let covered: BTreeSet<u32> = frames(&wal).into_iter().collect();
    let copy = path.with_file_name("b.db");
    let mut rng = Rng::new(seed);
    let (mut states, mut compared) = (BTreeSet::new(), 0);
    for step in 0..700 {
        let (mut database, mut wal) = (database.clone(), wal.clone());
        let torn = step % 4 == 0;
        match step % 4 {
            0 => {
                for page in &covered {
                    let at = (*page as usize - 1) * 512;
                    if at < database.len() && rng.percent(50) {
                        let start = at + rng.index(512);
                        database[start..at + 512].fill(0xa5);
                    }
                }
            }
            1 => wal.truncate(rng.index(wal.len() + 1)),
            _ => {
                // Often in a header, where the structure is.
                let frame = rng.index(wal.len() / 536) * 536;
                let width = if rng.percent(50) { 56 } else { 536 };
                let at = frame + rng.index(width);
                wal[at] = wal[at].wrapping_add(1 + rng.index(255) as u8);
            }
        }
        let found = ours(&database, &wal);
        let expected = recovered(&copy, &database, &wal);
        if torn {
            assert!(expected.as_ref() == Some(&newest), "step {step}");
        }
        let Some(expected) = expected else {
            continue;
        };
        let found = found.unwrap_or_else(|error| panic!("step {step}: {error}"));
        assert!(found == expected, "step {step}");
        compared += 1;
        states.insert((expected.0, expected.1["t"].len(), expected.1["w"].len()));
    }
    assert!(compared > 400 && states.len() > 5, "{compared} {states:?}");
}

/// Transactions of a few pages each, so that there are many states to end in.
const SMALL: &str = "
    PRAGMA wal_checkpoint(FULL); PRAGMA wal_autocheckpoint = 0;
    INSERT INTO t VALUES (1, 2, 3); INSERT INTO t VALUES (zeroblob(2000), 'x', NULL);
    DELETE FROM w WHERE k % 2 = 0; UPDATE t SET b = 'changed' WHERE rowid % 3 = 0;
    INSERT INTO w VALUES (-1, 'j', 'v'); DELETE FROM t WHERE rowid % 4 = 0;
    INSERT INTO t VALUES (4, 5, 6); DELETE FROM w WHERE k % 3 = 0;";

#[test]
fn damaged_wals() {
    damaged("log-damaged", 1, SMALL);
}

#[test]
fn damaged_wals_that_shrink_the_database() {
    let change = format!(
        "{SMALL} DELETE FROM t WHERE rowid % 2 = 0; VACUUM; INSERT INTO t VALUES (7, 8, 9);"
    );
    damaged("log-shrunk", 2, &change);
}

/// What SQLite does with odd WALs, so that our choices are known to be its own.
#[test]
fn odd_wals() {
    let path = directory("log-odd").join("a.db");
    let connection = build(&path, 512, 0, 60, true);
    connection.execute_batch(SMALL).unwrap();
    let (database, wal) = files(&path);
    let copy = path.with_file_name("b.db");
    let both = |database: &[u8], wal: &[u8]| {
        let expected = recovered(&copy, database, wal);
        assert!(ours(database, wal).ok() == expected);
        expected
    };
    let newest = both(&database, &wal);
    assert!(newest.is_some() && both(&database, &wal[..32]) != newest);
    // The WAL counts even when the header says there is none.
    let mut rollback = database.clone();
    rollback[18..20].fill(1);
    assert!(both(&rollback, &wal) == newest);
    // Another version is an error to both.
    let mut other = wal.clone();
    other[7] ^= 1;
    let sum = Checksum::default().over(other[3] & 1 == 1, &other[..24]);
    seal(&mut other[24..], sum);
    assert!(both(&database, &other).is_none());

    // An empty database makes the WAL a leftover.
    std::fs::write(&copy, []).unwrap();
    std::fs::write(copy.with_extension("db-wal"), &wal).unwrap();
    let empty = Connection::open(&copy).unwrap();
    assert!(select(&empty, "SELECT * FROM sqlite_schema").is_empty());
    let storage = MemoryStorage::new();
    storage.write(Role::Wal, 0, &wal).unwrap();
    assert!(Reader::open(storage).unwrap().is_none());
}
