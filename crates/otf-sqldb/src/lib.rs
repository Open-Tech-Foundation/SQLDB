//! Embedded SQL database for Rust, compatible with SQLite files: pure Rust, no unsafe, built for untrusted input.
//!
//! ```
//! use otf_sqldb::{Database, MemoryStorage, Mode, Options, params};
//!
//! # fn main() -> otf_sqldb::Result<()> {
//! let db = Database::open(MemoryStorage::default(), Options::default())?;
//! let mut conn = db.connect();
//! conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)", &[])?;
//! conn.execute("INSERT INTO users (name) VALUES (?1)", &params!["Ada"])?;
//!
//! let mut rows = conn.query("SELECT id, name FROM users WHERE id > ?1", &params![0])?;
//! while let Some(row) = rows.next()? {
//!     let name: &str = row.get(1)?;
//!     assert_eq!(name, "Ada");
//! }
//! drop(rows);
//!
//! let mut tx = conn.begin(Mode::Write)?;
//! tx.execute("DELETE FROM users", &[])?;
//! tx.commit()?; // Dropping it instead undoes it.
//! # Ok(())
//! # }
//! ```
//!
//! See the [specification](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/SPEC.md)
//! for the SQL it takes and what it guarantees.

#![forbid(unsafe_code)]

mod connection;
mod options;
mod rows;

pub use connection::{Connection, Interrupt, Mode, Transaction};
pub use options::Options;
pub use otf_sqldb_engine::{
    Access, Action, AllowAll, Constraint, ConstraintKind, Error, ErrorCode, ErrorKind, Host,
    Inside, NoSchemaChanges, OwnedValue as Value, Policy, ReadOnly, Result, System,
};
pub use otf_sqldb_storage::{
    Durability, Lock, LockMode, MemoryStorage, Options as StorageOptions, Role, Storage,
};
/// What is wrong with the text of a statement, in [`ErrorKind::Syntax`].
pub use otf_sqldb_syntax::ErrorKind as SyntaxErrorKind;
pub use rows::{FromValue, Row, Rows};

/// A database that is open, by this program alone. Threads share it by reference, and
/// each takes a [`Connection`].
#[derive(Debug)]
pub struct Database<S> {
    storage: otf_sqldb_storage::Database<S>,
    options: Options,
}

impl<S: Storage> Database<S> {
    /// Opens a database, and makes a new one if the storage is empty. After a crash
    /// this first brings back what was committed.
    ///
    /// # Errors
    ///
    /// When another program has it open, it is no database or is damaged, or the
    /// storage fails.
    pub fn open(storage: S, options: Options) -> Result<Self> {
        let storage = otf_sqldb_storage::Database::open(storage, options.storage.clone())?;
        Ok(Self { storage, options })
    }

    /// A connection. It does nothing until it is used.
    #[must_use]
    pub fn connect(&self) -> Connection<'_, S> {
        Connection::new(&self.storage, &self.options)
    }

    /// Whether it stopped writing, because a sync failed. Statements that write then
    /// give [`ErrorCode::Stopped`], and only opening the database again helps. Drop this
    /// one and its connections first, as they keep it locked. Reading goes on.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.storage.is_stopped()
    }

    /// Closes it, and moves everything that was committed into the database file.
    /// Returns whether all of it could be. If not, the rest is in the WAL, and nothing
    /// is lost.
    ///
    /// # Errors
    ///
    /// When the storage fails.
    pub fn close(self) -> Result<bool> {
        Ok(self.storage.close()?)
    }
}

/// The values of a statement's parameters, in their order: `&params![1, "two", None::<i64>]`.
#[macro_export]
macro_rules! params {
    ($($value:expr),* $(,)?) => {
        [$($crate::Value::from($value)),*]
    };
}
