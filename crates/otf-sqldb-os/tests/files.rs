//! The file storage, on the real file system.

// clippy.toml allows these inside tests, but not in the helpers around them.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::path::PathBuf;

use otf_sqldb_os::FileStorage;
use otf_sqldb_sim::contract;
use otf_sqldb_storage::{Error, Lock, LockMode, Role, Storage};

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

#[test]
fn locks_say_they_are_not_built_yet() {
    let dir = Dir::new("locks");
    let storage = FileStorage::open(dir.db()).unwrap();
    let error = storage.lock(Lock::Whole, LockMode::Exclusive).unwrap_err();
    assert!(matches!(error, Error::Unsupported(_)));
}
