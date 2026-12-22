//! `SimStorage`, and a small commit protocol over it: the crash simulation must
//! pass a correct one and catch each way of breaking it.

// clippy.toml allows these inside tests, but not in the helpers around them.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use otf_sqldb_sim::{Disk, Fault, FileId, Files, Kind, Loss, Op, Repeat, SimStorage, contract};
use otf_sqldb_storage::{Lock, LockMode, MemoryStorage, Result, Role, Storage};

#[test]
fn every_version_keeps_the_contract() {
    for seed in 0..20 {
        contract::check(&MemoryStorage::new(), seed, 300).unwrap();
        contract::check(&SimStorage::default(), seed, 300).unwrap();
    }
}

/// Storage that breaks one rule of the trait.
struct Broken(MemoryStorage, &'static str);

impl Storage for Broken {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        let count = self.0.read(file, at, into)?;
        match self.1 {
            "short reads" => Ok(count / 2),
            "scribbles" => {
                into[count..].fill(0);
                Ok(count)
            }
            _ => Ok(count),
        }
    }
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        let end = bytes.len() - usize::from(self.1 == "loses a byte" && !bytes.is_empty());
        self.0.write(file, at, &bytes[..end])
    }
    fn sync(&self, file: Role) -> Result<()> {
        self.0.sync(file)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        let size = self.0.size(file)?;
        Ok(if self.1 == "no absence" {
            size.or(Some(0))
        } else {
            size
        })
    }
    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        if self.1 == "only shrinks" && self.0.size(file)?.unwrap_or(0) < size {
            return Ok(());
        }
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
fn the_contract_catches_broken_storage() {
    for fault in [
        "short reads",
        "scribbles",
        "loses a byte",
        "no absence",
        "only shrinks",
    ] {
        let storage = Broken(MemoryStorage::new(), fault);
        assert!(contract::check(&storage, 1, 300).is_err(), "{fault}");
    }
}

/// How the toy database below commits.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Protocol {
    Correct,
    NoLogSync,
    NoDatabaseSync,
    NoChecksum,
    AcknowledgesEarly,
}

const VALUE: usize = 3 * 512;

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(7, |sum: u64, byte| {
        sum.wrapping_mul(31).wrapping_add(u64::from(*byte))
    })
}

/// Stores one value: writes it to the log, syncs, copies it to the database,
/// syncs, and empties the log.
fn commit(storage: &SimStorage, value: u8, protocol: Protocol) -> Result<()> {
    let bytes = [value; VALUE];
    let mut entry = checksum(&bytes).to_le_bytes().to_vec();
    entry.extend(bytes);
    storage.write(Role::Wal, 0, &entry)?;
    if protocol == Protocol::AcknowledgesEarly {
        storage.mark(value.into());
    }
    if protocol != Protocol::NoLogSync {
        storage.sync(Role::Wal)?;
    }
    if protocol != Protocol::AcknowledgesEarly {
        storage.mark(value.into());
    }
    storage.write(Role::Database, 0, &bytes)?;
    if protocol != Protocol::NoDatabaseSync {
        storage.sync(Role::Database)?;
    }
    storage.truncate(Role::Wal, 0)?;
    storage.sync(Role::Wal)
}

/// The value after recovery, or `None` if the file is damaged.
fn recover(storage: &SimStorage, protocol: Protocol) -> Option<u8> {
    let mut entry = [0; VALUE + 8];
    let count = storage.read(Role::Wal, 0, &mut entry).unwrap();
    let (sum, logged) = entry.split_at(8);
    let valid = protocol == Protocol::NoChecksum || sum == checksum(logged).to_le_bytes();
    let mut value = [0; VALUE];
    if count == entry.len() && valid {
        value.copy_from_slice(logged);
    } else {
        storage.read(Role::Database, 0, &mut value).unwrap();
    }
    value
        .iter()
        .all(|byte| *byte == value[0])
        .then_some(value[0])
}

/// Cuts the power at every operation. Returns the first thing that went wrong.
fn crash_everywhere(protocol: Protocol) -> Option<String> {
    let storage = SimStorage::default();
    for value in 1..=4 {
        commit(&storage, value, protocol).unwrap();
    }
    let log = storage.log();
    let mut disk = Disk::default();
    let mut acknowledged = 0;
    for (cut, op) in log.ops.iter().enumerate() {
        disk.apply(op);
        if let Op::Mark(value) = op {
            acknowledged = *value;
        }
        let losses = [Loss::Nothing, Loss::Everything, Loss::AllButNewest];
        for loss in losses.into_iter().chain((0..40).map(Loss::Random)) {
            let after = SimStorage::restart(&disk.image(loss)).unwrap();
            let wrong = match recover(&after, protocol) {
                None => "damaged".to_owned(),
                Some(value) if u64::from(value) < acknowledged => format!("lost {acknowledged}"),
                Some(_) => continue,
            };
            return Some(format!("cut {cut}, {loss:?}: {wrong}"));
        }
    }
    None
}

#[test]
fn a_correct_protocol_survives_every_power_cut() {
    assert_eq!(crash_everywhere(Protocol::Correct), None);
}

#[test]
fn every_planted_protocol_fault_is_caught() {
    for protocol in [
        Protocol::NoLogSync,
        Protocol::NoDatabaseSync,
        Protocol::NoChecksum,
        Protocol::AcknowledgesEarly,
    ] {
        assert!(crash_everywhere(protocol).is_some(), "{protocol:?}");
    }
}

#[test]
fn each_operation_can_be_failed_in_turn() {
    let storage = SimStorage::default();
    commit(&storage, 1, Protocol::Correct).unwrap();
    let counts = Kind::ALL.map(|kind| (kind, storage.faults.count(kind)));
    assert!(counts.contains(&(Kind::Write, 2)) && counts.contains(&(Kind::Sync, 3)));
    for (kind, count) in counts {
        for nth in 0..count {
            for repeat in [Repeat::Once, Repeat::Always] {
                let storage = SimStorage::default();
                storage.faults.plan(Some(Fault { kind, nth, repeat }));
                let error = commit(&storage, 1, Protocol::Correct).unwrap_err();
                assert!(error.to_string().contains("planned fault"), "{error}");
            }
        }
    }
}

#[test]
fn a_failed_operation_changes_nothing() {
    let storage = SimStorage::default();
    storage.faults.plan(Some(Fault {
        kind: Kind::Write,
        nth: 0,
        repeat: Repeat::Once,
    }));
    storage.write(Role::Wal, 0, b"x").unwrap_err();
    assert_eq!(storage.size(Role::Wal).unwrap(), None);
    assert!(storage.log().ops.is_empty());
}

#[test]
fn restarting_keeps_the_files() {
    let files: Files = [(FileId(0), b"db".to_vec()), (FileId(2), b"j".to_vec())].into();
    let storage = SimStorage::restart(&files).unwrap();
    assert_eq!(storage.size(Role::Database).unwrap(), Some(2));
    assert_eq!(storage.size(Role::Wal).unwrap(), None);
    let log = storage.log();
    assert_eq!(log.image(log.ops.len(), Loss::Everything), files);
}
