//! Open files, each open only once in this program, and the lock on a database.
//!
//! The lock must keep out other handles in this program, other programs using
//! SQLDB, and SQLite. No one kind of lock does that everywhere:
//!
//! - On Linux, SQLite uses `fcntl` locks, which do not meet those of the standard
//!   library. An `fcntl` lock belongs to the whole program, so it does not keep
//!   out another handle in it, and closing any handle to the file drops it. So
//!   all of this program's storages share one handle per file, and remember
//!   which of them has the lock.
//! - On macOS, those of the standard library do meet SQLite's, and taking both
//!   would block itself.
//! - On Windows there is only one kind, and SQLite uses it too.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug)]
pub(crate) struct Open {
    pub(crate) file: File,
    locked: AtomicBool,
}

impl Open {
    fn new(file: File) -> Arc<Self> {
        Arc::new(Self {
            file,
            locked: AtomicBool::new(false),
        })
    }

    /// Takes the lock on the file for one storage, without waiting. Returns
    /// `false` when anyone has it, a storage in this program included.
    pub(crate) fn lock(&self) -> io::Result<bool> {
        if self.locked.swap(true, Ordering::AcqRel) {
            return Ok(false);
        }
        let taken = system::lock(&self.file);
        if !matches!(taken, Ok(true)) {
            self.locked.store(false, Ordering::Release);
        }
        taken
    }

    /// Only for the storage that has the lock.
    pub(crate) fn unlock(&self) -> io::Result<()> {
        system::unlock(&self.file)?;
        self.locked.store(false, Ordering::Release);
        Ok(())
    }
}

fn try_open(path: &Path, create: bool) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(create);
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod system {
    use rustix::fs::{FlockOperation, fcntl_lock};
    use rustix::io::Errno;
    use std::{fs::File, io};

    // Over the whole file, so over each byte that SQLite locks.
    pub(super) fn lock(file: &File) -> io::Result<bool> {
        match fcntl_lock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(true),
            Err(Errno::AGAIN | Errno::ACCESS) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn unlock(file: &File) -> io::Result<()> {
        Ok(fcntl_lock(file, FlockOperation::NonBlockingUnlock)?)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod system {
    use std::fs::{File, TryLockError};
    use std::io;

    pub(super) fn lock(file: &File) -> io::Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    pub(super) fn unlock(file: &File) -> io::Result<()> {
        file.unlock()
    }
}

#[cfg(unix)]
pub(crate) use shared::{close, is_at, open};

#[cfg(unix)]
mod shared {
    use super::{Arc, File, Open, Path, io, try_open};
    use std::collections::BTreeMap;
    use std::fs::Metadata;
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Mutex, PoisonError};

    /// The device and the number of a file, which stay when it is renamed.
    type Id = (u64, u64);

    /// Held while a file is opened or closed, so that no handle is closed after
    /// another one to the same file was locked.
    static FILES: Mutex<BTreeMap<Id, Arc<Open>>> = Mutex::new(BTreeMap::new());

    fn id(metadata: &Metadata) -> Id {
        (metadata.dev(), metadata.ino())
    }

    fn find(path: &Path) -> io::Result<Option<Id>> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(id(&metadata))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens the file, or finds it open. `None` when it does not exist and is
    /// not to be created.
    pub(crate) fn open(path: &Path, create: bool) -> io::Result<Option<Arc<Open>>> {
        let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = find(path)?.and_then(|id| files.get(&id)) {
            return Ok(Some(Arc::clone(found)));
        }
        let Some(file) = try_open(path, create)? else {
            return Ok(None);
        };
        let id = id(&file.metadata()?);
        if let Some(found) = files.get(&id) {
            // Someone renamed it here just now. Closing this second handle would
            // drop the lock of the first, so it stays open.
            let _ = std::os::fd::IntoRawFd::into_raw_fd(file);
            return Ok(Some(Arc::clone(found)));
        }
        let opened = Open::new(file);
        files.insert(id, Arc::clone(&opened));
        Ok(Some(opened))
    }

    /// Gives up one use of a file. The last one closes it.
    pub(crate) fn close(open: Arc<Open>) {
        let mut files = FILES.lock().unwrap_or_else(PoisonError::into_inner);
        drop(open);
        // Uses are only added and dropped under this mutex.
        files.retain(|_, open| Arc::strong_count(open) > 1);
    }

    /// Whether this is still the file that the path leads to.
    pub(crate) fn is_at(file: &File, path: &Path) -> io::Result<bool> {
        Ok(find(path)? == Some(id(&file.metadata()?)))
    }
}

#[cfg(not(unix))]
pub(crate) use single::{close, is_at, open};

#[cfg(not(unix))]
mod single {
    use super::{Arc, File, Open, Path, io, try_open};

    pub(crate) fn open(path: &Path, create: bool) -> io::Result<Option<Arc<Open>>> {
        Ok(try_open(path, create)?.map(Open::new))
    }

    pub(crate) fn close(open: Arc<Open>) {
        drop(open);
    }

    /// The standard library cannot compare files here. It can see that one is
    /// gone.
    pub(crate) fn is_at(_file: &File, path: &Path) -> io::Result<bool> {
        path.try_exists()
    }
}
