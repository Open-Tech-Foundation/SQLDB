//! The SQLite file format for SQLDB: header, pages, cells, records and WAL frames, as pure functions over bytes.
//!
//! Every function takes bytes that may come from a damaged or hostile file.
//! They give an [`Error`], never a panic, and allocate nothing that such bytes
//! can make large. See the
//! [plan](https://github.com/Open-Tech-Foundation/SQLDB/blob/main/docs/PLAN.md).
//!
//! The format itself is described at <https://sqlite.org/fileformat2.html>.

#![forbid(unsafe_code)]

mod bytes;
mod error;
mod header;
mod journal;
mod order;
mod page;
mod pointer_map;
mod record;
pub mod varint;
mod wal;

pub use error::{Error, Result};
pub use header::{Header, ReadOnly};
pub use journal::{JournalHeader, SUPER_JOURNAL_TAIL, names_super_journal};
pub use order::{Collation, KeyPart};
pub use page::{
    Cell, Item, Kind, Page, PageNumber, Payload, Trunk, edit_page, local, lock_byte_page, overflow,
    write_page,
};
pub use pointer_map::Owner;
pub use record::{Places, Record, Value, Values, write_record};
pub use wal::{Checksum, Frame, WalHeader};
