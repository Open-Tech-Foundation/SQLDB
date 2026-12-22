use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};

use otf_sqldb_storage::{Lock, LockMode, MemoryStorage, Result, Role, Storage};

use crate::{Faults, FileId, Files, Kind, Log, Op};

/// SQLDB storage that records every change, for [`Log::image`], and fails on
/// request, by its [`faults`](Self::faults).
#[derive(Debug, Default)]
pub struct SimStorage {
    inner: MemoryStorage,
    log: Mutex<Log>,
    /// What to fail.
    pub faults: Faults,
}

fn id(role: Role) -> FileId {
    FileId(match role {
        Role::Database => 0,
        Role::Wal => 1,
        Role::Journal => 2,
    })
}

fn index(at: u64) -> Result<usize> {
    usize::try_from(at).map_err(|_| io::Error::from(io::ErrorKind::FileTooLarge).into())
}

impl SimStorage {
    /// Storage holding these files, as after a restart. They count as durable.
    ///
    /// # Errors
    ///
    /// When the files do not fit in memory.
    pub fn restart(files: &Files) -> Result<Self> {
        let new = Self::default();
        for role in Role::ALL {
            if let Some(bytes) = files.get(&id(role)) {
                new.inner.write(role, 0, bytes)?;
            }
        }
        // The log starts from an empty disk, so it holds these as well.
        for (file, bytes) in files {
            new.record(Op::Write {
                file: *file,
                at: 0,
                bytes: bytes.clone(),
            });
            new.record(Op::Sync(*file));
        }
        Ok(new)
    }

    /// Everything done so far.
    #[must_use]
    pub fn log(&self) -> Log {
        self.lock_log().clone()
    }

    /// Notes something outside the disk, such as a commit being acknowledged.
    pub fn mark(&self, number: u64) {
        self.record(Op::Mark(number));
    }

    fn lock_log(&self) -> MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, op: Op) {
        self.lock_log().ops.push(op);
    }

    /// After a failed sync the system may drop what it could not write, and
    /// still show it to programs. A later sync then has nothing to do. So this
    /// takes it out of the log, and leaves it readable.
    fn forget(&self, lost: FileId) {
        let mut log = self.lock_log();
        let synced = log.ops.iter().rposition(|op| *op == Op::Sync(lost));
        let mut index = 0_usize;
        log.ops.retain(|op| {
            let pending = synced.is_none_or(|synced| index > synced);
            index = index.saturating_add(1);
            let on_it = match op {
                Op::Write { file, .. } | Op::Truncate { file, .. } => *file == lost,
                Op::Create(file) | Op::Remove(file) => *file == lost,
                Op::Sync(_) | Op::SyncDirectory | Op::Mark(_) => false,
            };
            !(pending && on_it)
        });
    }

    fn check(&self, kind: Kind) -> Result<()> {
        if self.faults.check(kind) {
            return Err(io::Error::other(format!("planned fault: {kind:?}")).into());
        }
        Ok(())
    }
}

impl Storage for SimStorage {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        self.check(Kind::Read)?;
        self.inner.read(file, at, into)
    }

    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        self.check(Kind::Write)?;
        self.inner.write(file, at, bytes)?;
        self.record(Op::Write {
            file: id(file),
            at: index(at)?,
            bytes: bytes.to_vec(),
        });
        Ok(())
    }

    fn sync(&self, file: Role) -> Result<()> {
        if let Err(error) = self.check(Kind::Sync) {
            self.forget(id(file));
            return Err(error);
        }
        self.inner.sync(file)?;
        self.record(Op::Sync(id(file)));
        Ok(())
    }

    fn size(&self, file: Role) -> Result<Option<u64>> {
        self.check(Kind::Read)?;
        self.inner.size(file)
    }

    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        self.check(Kind::Truncate)?;
        self.inner.truncate(file, size)?;
        self.record(Op::Truncate {
            file: id(file),
            size: index(size)?,
        });
        Ok(())
    }

    fn remove(&self, file: Role) -> Result<()> {
        self.check(Kind::Remove)?;
        self.inner.remove(file)?;
        self.record(Op::Remove(id(file)));
        Ok(())
    }

    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        self.check(Kind::Lock)?;
        self.inner.lock(lock, mode)
    }
}
