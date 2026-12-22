use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::{Error, Lock, LockMode, Result, Role, Storage};

/// A database held in memory. It is gone when the last handle is dropped.
///
/// ```
/// use otf_sqldb_storage::{MemoryStorage, Role, Storage};
///
/// let storage = MemoryStorage::new();
/// storage.write(Role::Database, 2, b"hi")?;
/// let mut bytes = [9; 8];
/// assert_eq!(storage.read(Role::Database, 0, &mut bytes)?, 4);
/// assert_eq!(&bytes[..4], b"\0\0hi");
/// # Ok::<(), otf_sqldb_storage::Error>(())
/// ```
#[derive(Debug)]
pub struct MemoryStorage {
    shared: Arc<Shared>,
    /// Which handle this is: locks belong to a handle.
    id: u64,
}

#[derive(Debug, Default)]
struct Shared {
    next_id: AtomicU64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    files: BTreeMap<Role, Vec<u8>>,
    locks: BTreeMap<(Lock, u64), LockMode>,
}

impl Default for MemoryStorage {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryStorage {
    /// An empty database.
    #[must_use]
    pub fn new() -> Self {
        Self::join(Arc::default())
    }

    /// Another handle on the same database, holding no locks.
    #[must_use]
    pub fn another(&self) -> Self {
        Self::join(Arc::clone(&self.shared))
    }

    fn join(shared: Arc<Shared>) -> Self {
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        Self { shared, id }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every change below is complete before it can unwind.
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for MemoryStorage {
    fn drop(&mut self) {
        let id = self.id;
        self.state().locks.retain(|(_, holder), _| *holder != id);
    }
}

fn too_large() -> Error {
    io::Error::new(io::ErrorKind::FileTooLarge, "file does not fit in memory").into()
}

fn grow(file: &mut Vec<u8>, size: usize) -> Result<()> {
    if let Some(more) = size.checked_sub(file.len()) {
        file.try_reserve(more).map_err(|_| too_large())?;
        file.resize(size, 0);
    }
    Ok(())
}

impl Storage for MemoryStorage {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        let state = self.state();
        let rest = state
            .files
            .get(&file)
            .zip(usize::try_from(at).ok())
            .and_then(|(bytes, at)| bytes.get(at..))
            .unwrap_or_default();
        let mut count = 0;
        for (to, from) in into.iter_mut().zip(rest) {
            *to = *from;
            count = usize::saturating_add(count, 1);
        }
        Ok(count)
    }

    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        let start = usize::try_from(at).map_err(|_| too_large())?;
        let end = start.checked_add(bytes.len()).ok_or_else(too_large)?;
        let mut state = self.state();
        let content = state.files.entry(file).or_default();
        if bytes.is_empty() {
            return Ok(());
        }
        grow(content, end)?;
        if let Some(target) = content.get_mut(start..end) {
            target.copy_from_slice(bytes);
        }
        Ok(())
    }

    fn sync(&self, _file: Role) -> Result<()> {
        Ok(())
    }

    fn size(&self, file: Role) -> Result<Option<u64>> {
        match self.state().files.get(&file) {
            Some(bytes) => Ok(Some(u64::try_from(bytes.len()).map_err(|_| too_large())?)),
            None => Ok(None),
        }
    }

    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        let size = usize::try_from(size).map_err(|_| too_large())?;
        let mut state = self.state();
        let content = state.files.entry(file).or_default();
        grow(content, size)?;
        content.truncate(size);
        Ok(())
    }

    fn remove(&self, file: Role) -> Result<()> {
        self.state().files.remove(&file);
        Ok(())
    }

    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        let mut state = self.state();
        let blocked = state.locks.iter().any(|((held, holder), other)| {
            *held == lock
                && *holder != self.id
                && match mode {
                    LockMode::Unlocked => false,
                    LockMode::Shared => *other == LockMode::Exclusive,
                    LockMode::Exclusive => true,
                }
        });
        if blocked {
            return Ok(false);
        }
        if mode == LockMode::Unlocked {
            state.locks.remove(&(lock, self.id));
        } else {
            state.locks.insert((lock, self.id), mode);
        }
        Ok(true)
    }
}
