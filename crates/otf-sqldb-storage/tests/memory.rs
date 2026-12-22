//! Locks and limits of the in-memory storage. Its reading and writing are
//! checked by `otf-sqldb-sim`'s contract.

use LockMode::{Exclusive, Shared, Unlocked};
use otf_sqldb_storage::{Lock, LockMode, MemoryStorage, Role, Storage};

#[test]
fn locks_exclude_other_handles() {
    let one = MemoryStorage::new();
    let two = one.another();
    let lock = |storage: &MemoryStorage, mode| storage.lock(Lock::Writer, mode).unwrap();
    assert!(lock(&one, Shared) && lock(&two, Shared));
    assert!(!lock(&one, Exclusive), "another reader is in the way");
    assert!(!lock(&two, Exclusive), "and the first kept its lock");
    assert!(lock(&two, Unlocked));
    assert!(
        lock(&one, Exclusive),
        "a handle's own lock is not in its way"
    );
    assert!(!lock(&two, Shared));
    assert!(
        two.lock(Lock::Readers(0), Exclusive).unwrap(),
        "another lock"
    );
    assert!(lock(&one, Shared) && lock(&two, Shared), "downgraded");
}

#[test]
fn dropping_a_handle_releases_its_locks() {
    let one = MemoryStorage::new();
    let two = one.another();
    assert!(one.lock(Lock::Whole, Exclusive).unwrap());
    assert!(!two.lock(Lock::Whole, Shared).unwrap());
    drop(one);
    assert!(two.lock(Lock::Whole, Exclusive).unwrap());
}

#[test]
fn handles_share_the_files() {
    let one = MemoryStorage::new();
    one.write(Role::Database, 0, b"x").unwrap();
    assert_eq!(one.another().size(Role::Database).unwrap(), Some(1));
    assert_eq!(MemoryStorage::new().size(Role::Database).unwrap(), None);
}

#[test]
fn impossible_sizes_are_errors() {
    let storage = MemoryStorage::new();
    assert!(storage.write(Role::Wal, u64::MAX, b"x").is_err());
    assert!(storage.write(Role::Wal, u64::MAX / 2, b"x").is_err());
    assert!(storage.truncate(Role::Wal, u64::MAX / 2).is_err());
    assert_eq!(storage.read(Role::Wal, u64::MAX, &mut [0; 4]).unwrap(), 0);
}
