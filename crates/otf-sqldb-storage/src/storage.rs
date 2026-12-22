use std::fmt;
use std::io;
use std::sync::Arc;

use otf_sqldb_format::ReadOnly;

/// The result of a storage operation.
pub type Result<T> = std::result::Result<T, Error>;

/// Why a storage operation failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The host's file or lock operation failed.
    Io(io::Error),
    /// This storage cannot do what was asked. The text names it.
    Unsupported(&'static str),
    /// A page cannot be used: it is damaged, or needs what is not supported.
    /// Page 1 also stands for the file as a whole.
    Page(u32, otf_sqldb_format::Error),
    /// The database is of a kind that can be read but not written.
    ReadOnly(ReadOnly),
    /// The database has as many pages as the format allows.
    Full,
    /// The record is larger than the format allows.
    TooLarge,
    /// An earlier change failed halfway, so the transaction can only be undone.
    Broken,
    /// Another program has the database open, or another writer did not finish
    /// in time.
    Busy,
    /// Someone committed after this snapshot was taken, so it cannot be written
    /// from. Start again.
    BusySnapshot,
    /// A sync failed earlier. Nothing can be written until the database is
    /// opened again.
    Stopped,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "storage: {error}"),
            Self::Unsupported(what) => write!(f, "storage does not support {what}"),
            Self::Page(number, error) => write!(f, "page {number}: {error}"),
            Self::ReadOnly(why) => f.write_str(match why {
                ReadOnly::AutoVacuum => {
                    "read-only: the file uses auto_vacuum; turn it off with SQLite's \
                     PRAGMA auto_vacuum = NONE and VACUUM"
                }
                ReadOnly::SchemaFormat => "read-only: the file has an old schema format",
                _ => "read-only: the file is for newer programs",
            }),
            Self::TooLarge => f.write_str("a row or index entry larger than 2147483647 bytes"),
            Self::Broken => f.write_str("a change failed halfway: undo the transaction"),
            Self::Busy => f.write_str("the database is in use"),
            Self::BusySnapshot => f.write_str("the database changed since this was read"),
            Self::Stopped => {
                f.write_str("writing stopped after a failed sync: open the database again")
            }
            Self::Full => f.write_str("the database has as many pages as it can"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Page(_, error) => Some(error),
            Self::Unsupported(_)
            | Self::ReadOnly(_)
            | Self::Full
            | Self::TooLarge
            | Self::Broken
            | Self::Busy
            | Self::BusySnapshot
            | Self::Stopped => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Which of a database's files an operation is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role {
    /// The database itself.
    Database,
    /// The write-ahead log.
    Wal,
    /// A rollback journal, which SQLDB reads and removes but never writes.
    Journal,
}

impl Role {
    /// Every role.
    pub const ALL: [Self; 3] = [Self::Database, Self::Wal, Self::Journal];
}

/// What a lock protects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lock {
    /// The whole database, against programs that do not share it.
    Whole,
    /// The right to append to the WAL.
    Writer,
    /// The right to checkpoint.
    Checkpoint,
    /// One group of readers.
    Readers(u8),
}

/// How a lock is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockMode {
    /// Not held.
    Unlocked,
    /// Held together with other shared holders.
    Shared,
    /// Held alone.
    Exclusive,
}

/// One database, already opened by the host. There is no way to name another.
///
/// Implementations must keep these rules, which the engine relies on:
///
/// - A file that does not exist has no size, and reads as empty. The first
///   `write` or `truncate` creates it.
/// - A read is short only at the end of the file.
/// - Writing past the end fills the gap with zeros.
/// - A lock keeps out every other handle on the database, in this and in other
///   programs. Where that cannot be promised, as on many network drives, `lock`
///   must fail. The engine cannot tell, writes only under a lock, and a lock
///   that does not hold can damage the database.
/// - Nothing is durable until [`sync`](Self::sync) returns, and until then a
///   power cut may keep any part of it, in any order.
pub trait Storage: Send + Sync {
    /// Reads from byte `at` into the buffer. Returns how many bytes were read,
    /// fewer than asked only at the end of the file.
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize>;

    /// Writes all the bytes at byte `at`, creating or extending the file.
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()>;

    /// Makes the file's content, size and existence durable. After
    /// [`remove`](Self::remove), makes its absence durable.
    fn sync(&self, file: Role) -> Result<()>;

    /// The size in bytes, or `None` if the file does not exist.
    fn size(&self, file: Role) -> Result<Option<u64>>;

    /// Sets the size, cutting the file or extending it with zeros.
    fn truncate(&self, file: Role, size: u64) -> Result<()>;

    /// Removes the file. Removing one that does not exist succeeds.
    fn remove(&self, file: Role) -> Result<()>;

    /// Changes how this handle holds a lock, without waiting. Returns `false`,
    /// and leaves the lock as it was, if another holder is in the way.
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool>;
}

impl<T: Storage + ?Sized> Storage for &T {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        (**self).read(file, at, into)
    }
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        (**self).write(file, at, bytes)
    }
    fn sync(&self, file: Role) -> Result<()> {
        (**self).sync(file)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        (**self).size(file)
    }
    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        (**self).truncate(file, size)
    }
    fn remove(&self, file: Role) -> Result<()> {
        (**self).remove(file)
    }
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        (**self).lock(lock, mode)
    }
}

impl<T: Storage + ?Sized> Storage for Arc<T> {
    fn read(&self, file: Role, at: u64, into: &mut [u8]) -> Result<usize> {
        (**self).read(file, at, into)
    }
    fn write(&self, file: Role, at: u64, bytes: &[u8]) -> Result<()> {
        (**self).write(file, at, bytes)
    }
    fn sync(&self, file: Role) -> Result<()> {
        (**self).sync(file)
    }
    fn size(&self, file: Role) -> Result<Option<u64>> {
        (**self).size(file)
    }
    fn truncate(&self, file: Role, size: u64) -> Result<()> {
        (**self).truncate(file, size)
    }
    fn remove(&self, file: Role) -> Result<()> {
        (**self).remove(file)
    }
    fn lock(&self, lock: Lock, mode: LockMode) -> Result<bool> {
        (**self).lock(lock, mode)
    }
}
