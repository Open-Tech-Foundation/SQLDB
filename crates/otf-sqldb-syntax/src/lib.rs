//! The SQL tokeniser, parser and syntax tree of SQLDB.
//!
//! [`parse`] reads one statement into a [`Tree`]. It accepts the SQL that SQLite
//! accepts, and checks only what can be told from the text: whether tables and
//! columns exist is for the engine. [`print()`] writes a tree as SQL again.
//!
//! Nothing here recurses, however deeply the text nests (docs/ARCHITECTURE.md
//! §2). Trees are arrays of nodes that name each other by number.

#![forbid(unsafe_code)]

mod decimal;
mod error;
mod number;
mod parser;
mod print;
mod statements;
mod token;
mod tree;

pub use decimal::{digits, scaled};
pub use error::{Error, ErrorKind, Result};
pub use number::Scanned;
pub use parser::{Explain, Options, Parsed, parse};
pub use print::print;
pub use tree::*;
