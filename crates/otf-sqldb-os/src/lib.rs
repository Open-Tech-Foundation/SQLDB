//! Files and locks for SQLDB on Linux, macOS and Windows.
//!
//! One program at a time can have a database open for writing. Sharing it comes
//! later; see the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use otf_sqldb_storage::{Error, Lock, LockMode, Result, Role, Storage};

use crate::open::Open;

mod open;

/// A database in a file, with its WAL and journal beside it.
#[derive(Debug)]
pub struct FileStorage {
    database: Slot,
    wal: Slot,
    journal: Slot,
}

#[derive(Debug)]
struct Slot {
    path: PathBuf,
    /// Reading, writing and syncing share it: a sync takes long, and commits that
    /// arrive meanwhile must be able to append, or none could share the next one.
    state: RwLock<State>,
}

#[derive(Debug, Default)]
struct State {
    file: Option<Arc<Open>>,
    /// This storage has the lock on the file.
    locked: bool,
    /// The file was created or removed since its directory was last synced.
    entry_changed: AtomicBool,
}

impl FileStorage {
    /// Opens the database at `path`, creating it if it does not exist. The WAL
    /// is `path` with `-wal` added, the journal with `-journal`, as in SQLite;
    /// each is created only when first written.
    ///
    /// # Errors
    ///
    /// When a file exists and cannot be opened for reading and writing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let mut database = Slot::open(path.as_ref().to_path_buf())?;
        database.create(&mut database.state_mut())?;
        // Through a link, the others are beside the file itself, or two programs
        // would lock one database and use different WALs.
        database.path = std::fs::canonicalize(&database.path)?;
        let path = &database.path;
        let wal = Slot::open(beside(path, "-wal"))?;
        let journal = Slot::open(beside(path, "-journal"))?;
        Ok(Self {
            database,
            wal,
            journal,
        })
    }

    fn lock_whole(&self) -> Result<bool> {
        let mut state = self.database.state_mut();
        if state.locked {
            return Ok(true);
        }
        if !self.database.create(&mut state)?.lock()? {
            return Ok(false);
        }
        state.locked = true;
        // Until now, others could change what is on the disk.
        let checked = self.look_again(&mut state);
        if !matches!(checked, Ok(())) {
            state.unlock()?;
        }
        checked.map(|()| true)
    }

    fn look_again(&self, database: &mut State) -> Result<()> {
        if let Some(open) = &database.file
            && !open::is_at(&open.file, &self.database.path)?
        {
            let message = "the database file was moved, removed or replaced since it was opened";
            return Err(io::Error::other(message).into());
        }
        for slot in [&self.wal, &self.journal] {
            let mut state = slot.state_mut();
            state.close()?;
            state.file = open::open(&slot.path, false)?;
            state.entry_changed = AtomicBool::new(true);
        }
        // Another program may have created or removed each of them just now.
        database.entry_changed = AtomicBool::new(true);
        Ok(())
    }

    fn slot(&self, role: Role) -> &Slot {
        match role {
            Role::Database => &self.database,
            Role::Wal => &self.wal,
            Role::Journal => &self.journal,
        }
    }
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

impl Slot {
    fn open(path: PathBuf) -> Result<Self> {
        let state = State {
            file: open::open(&path, false)?,
            locked: false,
            entry_changed: AtomicBool::new(false),
        };
        Ok(Self {
            path,
            state: RwLock::new(state),
        })
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// To open or close the file, or change who has the lock.
    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Does this with the file, which is created if it does not exist.
    fn with_file<T>(&self, action: impl Fn(&File) -> io::Result<T>) -> Result<T> {
        if let Some(open) = &self.state().file {
            return Ok(action(&open.file)?);
        }
        Ok(action(&self.create(&mut self.state_mut())?.file)?)
    }

    fn create<'a>(&self, state: &'a mut State) -> Result<&'a Arc<Open>> {
        let file = match state.file.take() {
            Some(file) => file,
            None => {
                let file = open::open(&self.path, true)?;
                state.entry_changed = AtomicBool::new(true);
                file.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?
            }
        };
        Ok(state.file.insert(file))
    }
}

impl State {
    /// Closes the file, which gives up its lock.
    fn close(&mut self) -> Result<()> {
        let unlocked = self.unlock();
        if let Some(open) = self.file.take() {
            open::close(open);
        }
        unlocked
    }

    fn unlock(&mut self) -> Result<()> {
        if std::mem::take(&mut self.locked)
            && let Some(open) = &self.file
        {
            open.unlock()?;
        }
        Ok(())
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Makes a file's creation or removal durable. Windows has no such operation:
/// NTFS writes directory changes to its own journal.
#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(directory)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, into: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, into, at)
}

#[cfg(windows)]
fn read_at(file: &File, into: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_read(file, into, at)
}

#[cfg(unix)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::write_at(file, bytes, at)
}

#[cfg(windows)]
fn write_at(file: &File, bytes: &[u8], at: u64) -> io::Result<usize> {
    std::os::windows::fs::FileExt::seek_write(file, bytes, at)
}

fn advance(at: u64, by: usize) -> io::Result<u64> {
    u64::try_from(by)
        .ok()
        .and_then(|by| at.checked_add(by))
        .ok_or_else(|| io::Error::from(io::ErrorKind::FileTooLarge))
}

impl Storage for FileStorage {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        let state = self.slot(file).state();
        let Some(file) = &state.file else {
            return Ok(0);
        };
        // The system may return less than there is, so go on until the end.
        let mut done = 0;
        while let Some(rest) = into.get_mut(done..).filter(|rest| !rest.is_empty()) {
            match read_at(&file.file, rest, advance(at, done)?) {
                Ok(0) => break,
                Ok(count) => done = done.saturating_add(count),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(done)
    }

    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        self.slot(file).with_file(|file| {
            let mut done = 0;
            while let Some(rest) = bytes.get(done..).filter(|rest| !rest.is_empty()) {
                match write_at(file, rest, advance(at, done)?) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => done = done.saturating_add(count),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        })
    }

    fn sync(&self, file: Role) -> Result<()> {
        let slot = self.slot(file);
        let state = slot.state();
        if let Some(file) = &state.file {
            // On macOS this is F_FULLFSYNC.
            file.file.sync_all()?;
        }
        // Set only by those who hold the state alone, so not in between here.
        if state.entry_changed.load(Ordering::Acquire) {
            sync_directory(&slot.path)?;
            state.entry_changed.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn size(&self, file: Role) -> Result<Option<u64>> {
        match &self.slot(file).state().file {
            Some(file) => Ok(Some(file.file.metadata()?.len())),
            None => Ok(None),
        }
    }

    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        let slot = self.slot(file);
        slot.with_file(|file| file.set_len(size))
    }

    fn remove(&self, file: Role) -> Result<()> {
        let slot = self.slot(file);
        let mut state = slot.state_mut();
        // Closed first: Windows keeps the name of an open file in use.
        if state.file.is_none() {
            return Ok(());
        }
        state.close()?;
        state.entry_changed = AtomicBool::new(true);
        std::fs::remove_file(&slot.path)?;
        Ok(())
    }

    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        match (lock, mode) {
            (Lock::Whole, LockMode::Exclusive) => self.lock_whole(),
            (_, LockMode::Unlocked) => {
                // It never has another.
                if lock == Lock::Whole {
                    self.database.state_mut().unlock()?;
                }
                Ok(true)
            }
            // A shared one would not keep SQLite from writing to the WAL.
            _ => Err(Error::Unsupported("sharing a file between programs yet")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn a_sync_under_way_does_not_keep_others_from_the_file() {
        let name = format!("otf-sqldb-syncing-{}.db", std::process::id());
        let path = std::env::temp_dir().join(name);
        let storage = FileStorage::open(&path).unwrap();
        storage.write(Role::Wal, 0, b"one").unwrap();
        // What `sync` holds all the while.
        let syncing = storage.wal.state();
        let (done, finished) = channel();
        std::thread::scope(|scope| {
            let storage = &storage;
            scope.spawn(move || {
                storage.write(Role::Wal, 3, b"two").unwrap();
                let mut bytes = [0; 6];
                storage.read(Role::Wal, 0, &mut bytes).unwrap();
                done.send(bytes).unwrap();
            });
            let read = finished.recv_timeout(Duration::from_secs(10));
            drop(syncing);
            assert_eq!(read.as_ref().map(<[u8; 6]>::as_slice), Ok(&b"onetwo"[..]));
        });
        storage.remove(Role::Wal).unwrap();
        storage.remove(Role::Database).unwrap();
    }
}
