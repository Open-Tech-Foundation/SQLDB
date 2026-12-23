//! The file storage, on the real file system.

// clippy.toml allows these inside tests, but not in the helpers around them.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb_os::FileStorage;
use otf_sqldb_sim::contract;
use otf_sqldb_storage::{Database, Error, Lock, LockMode, Options, Role, Source, Storage};

/// A directory that is removed at the end.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("otf-sqldb-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn db(&self) -> PathBuf {
        self.0.join("a.db")
    }
    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn files_keep_the_contract() {
    for seed in 0..5 {
        let dir = Dir::new(&format!("contract-{seed}"));
        let storage = FileStorage::open(dir.db()).unwrap();
        contract::check(&storage, seed, 100).unwrap();
    }
}

#[test]
fn files_have_the_names_sqlite_uses_and_appear_when_written() {
    let dir = Dir::new("names");
    let storage = FileStorage::open(dir.db()).unwrap();
    assert_eq!(dir.names(), ["a.db"]);
    storage.write(Role::Wal, 0, b"w").unwrap();
    storage.write(Role::Journal, 0, b"j").unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-journal", "a.db-wal"]);
    storage.remove(Role::Journal).unwrap();
    storage.sync(Role::Journal).unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-wal"]);
}

#[test]
fn existing_files_are_opened_as_they_are() {
    let dir = Dir::new("existing");
    std::fs::write(dir.db(), b"kept").unwrap();
    std::fs::write(dir.0.join("a.db-wal"), b"log").unwrap();
    let storage = FileStorage::open(dir.db()).unwrap();
    let mut bytes = [0; 8];
    assert_eq!(storage.read(Role::Database, 1, &mut bytes).unwrap(), 3);
    assert_eq!(&bytes[..3], b"ept");
    assert_eq!(storage.size(Role::Wal).unwrap(), Some(3));
    assert_eq!(storage.size(Role::Journal).unwrap(), None);
}

#[test]
fn a_missing_directory_is_an_error() {
    let dir = Dir::new("missing");
    assert!(FileStorage::open(dir.0.join("no/a.db")).is_err());
}

fn locked(storage: &FileStorage) -> bool {
    storage.lock(Lock::Whole, LockMode::Exclusive).unwrap()
}

#[test]
fn one_storage_at_a_time_has_the_lock() {
    let dir = Dir::new("lock");
    let first = FileStorage::open(dir.db()).unwrap();
    let second = FileStorage::open(dir.db()).unwrap();
    assert!(locked(&first));
    assert!(locked(&first), "again");
    assert!(!locked(&second));
    // Giving up what it does not have changes nothing.
    assert!(second.lock(Lock::Whole, LockMode::Unlocked).unwrap());
    assert!(!locked(&second));
    assert!(first.lock(Lock::Whole, LockMode::Unlocked).unwrap());
    assert!(locked(&second));
    assert!(!locked(&first));
    drop(second);
    assert!(locked(&first));
}

/// Takes the lock in another program and says so. The tests below run this one
/// again, by itself.
#[test]
fn in_another_program() {
    let Some(path) = std::env::var_os("OTF_SQLDB_LOCK") else {
        return;
    };
    let storage = FileStorage::open(path).unwrap();
    println!("<{}>", locked(&storage));
    // Holds it until it is told to end.
    let _ = std::io::stdin().read_line(&mut String::new());
}

fn another_program_can_lock(path: &Path) -> bool {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["in_another_program", "--exact", "--nocapture"])
        .env("OTF_SQLDB_LOCK", path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{said}");
    assert!(
        said.contains("<true>") || said.contains("<false>"),
        "{said}"
    );
    said.contains("<true>")
}

#[test]
fn another_program_is_kept_out_until_the_end() {
    let dir = Dir::new("lock-program");
    let first = FileStorage::open(dir.db()).unwrap();
    assert!(another_program_can_lock(&dir.db()));
    assert!(locked(&first));
    assert!(!another_program_can_lock(&dir.db()));
    // Closing another handle to the file would drop the lock on Linux.
    let second = FileStorage::open(dir.db()).unwrap();
    assert!(!locked(&second));
    drop(second);
    assert!(!another_program_can_lock(&dir.db()));
    drop(first);
    assert!(another_program_can_lock(&dir.db()));
}

#[test]
fn a_lock_can_be_had_once_another_program_ends() {
    let dir = Dir::new("lock-again");
    let storage = FileStorage::open(dir.db()).unwrap();
    let mut other = Command::new(std::env::current_exe().unwrap())
        .args(["in_another_program", "--exact", "--nocapture"])
        .env("OTF_SQLDB_LOCK", dir.db())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = BufReader::new(other.stdout.take().unwrap());
    let mut lines = output.lines().map(Result::unwrap);
    assert!(lines.any(|line| line.contains("<true>")));
    assert!(!locked(&storage));
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(locked(&storage));
}

/// Files in a directory that this program has open.
#[cfg(target_os = "linux")]
fn open_in(dir: &Dir) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.unwrap().path()).ok())
        .filter(|path| path.starts_with(&dir.0))
        .count()
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_is_opened_once_and_closed_with_the_last_storage() {
    let dir = Dir::new("lock-handles");
    let first = FileStorage::open(dir.db()).unwrap();
    first.write(Role::Wal, 0, b"wal").unwrap();
    let second = FileStorage::open(dir.db()).unwrap();
    assert!(locked(&second));
    assert_eq!(open_in(&dir), 2);
    drop(first);
    assert_eq!(open_in(&dir), 2);
    second.remove(Role::Wal).unwrap();
    assert_eq!(open_in(&dir), 1);
    drop(second);
    assert_eq!(open_in(&dir), 0);
}

/// Everyone goes on until all have had the lock, however the system shares out
/// its time. One that is never given back runs into the deadline.
#[test]
fn threads_that_open_and_close_never_free_the_lock_of_another() {
    let dir = Dir::new("lock-threads");
    let owners = AtomicU32::new(0);
    let done = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(60);
    let in_time = || assert!(Instant::now() < deadline, "the lock was never free");
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let mut taken = false;
                while !taken || !done.load(Ordering::SeqCst) {
                    in_time();
                    let storage = FileStorage::open(dir.db()).unwrap();
                    if locked(&storage) {
                        assert_eq!(owners.fetch_add(1, Ordering::SeqCst), 0);
                        taken = true;
                        owners.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            });
        }
        let mut checked = 0;
        while checked < 10 {
            in_time();
            let storage = FileStorage::open(dir.db()).unwrap();
            if locked(&storage) {
                assert_eq!(owners.fetch_add(1, Ordering::SeqCst), 0);
                assert!(!another_program_can_lock(&dir.db()));
                owners.fetch_sub(1, Ordering::SeqCst);
                checked += 1;
            }
        }
        done.store(true, Ordering::SeqCst);
    });
    assert!(locked(&FileStorage::open(dir.db()).unwrap()));
}

#[test]
fn what_changed_before_the_lock_is_seen_after_it() {
    let dir = Dir::new("lock-stale");
    std::fs::write(dir.0.join("a.db-journal"), b"old").unwrap();
    let storage = FileStorage::open(dir.db()).unwrap();
    std::fs::write(dir.0.join("a.db-wal"), b"new").unwrap();
    std::fs::remove_file(dir.0.join("a.db-journal")).unwrap();
    assert!(locked(&storage));
    assert_eq!(storage.size(Role::Wal).unwrap(), Some(3));
    assert_eq!(storage.size(Role::Journal).unwrap(), None);
}

#[test]
fn a_database_that_was_removed_is_not_locked() {
    let dir = Dir::new("lock-gone");
    let storage = FileStorage::open(dir.db()).unwrap();
    std::fs::rename(dir.db(), dir.0.join("b.db")).unwrap();
    let error = storage.lock(Lock::Whole, LockMode::Exclusive).unwrap_err();
    assert!(error.to_string().contains("moved"), "{error}");
    // Nor does it keep the lock.
    let moved = FileStorage::open(dir.0.join("b.db")).unwrap();
    assert!(locked(&moved));
}

#[cfg(unix)]
#[test]
fn a_link_leads_to_the_same_files() {
    let dir = Dir::new("lock-link");
    std::fs::create_dir(dir.0.join("far")).unwrap();
    let target = dir.0.join("far/a.db");
    let first = FileStorage::open(&target).unwrap();
    std::os::unix::fs::symlink(&target, dir.db()).unwrap();
    let second = FileStorage::open(dir.db()).unwrap();
    assert!(locked(&first));
    assert!(!locked(&second));
    first.write(Role::Wal, 0, b"wal").unwrap();
    drop(first);
    assert!(locked(&second));
    assert_eq!(second.size(Role::Wal).unwrap(), Some(3));
}

#[test]
fn sharing_says_it_is_not_built_yet() {
    let dir = Dir::new("lock-shared");
    let storage = FileStorage::open(dir.db()).unwrap();
    for (lock, mode) in [
        (Lock::Whole, LockMode::Shared),
        (Lock::Writer, LockMode::Exclusive),
        (Lock::Readers(0), LockMode::Shared),
    ] {
        let error = storage.lock(lock, mode).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)));
        assert!(storage.lock(lock, LockMode::Unlocked).unwrap());
    }
}

#[test]
fn a_database_in_a_file() {
    let dir = Dir::new("database");
    let open = || Database::open(FileStorage::open(dir.db()).unwrap(), Options::default());
    let database = open().unwrap();
    assert!(matches!(open(), Err(Error::Busy)));
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let root = transaction.create_table().unwrap();
    transaction.commit().unwrap();
    // Not closed, so what was committed is in the WAL.
    drop(database);
    assert_eq!(dir.names(), ["a.db", "a.db-wal"]);
    let database = open().unwrap();
    assert_eq!(database.read().pages(), root.get());
    assert!(database.close().unwrap());
    assert_eq!(dir.names(), ["a.db"]);
}
