//! Storage for SQLDB: page cache, B-trees, write-ahead log, recovery and checkpoints.
//!
//! So far: the [`Storage`] trait a host implements, and [`MemoryStorage`]. See
//! the [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod memory;
mod storage;

pub use memory::MemoryStorage;
pub use storage::{Error, Lock, LockMode, Result, Role, Storage};
