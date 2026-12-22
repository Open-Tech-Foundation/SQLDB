//! Snapshots, transactions, spilling, checkpoints and the WAL's life, without
//! power cuts: those are in `otf-sqldb-sim`.
#![allow(
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use otf_sqldb_format::{PageNumber, Record, Value, WalHeader, write_record};
use otf_sqldb_storage::{
    Cursor, Database, Durability, Error, Lock, LockMode, MemoryStorage, Options, Reader, Result,
    Role, Source, Storage, Transaction,
};

mod common;

const ROOT: PageNumber = PageNumber::MIN;
const NOW: Duration = Duration::ZERO;
const LONG: Duration = Duration::from_secs(20);

fn options(change: impl FnOnce(&mut Options)) -> Options {
    let mut options = Options::default();
    options.page_size = 512;
    change(&mut options);
    options
}

/// Counts syncs and can take its time over them, or fail.
#[derive(Default)]
struct Watched {
    inner: MemoryStorage,
    syncs: AtomicU64,
    slow: bool,
    fail: AtomicBool,
    /// Only syncs of the database file fail.
    fail_database: AtomicBool,
    /// Writes to the WAL succeed, and say that they did not.
    deny: AtomicBool,
}

impl Storage for Watched {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        self.inner.read(file, at, into)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        self.inner.size(file)
    }
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        self.inner.write(file, at, bytes)?;
        if file == Role::Wal && self.deny.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("planned").into());
        }
        Ok(())
    }
    fn sync(&self, file: Role) -> Result<()> {
        self.syncs.fetch_add(1, Ordering::Relaxed);
        if self.slow {
            std::thread::sleep(Duration::from_millis(3));
        }
        if self.fail.load(Ordering::Relaxed)
            || file == Role::Database && self.fail_database.load(Ordering::Relaxed)
        {
            return Err(std::io::Error::other("planned").into());
        }
        self.inner.sync(file)
    }
    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        self.inner.truncate(file, size)
    }
    fn remove(&self, file: Role) -> Result<()> {
        self.inner.remove(file)
    }
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        self.inner.lock(lock, mode)
    }
}

fn record(value: i64, size: usize) -> Vec<u8> {
    // As the schema's, so that the check accepts page 1: rows of views.
    write_record(&[
        Value::Text(b"view"),
        Value::Integer(value),
        Value::Text(b"t"),
        Value::Integer(0),
        Value::Blob(&vec![0xab; size]),
    ])
}

fn put<S: Storage>(transaction: &mut Transaction<'_, S>, row: i64, value: i64, size: usize) {
    transaction
        .put_row(ROOT, row, &record(value, size))
        .unwrap();
}

/// The rows of the table on page 1 with their values.
fn rows<S: Source>(source: &S) -> Vec<(i64, i64)> {
    let mut cursor = Cursor::on_table(source, ROOT);
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        let bytes = cursor.record().unwrap().unwrap();
        let value = Record::parse(&bytes).unwrap().values().nth(1);
        let Some(Ok(Value::Integer(value))) = value else {
            panic!("a row that was not written here")
        };
        found.push((cursor.rowid().unwrap().unwrap(), value));
        drop(bytes);
        on = cursor.forward().unwrap();
    }
    found
}

fn commit<S: Storage>(database: &Database<S>, row: i64, value: i64) {
    let mut transaction = database.write(LONG).unwrap();
    put(&mut transaction, row, value, 10);
    transaction.commit().unwrap();
}

#[test]
fn a_new_database() {
    for page_size in [512, 4096, 65536] {
        let file = MemoryStorage::new();
        let new = options(|options| options.page_size = page_size);
        let database = Database::open(file.another(), new).unwrap();
        assert_eq!(database.read().header().page_size, page_size);
        assert_eq!(rows(&database.read()), []);
        commit(&database, 1, 2);
        assert_eq!(rows(&database.read()), [(1, 2)]);
        assert!(database.close().unwrap());
        // Now the file alone is the database.
        assert_eq!(file.size(Role::Wal).unwrap(), None);
        let reader = Reader::open(file.another()).unwrap().unwrap();
        assert_eq!(
            (rows(&reader), reader.check(5).unwrap()),
            (vec![(1, 2)], vec![])
        );
        // An existing one keeps its page size.
        let database = Database::open(file.another(), options(|_| ())).unwrap();
        assert_eq!(database.read().header().page_size, page_size);
    }
    let wrong = options(|options| options.page_size = 1000);
    assert!(Database::open(MemoryStorage::new(), wrong).is_err());
}

#[test]
fn what_is_beside_no_database() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 1, 2);
    drop(database);
    // A WAL without its database, and a first page that was never written.
    file.truncate(Role::Database, 0).unwrap();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), []);
    commit(&database, 3, 4);
    drop(database);
    // Zeros with a WAL that has everything is not a new database.
    file.write(Role::Database, 0, &[0; 512]).unwrap();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), [(3, 4)]);
    assert!(database.close().unwrap());
    // Beside no database, a journal is a leftover too.
    file.truncate(Role::Database, 0).unwrap();
    file.write(Role::Journal, 0, &[0xd9; 512]).unwrap();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(file.size(Role::Journal).unwrap(), None);
    assert_eq!(rows(&database.read()), []);
}

#[test]
fn what_is_not_opened() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    let second = Database::open(file.another(), options(|_| ()));
    assert!(matches!(second, Err(Error::Busy)));
    assert!(database.close().unwrap());
    for (at, value, expected) in [
        (55, 2, "read-only: the file uses auto_vacuum"),
        (47, 1, "read-only: the file has an old"),
    ] {
        let mut before = [0];
        file.read(Role::Database, at, &mut before).unwrap();
        file.write(Role::Database, at, &[value]).unwrap();
        let error = Database::open(file.another(), options(|_| ())).unwrap_err();
        assert!(error.to_string().starts_with(expected), "{error}");
        file.write(Role::Database, at, &before).unwrap();
    }
    assert!(Database::open(file, options(|_| ())).is_ok());
}

#[test]
fn a_snapshot_stays() {
    let database = Database::open(
        MemoryStorage::new(),
        options(|options| options.cache = 1024),
    )
    .unwrap();
    commit(&database, 1, 1);
    let first = database.read();
    let copy = first.clone();
    let mut transaction = database.write(NOW).unwrap();
    put(&mut transaction, 1, 2, 10);
    // Not before it is committed.
    assert_eq!(rows(&*transaction), [(1, 2)]);
    assert_eq!(rows(&database.read()), [(1, 1)]);
    transaction.commit().unwrap();
    let second = database.read();
    commit(&database, 1, 3);
    for _ in 0..2 {
        assert_eq!((rows(&first), rows(&second)), (vec![(1, 1)], vec![(1, 2)]));
        assert_eq!(rows(&database.read()), [(1, 3)]);
        // Older snapshots are in the way.
        assert!(!database.checkpoint(NOW).unwrap());
    }
    drop((first, second));
    assert!(!database.checkpoint(NOW).unwrap());
    drop(copy);
    let current = database.read();
    assert!(database.checkpoint(NOW).unwrap());
    commit(&database, 1, 4);
    assert_eq!(rows(&current), [(1, 3)]);
    assert_eq!(rows(&database.read()), [(1, 4)]);
    assert!(!database.checkpoint(NOW).unwrap());
    // It waits if it is let.
    std::thread::scope(|scope| {
        let checkpoint = scope.spawn(|| database.checkpoint(LONG));
        std::thread::sleep(Duration::from_millis(20));
        drop(current);
        assert!(checkpoint.join().unwrap().unwrap());
    });
}

#[test]
fn nothing_is_left_of_what_was_undone() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|options| options.cache = 2048)).unwrap();
    commit(&database, 1, 1);
    let mut transaction = database.write(NOW).unwrap();
    for row in 0..200 {
        put(&mut transaction, row, 9, 300);
    }
    assert!(file.size(Role::Wal).unwrap().unwrap() > 50_000);
    drop(transaction);
    assert_eq!(rows(&database.read()), [(1, 1)]);
    commit(&database, 2, 2);
    drop(database);
    let database = Database::open(file, options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), [(1, 1), (2, 2)]);
    assert_eq!(database.read().check(5).unwrap(), []);
}

#[test]
fn a_transaction_larger_than_memory() {
    let file = MemoryStorage::new();
    let small = options(|options| options.cache = 8 * 512);
    let database = Database::open(file.another(), small).unwrap();
    let mut transaction = database.write(NOW).unwrap();
    for row in 0..2000 {
        put(&mut transaction, row * 7919 % 2000, row, 100);
        assert!(transaction.changed().len() <= 8);
    }
    for row in 0..2000 {
        if row % 3 == 0 {
            assert!(transaction.remove_row(ROOT, row).unwrap());
        }
    }
    let expected = rows(&*transaction);
    assert_eq!(expected.len(), 1333);
    transaction.commit().unwrap();
    assert_eq!(rows(&database.read()), expected);
    assert_eq!(database.read().check(5).unwrap(), []);
    drop(database);
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), expected);
    assert_eq!(database.read().check(5).unwrap(), []);
}

#[test]
fn a_commit_without_changes_writes_nothing() {
    let file = Watched::default();
    let database = Database::open(&file, options(|_| ())).unwrap();
    commit(&database, 1, 1);
    let (size, syncs) = (
        file.size(Role::Wal).unwrap(),
        file.syncs.load(Ordering::Relaxed),
    );
    let mut transaction = database.write(NOW).unwrap();
    assert!(!transaction.remove_row(ROOT, 9).unwrap());
    transaction.commit().unwrap();
    assert_eq!(file.size(Role::Wal).unwrap(), size);
    assert_eq!(file.syncs.load(Ordering::Relaxed), syncs);
}

#[test]
fn writers_take_turns() {
    let database = Database::open(MemoryStorage::new(), options(|_| ())).unwrap();
    commit(&database, 1, 0);
    let base = database.read();
    let transaction = database.write(NOW).unwrap();
    assert!(matches!(database.write(NOW), Err(Error::Busy)));
    let short = Duration::from_millis(5);
    assert!(matches!(database.write(short), Err(Error::Busy)));
    let order = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for number in 0..5 {
            let (database, order) = (&database, &order);
            scope.spawn(move || {
                let _turn = database.write(LONG).unwrap();
                order.lock().unwrap().push(number);
            });
            std::thread::sleep(Duration::from_millis(15));
        }
        drop(transaction);
    });
    assert_eq!(order.into_inner().unwrap(), [0, 1, 2, 3, 4]);
    // From a snapshot, while nobody else commits.
    let mut transaction = database.write_from(&base, NOW).unwrap();
    put(&mut transaction, 1, 1, 10);
    transaction.commit().unwrap();
    let late = database.write_from(&base, LONG);
    assert!(matches!(late, Err(Error::BusySnapshot)));
    let other = Database::open(MemoryStorage::new(), options(|_| ())).unwrap();
    let foreign = database.write_from(&other.read(), LONG);
    assert!(matches!(foreign, Err(Error::BusySnapshot)));
    // Someone commits while it waits.
    let base = database.read();
    let mut transaction = database.write(NOW).unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| database.write_from(&base, LONG).map(drop));
        std::thread::sleep(Duration::from_millis(20));
        put(&mut transaction, 1, 2, 10);
        transaction.commit().unwrap();
        let result = waiting.join().unwrap();
        assert!(matches!(result, Err(Error::BusySnapshot)));
    });
}

#[test]
fn the_wal_starts_again() {
    let file = MemoryStorage::new();
    let often = options(|options| options.checkpoint_after = Some(20));
    let database = Database::open(file.another(), often).unwrap();
    let mut expected = Vec::new();
    for row in 0..500 {
        commit(&database, row, row);
        expected.push((row, row));
        assert!(file.size(Role::Wal).unwrap().unwrap() < 30 * 536);
    }
    assert_eq!(rows(&database.read()), expected);
    // It cannot while someone reads an older state, but can afterwards.
    let held = database.read();
    for row in 0..100 {
        commit(&database, row, row);
    }
    let size = file.size(Role::Wal).unwrap().unwrap();
    assert!(size > 200 * 536);
    drop(held);
    for row in 0..500 {
        commit(&database, row, row);
    }
    // It is written over, after the next checkpoint that is due.
    assert!(file.size(Role::Wal).unwrap().unwrap() < size + 30 * 536);
    // Without automatic checkpoints it only grows.
    let never = options(|options| options.checkpoint_after = None);
    drop(database);
    let database = Database::open(file.another(), never).unwrap();
    file.truncate(Role::Wal, 0).unwrap();
    for row in 0..300 {
        commit(&database, row, row);
    }
    assert!(file.size(Role::Wal).unwrap().unwrap() > 300 * 2 * 536);
    assert_eq!(database.read().check(5).unwrap(), []);
}

/// Readers that overlap all the time do not let the WAL grow for ever.
#[test]
fn the_wal_starts_again_under_readers() {
    let file = MemoryStorage::new();
    let often = options(|options| options.checkpoint_after = Some(10));
    let database = Database::open(file.another(), often).unwrap();
    commit(&database, 0, 0);
    let stop = AtomicBool::new(false);
    let largest = std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let _snapshot = database.read();
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        let mut largest = 0;
        for row in 0..500 {
            commit(&database, row % 50, row);
            largest = largest.max(file.size(Role::Wal).unwrap().unwrap());
        }
        stop.store(true, Ordering::Relaxed);
        largest
    });
    assert!(largest < 250 * 536, "{largest}");
}

#[test]
fn closing_with_a_snapshot_loses_nothing() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 1, 1);
    let reader = database.read();
    assert!(!database.close().unwrap());
    assert_eq!(rows(&reader), [(1, 1)]);
    // It still has the database.
    let second = Database::open(file.another(), options(|_| ()));
    assert!(matches!(second, Err(Error::Busy)));
    drop(reader);
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), [(1, 1)]);
}

#[test]
fn commits_that_wait_together_share_a_sync() {
    let file = Watched {
        slow: true,
        ..Watched::default()
    };
    let never = options(|options| options.checkpoint_after = None);
    let database = Database::open(&file, never).unwrap();
    let before = file.syncs.load(Ordering::Relaxed);
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let database = &database;
            scope.spawn(move || {
                for count in 0..20 {
                    commit(database, thread, count);
                    // Its own commits are seen at once.
                    assert!(rows(&database.read()).contains(&(thread, count)));
                }
            });
        }
    });
    let syncs = file.syncs.load(Ordering::Relaxed) - before;
    assert!(syncs < 160 / 2, "{syncs}");
    let expected: Vec<_> = (0..8).map(|thread| (thread, 19)).collect();
    assert_eq!(rows(&database.read()), expected);
}

#[test]
fn normal_commits_do_not_sync() {
    let file = Watched::default();
    let normal = options(|options| {
        options.durability = Durability::Normal;
        options.checkpoint_after = None;
    });
    let database = Database::open(&file, normal).unwrap();
    commit(&database, 1, 0);
    let before = file.syncs.load(Ordering::Relaxed);
    for value in 0..50 {
        commit(&database, 1, value);
        assert_eq!(rows(&database.read()), [(1, value)]);
    }
    assert_eq!(file.syncs.load(Ordering::Relaxed), before);
    assert!(database.checkpoint(NOW).unwrap());
    // The WAL first, then the database.
    assert_eq!(file.syncs.load(Ordering::Relaxed), before + 2);
}

#[test]
fn after_a_failed_sync() {
    let file = Watched::default();
    let database = Database::open(&file, options(|_| ())).unwrap();
    commit(&database, 1, 1);
    file.fail.store(true, Ordering::Relaxed);
    let mut transaction = database.write(NOW).unwrap();
    put(&mut transaction, 1, 2, 10);
    assert!(matches!(transaction.commit(), Err(Error::Io(_))));
    file.fail.store(false, Ordering::Relaxed);
    // Reading goes on, without what was not committed. Writing does not.
    assert_eq!(rows(&database.read()), [(1, 1)]);
    assert!(matches!(database.write(LONG), Err(Error::Stopped)));
    assert!(matches!(database.checkpoint(LONG), Err(Error::Stopped)));
    drop(database);
    let database = Database::open(&file, options(|_| ())).unwrap();
    commit(&database, 1, 3);
    assert_eq!(rows(&database.read()), [(1, 3)]);
}

#[test]
fn after_a_failed_sync_of_the_database() {
    let file = Watched::default();
    let database = Database::open(&file, options(|_| ())).unwrap();
    commit(&database, 1, 1);
    file.fail_database.store(true, Ordering::Relaxed);
    assert!(matches!(database.checkpoint(NOW), Err(Error::Io(_))));
    file.fail_database.store(false, Ordering::Relaxed);
    // To try again could succeed without the disk having anything.
    assert!(matches!(database.checkpoint(NOW), Err(Error::Stopped)));
    assert_eq!(rows(&database.read()), [(1, 1)]);
}

#[test]
fn a_commit_that_failed_is_cut_off() {
    let file = Watched::default();
    let database = Database::open(&file, options(|_| ())).unwrap();
    commit(&database, 1, 1);
    file.deny.store(true, Ordering::Relaxed);
    let mut transaction = database.write(NOW).unwrap();
    put(&mut transaction, 1, 2, 10);
    assert!(matches!(transaction.commit(), Err(Error::Io(_))));
    file.deny.store(false, Ordering::Relaxed);
    // Writing can go on, and a program that ends here leaves no trace of it.
    assert!(database.write(NOW).is_ok());
    let left = Reader::open(file.inner.another()).unwrap().unwrap();
    assert_eq!(rows(&left), [(1, 1)]);
    commit(&database, 2, 2);
    assert_eq!(rows(&database.read()), [(1, 1), (2, 2)]);
}

#[test]
fn each_wal_has_other_salts() {
    let file = MemoryStorage::new();
    let header = || {
        let mut bytes = [0; WalHeader::SIZE];
        file.read(Role::Wal, 0, &mut bytes).unwrap();
        WalHeader::parse(&bytes).unwrap().unwrap()
    };
    let mut database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 1, 1);
    for round in 0..4 {
        let before = header();
        if round % 2 == 0 {
            assert!(database.checkpoint(NOW).unwrap());
        } else {
            drop(database);
            database = Database::open(file.another(), options(|_| ())).unwrap();
        }
        commit(&database, 1, round);
        let after = header();
        assert_eq!(after.salts.0, before.salts.0.wrapping_add(1));
        assert_ne!(after.salts.1, before.salts.1);
        assert_eq!(after.checkpoint, before.checkpoint + 1);
    }
}

#[test]
fn bytes_after_the_last_page_are_cut_off() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert!(database.close().unwrap());
    file.write(Role::Database, 512, &[7; 1200]).unwrap();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 1, 1);
    assert!(database.close().unwrap());
    assert_eq!(file.size(Role::Database).unwrap(), Some(512));
}

#[test]
fn the_first_commit_switches_a_file_to_wal() {
    let file = MemoryStorage::new();
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 1, 1);
    commit(&database, 2, 2);
    assert!(database.close().unwrap());
    file.write(Role::Database, 18, &[1, 1]).unwrap();
    let mode = || {
        let mut bytes = [0; 2];
        file.read(Role::Database, 18, &mut bytes).unwrap();
        bytes
    };
    // Neither reading does, nor what is undone.
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert!(!database.read().header().wal);
    let mut transaction = database.write(NOW).unwrap();
    put(&mut transaction, 3, 3, 10);
    drop(transaction);
    assert!(database.close().unwrap());
    assert_eq!((mode(), file.size(Role::Wal).unwrap()), ([1, 1], None));
    // It is in the WAL first, with the rest of the commit.
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    commit(&database, 3, 3);
    assert!(database.read().header().wal);
    assert_eq!(mode(), [1, 1]);
    drop(database);
    let reader = Reader::open(file.another()).unwrap().unwrap();
    assert_eq!((rows(&reader).len(), reader.header().wal), (3, true));
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert!(database.close().unwrap());
    assert_eq!(mode(), [2, 2]);
}

/// Money moved between accounts: every snapshot has the same sum, whatever
/// writers and checkpoints do meanwhile.
#[test]
fn threads() {
    const ACCOUNTS: i64 = 30;
    for durability in [Durability::Full, Durability::Normal] {
        let file = MemoryStorage::new();
        let busy = options(|options| {
            options.durability = durability;
            options.cache = 4 * 512;
            options.checkpoint_after = Some(15);
        });
        let database = Database::open(file.another(), busy).unwrap();
        let mut transaction = database.write(NOW).unwrap();
        for account in 0..ACCOUNTS {
            put(&mut transaction, account, 100, 60);
        }
        transaction.commit().unwrap();
        let stop = AtomicBool::new(false);
        let sum = |rows: &[(i64, i64)]| rows.iter().map(|(_, value)| value).sum::<i64>();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let snapshot = database.read();
                        let found = rows(&snapshot);
                        assert_eq!(found.len() as i64, ACCOUNTS);
                        assert_eq!(sum(&found), 100 * ACCOUNTS);
                        std::thread::yield_now();
                        assert_eq!(rows(&snapshot), found);
                    }
                });
            }
            let writers: Vec<_> = (1..4_i64)
                .map(|seed| {
                    let database = &database;
                    scope.spawn(move || {
                        for step in 0..400 {
                            let from = (step * seed * 7) % ACCOUNTS;
                            let to = (step * 11 + seed) % ACCOUNTS;
                            if from == to {
                                continue;
                            }
                            let mut transaction = database.write(LONG).unwrap();
                            let now = rows(&*transaction);
                            let value = |account: i64| now[account as usize].1;
                            let size = (step as usize * 37) % 700;
                            put(&mut transaction, from, value(from) - 1, size);
                            put(&mut transaction, to, value(to) + 1, 60);
                            if step % 10 != 0 {
                                transaction.commit().unwrap();
                            }
                        }
                    })
                })
                .collect();
            for _ in 0..50 {
                database.checkpoint(LONG).unwrap();
                std::thread::sleep(Duration::from_millis(1));
            }
            let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
            stop.store(true, Ordering::Relaxed);
            assert!(results.iter().all(std::result::Result::is_ok));
        });
        assert_eq!(database.read().check(5).unwrap(), []);
        assert!(database.close().unwrap());
        let reader = Reader::open(file).unwrap().unwrap();
        assert_eq!(sum(&rows(&reader)), 100 * ACCOUNTS);
    }
}

#[test]
fn a_large_transaction_writes_over_its_own_frames() {
    let file = MemoryStorage::new();
    let small = options(|options| options.cache = 8 * 512);
    let database = Database::open(file.another(), small).unwrap();
    commit(&database, 1, 1);
    let before = file.size(Role::Wal).unwrap().unwrap();
    let mut transaction = database.write(NOW).unwrap();
    // Far apart each time, so that every page is moved to the WAL often.
    for step in 0..4000 {
        put(&mut transaction, step * 77 % 401, step, 60);
    }
    transaction.commit().unwrap();
    let found = rows(&database.read());
    assert_eq!(found.len(), 401);
    assert!(database.read().check(3).unwrap().is_empty());
    let frames = (file.size(Role::Wal).unwrap().unwrap() - before) / (512 + 24);
    let pages = u64::from(database.read().pages());
    // Once for each page, and once more for the one with the commit.
    assert!(frames <= pages + 1, "{frames} frames, {pages} pages");
    // Whoever comes next finds every checksum right.
    drop(database);
    let database = Database::open(file.another(), options(|_| ())).unwrap();
    assert_eq!(rows(&database.read()), found);
}
