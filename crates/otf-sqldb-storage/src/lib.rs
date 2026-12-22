//! Storage for SQLDB: page cache, B-trees, write-ahead log, recovery and checkpoints.
//!
//! So far: the [`Storage`] trait a host implements, [`MemoryStorage`], and
//! reading a database and its WAL through a [`Reader`] and its [`Cursor`]s. See the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod cursor;
mod log;
mod memory;
mod reader;
mod storage;

pub use cursor::Cursor;
pub use memory::MemoryStorage;
pub use reader::Reader;
pub use storage::{Error, Lock, LockMode, Result, Role, Storage};
