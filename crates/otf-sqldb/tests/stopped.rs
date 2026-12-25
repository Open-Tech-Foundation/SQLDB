//! What a failed sync does to a database, and how to go on.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use otf_sqldb::{
    Connection, Database, ErrorCode, Lock, LockMode, MemoryStorage, Mode, Options, Role, Storage,
};

/// Storage whose syncs, or writes, can be made to fail.
#[derive(Debug, Default)]
struct Failing {
    inner: MemoryStorage,
    syncs: Arc<AtomicBool>,
    writes: Arc<AtomicBool>,
}

impl Failing {
    /// The same files, as another program opens them.
    fn another(&self) -> Self {
        Self {
            inner: self.inner.another(),
            syncs: Arc::clone(&self.syncs),
            writes: Arc::clone(&self.writes),
        }
    }
}

type Stored<T> = otf_sqldb_storage::Result<T>;

fn fails(switch: &AtomicBool) -> Stored<()> {
    if switch.load(Ordering::Relaxed) {
        return Err(std::io::Error::other("planted").into());
    }
    Ok(())
}

impl Storage for Failing {
    fn read(&self, role: Role, at: u64, to: &mut [u8]) -> Stored<usize> {
        self.inner.read(role, at, to)
    }
    fn write(&self, role: Role, at: u64, bytes: &[u8]) -> Stored<()> {
        fails(&self.writes)?;
        self.inner.write(role, at, bytes)
    }
    fn size(&self, role: Role) -> Stored<Option<u64>> {
        self.inner.size(role)
    }
    fn truncate(&self, role: Role, size: u64) -> Stored<()> {
        self.inner.truncate(role, size)
    }
    fn sync(&self, role: Role) -> Stored<()> {
        fails(&self.syncs)?;
        self.inner.sync(role)
    }
    fn remove(&self, role: Role) -> Stored<()> {
        self.inner.remove(role)
    }
    fn lock(&self, lock: Lock, mode: LockMode) -> Stored<bool> {
        self.inner.lock(lock, mode)
    }
}

fn open(file: &Failing) -> Database<Failing> {
    Database::open(file.another(), Options::default()).unwrap()
}

fn code<S: Storage>(connection: &mut Connection<'_, S>, sql: &str) -> Option<ErrorCode> {
    connection.execute(sql, &[]).err().map(|error| error.code())
}

fn count<S: Storage>(connection: &mut Connection<'_, S>) -> i64 {
    let mut rows = connection.query("SELECT count(*) FROM t", &[]).unwrap();
    rows.next().unwrap().unwrap().get(0).unwrap()
}

const INSERT: &str = "INSERT INTO t VALUES (1)";

#[test]
fn a_failed_sync_stops_writes_until_the_database_is_opened_again() {
    let file = Failing::default();
    let database = open(&file);
    let (mut one, mut two) = (database.connect(), database.connect());
    one.execute_script("CREATE TABLE t(a); INSERT INTO t VALUES (0)")
        .unwrap();
    assert!(!database.is_stopped());

    file.syncs.store(true, Ordering::Relaxed);
    assert_eq!(code(&mut one, INSERT), Some(ErrorCode::Io));
    file.syncs.store(false, Ordering::Relaxed);

    // Every connection is told, however often it asks, and can still read.
    assert!(database.is_stopped());
    for connection in [&mut one, &mut two] {
        for _ in 0..2 {
            assert_eq!(code(connection, INSERT), Some(ErrorCode::Stopped));
        }
        assert!(!connection.in_transaction());
        assert_eq!(count(connection), 1);
    }
    let error = two.begin(Mode::Write).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Stopped);
    assert!(error.to_string().contains("open the database again"));
    drop((one, two));

    // It is locked for as long as the stopped one is there.
    let locked = Database::open(file.another(), Options::default()).unwrap_err();
    assert_eq!(locked.code(), ErrorCode::Busy);
    assert_eq!(database.close().unwrap_err().code(), ErrorCode::Stopped);

    let database = open(&file);
    assert!(!database.is_stopped());
    let mut connection = database.connect();
    let before = count(&mut connection);
    assert!((1..=2).contains(&before), "{before}");
    assert_eq!(code(&mut connection, INSERT), None);
    assert_eq!(count(&mut connection), before + 1);
    let mut check = connection.query("PRAGMA integrity_check", &[]).unwrap();
    let found: String = check.next().unwrap().unwrap().get(0).unwrap();
    assert_eq!(found, "ok");
}

/// Busy would mean that it helps to begin again.
#[test]
fn a_transaction_from_before_is_told_that_it_stopped() {
    let file = Failing::default();
    let database = open(&file);
    let (mut one, mut two) = (database.connect(), database.connect());
    one.execute("CREATE TABLE t(a)", &[]).unwrap();
    two.execute("BEGIN", &[]).unwrap();
    assert_eq!(count(&mut two), 0);

    file.syncs.store(true, Ordering::Relaxed);
    assert_eq!(code(&mut one, INSERT), Some(ErrorCode::Io));
    file.syncs.store(false, Ordering::Relaxed);

    assert_eq!(code(&mut two, INSERT), Some(ErrorCode::Stopped));
    assert_eq!(count(&mut two), 0);
    two.execute("ROLLBACK", &[]).unwrap();
}

#[test]
fn a_failed_write_stops_nothing() {
    let file = Failing::default();
    let database = open(&file);
    let mut connection = database.connect();
    connection.execute("CREATE TABLE t(a)", &[]).unwrap();
    file.writes.store(true, Ordering::Relaxed);
    assert_eq!(code(&mut connection, INSERT), Some(ErrorCode::Io));
    file.writes.store(false, Ordering::Relaxed);
    assert!(!database.is_stopped());
    assert_eq!(code(&mut connection, INSERT), None);
    assert_eq!(count(&mut connection), 1);
}
