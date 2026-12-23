//! Storage for SQLDB: page cache, B-trees, write-ahead log, recovery and checkpoints.
//!
//! A host implements the [`Storage`] trait, or uses [`MemoryStorage`]. A
//! [`Database`] over it gives snapshots to read, each a [`Reader`], and one
//! [`Transaction`] at a time to write. Not all is there yet: see the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod cache;
mod change_tree;
mod changes;
mod check;
mod cursor;
mod database;
mod journal;
mod log;
mod memory;
mod reader;
mod savepoint;
mod set;
mod storage;

pub use cache::PageRef;
pub use changes::Changes;
pub use check::Problem;
pub use cursor::{Cursor, Resting};
pub use database::{Database, Durability, Options, Transaction};
pub use memory::MemoryStorage;
pub use reader::{Reader, Source};
pub use savepoint::Savepoint;
pub use storage::{Error, Lock, LockMode, Result, Role, Storage};
