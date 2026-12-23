//! The query engine of SQLDB: schema, planner, execution, functions and extension traits.
//!
//! So far it reads the [`Schema`] of a database, and settles the names of queries
//! and of statements that write with [`resolve`]. See the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod affinity;
mod error;
mod functions;
mod policy;
mod resolve;
mod resolved;
mod schema;
mod table;

pub use affinity::Affinity;
pub use error::{Error, ErrorKind, Result};
pub use functions::{Function, FunctionKind};
pub use policy::{Access, Action, AllowAll, Inside, NoSchemaChanges, Policy, ReadOnly};
pub use resolve::{QueryLimits, resolve};
pub use resolved::*;
pub use schema::{Limits, Schema, Trigger, View};
pub use table::{
    Column, Definition, ForeignKey, Generated, Index, IndexPart, Indexed, Origin, Table, TableKind,
};
