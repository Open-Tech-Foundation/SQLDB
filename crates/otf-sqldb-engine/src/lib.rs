//! The query engine of SQLDB: schema, planner, execution, functions and extension traits.
//!
//! It reads the [`Schema`] of a database, and settles the names in a statement with
//! [`resolve`]. A query of one table is made a [`Program`] by [`compile`], which
//! [`Program::run`] runs. More follows: see the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).

#![forbid(unsafe_code)]

mod access;
mod affinity;
mod aggregate;
mod check;
mod compile;
mod define;
mod error;
mod format;
mod functions;
mod host;
mod json;
mod listing;
mod machine;
mod pattern;
mod policy;
mod program;
mod real;
mod resolve;
mod resolved;
mod scalar;
mod schema;
mod sort;
mod table;
mod time;
mod value;
mod window;

pub use access::Planner;
pub use affinity::Affinity;
pub use check::{Checker, Checking, check_foreign_keys, trees};
pub use compile::{check_later, compile, compile_with, constant_rows};
pub use define::{Made, Making, change_schema};
pub use error::{Constraint, ConstraintKind, Error, ErrorCode, ErrorKind, Result, Undoes};
pub use functions::{Function, FunctionKind};
pub use host::{Host, Session, System};
pub use listing::{Lister, Listing};
pub use machine::{Base, KeptRows, Later, Row, Rows, RunLimits, Stop};
pub use policy::{Access, Action, AllowAll, Inside, NoSchemaChanges, Policy, ReadOnly};
pub use program::Program;
pub use resolve::{ForeignKeys, QueryLimits, permit, resolve};
pub use resolved::*;
pub use schema::{Limits, Schema, Trigger, View};
pub use table::{
    Column, Definition, ForeignKey, Generated, Index, IndexPart, Indexed, Origin, Table, TableKind,
};
pub use value::OwnedValue;
