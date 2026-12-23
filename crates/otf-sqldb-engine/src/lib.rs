//! The query engine of SQLDB: schema, planner, execution, functions and extension traits.
//!
//! So far it reads the [`Schema`] of a database. See the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod affinity;
mod error;
mod schema;
mod table;

pub use affinity::Affinity;
pub use error::{Error, ErrorKind, Result};
pub use schema::{Limits, Schema, Trigger, View};
pub use table::{
    Column, Definition, ForeignKey, Generated, Index, IndexPart, Indexed, Origin, Table, TableKind,
};
