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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    file: Option<Arc<Open>>,
    /// This storage has the lock on the file.
    locked: bool,
    /// The file was created or removed since its directory was last synced.
    entry_changed: bool,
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
        database.create(&mut database.state())?;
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
        let mut state = self.database.state();
        if state.locked {
            return Ok(true);
        }
        if !self.database.create(&mut state)?.lock()? {
            return Ok(false);
        }
        state.locked = true;
        // Until now, others could change what is on the disk.
        let checked = self.look_again(&state);
        if !matches!(checked, Ok(())) {
            state.unlock()?;
        }
        checked.map(|()| true)
    }

    fn look_again(&self, database: &State) -> Result<()> {
        if let Some(open) = &database.file
            && !open::is_at(&open.file, &self.database.path)?
        {
            let message = "the database file was moved, removed or replaced since it was opened";
            return Err(io::Error::other(message).into());
        }
        for slot in [&self.wal, &self.journal] {
            let mut state = slot.state();
            state.close()?;
            state.file = open::open(&slot.path, false)?;
        }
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
            ..State::default()
        };
        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn create<'a>(&self, state: &'a mut State) -> Result<&'a Arc<Open>> {
        let file = match state.file.take() {
            Some(file) => file,
            None => {
                let file = open::open(&self.path, true)?;
                state.entry_changed = true;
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
        let slot = self.slot(file);
        let mut state = slot.state();
        let file = slot.create(&mut state)?;
        let mut done = 0;
        while let Some(rest) = bytes.get(done..).filter(|rest| !rest.is_empty()) {
            match write_at(&file.file, rest, advance(at, done)?) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(count) => done = done.saturating_add(count),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn sync(&self, file: Role) -> Result<()> {
        let slot = self.slot(file);
        let mut state = slot.state();
        if let Some(file) = &state.file {
            // On macOS this is F_FULLFSYNC.
            file.file.sync_all()?;
        }
        if state.entry_changed {
            sync_directory(&slot.path)?;
            state.entry_changed = false;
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
        slot.create(&mut slot.state())?.file.set_len(size)?;
        Ok(())
    }

    fn remove(&self, file: Role) -> Result<()> {
        let slot = self.slot(file);
        let mut state = slot.state();
        // Closed first: Windows keeps the name of an open file in use.
        if state.file.is_none() {
            return Ok(());
        }
        state.close()?;
        state.entry_changed = true;
        std::fs::remove_file(&slot.path)?;
        Ok(())
    }

    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        match (lock, mode) {
            (Lock::Whole, LockMode::Exclusive) => self.lock_whole(),
            (_, LockMode::Unlocked) => {
                // It never has another.
                if lock == Lock::Whole {
                    self.database.state().unlock()?;
                }
                Ok(true)
            }
            // A shared one would not keep SQLite from writing to the WAL.
            _ => Err(Error::Unsupported("sharing a file between programs yet")),
        }
    }
}
