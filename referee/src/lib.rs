//! The referee: tools that compare a database engine with SQLite.
//!
//! - [`diff`]: random schemas, data and queries, the same for both.
//! - [`slt`]: the SQL Logic Test corpus.
//! - [`results`]: what SQLDB answers to random queries.
//! - [`writes`]: what SQLDB does with random statements that write.
//! - [`crash`]: power cuts at every write of a real workload.
//!
//! An engine joins by implementing [`engine::Engine`]. Everything random comes
//! from a seed. `planted` holds engines with faults, which each tool must catch.

pub mod crash;
pub mod diff;
pub mod engine;
pub mod features;
pub mod functions;
pub mod generate;
pub mod integrity;
pub mod joined;
pub mod json;
pub mod ours;
pub mod planted;
pub mod pool;
pub mod read;
pub mod resolve;
pub mod results;
pub mod schema;
pub mod shrink;
pub mod slt;
pub mod speed;
pub mod syntax;
pub mod writes;
