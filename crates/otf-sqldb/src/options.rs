use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use otf_sqldb_engine::{AllowAll, Host, Limits, Policy, QueryLimits, RunLimits, System};

/// How a [`Database`](crate::Database) and its connections work.
#[derive(Clone)]
#[non_exhaustive]
pub struct Options {
    /// Memory, durability and the page size of a new database.
    pub storage: otf_sqldb_storage::Options,
    /// Decides what statements may do.
    pub policy: Arc<dyn Policy + Send + Sync>,
    /// The clock, the time zone and the randomness for SQL. What is there without
    /// asking has no time zone, and is not made for secrets: see [`System`].
    pub host: Arc<dyn Host + Send + Sync>,
    /// Whether foreign keys are looked after. `PRAGMA foreign_keys` changes it for one
    /// connection.
    pub foreign_keys: bool,
    /// Whether a trigger can set off itself, and rows that others replace set off
    /// triggers for `DELETE`. `PRAGMA recursive_triggers` changes it for one
    /// connection.
    pub recursive_triggers: bool,
    /// Whether every new table must be `STRICT`.
    pub strict_tables: bool,
    /// How long to wait for another writer. `PRAGMA busy_timeout` changes it for one
    /// connection.
    pub busy_timeout: Duration,
    /// The most that the text of a statement may hold.
    pub statements: otf_sqldb_syntax::Options,
    /// The most that a statement may ask for.
    pub queries: QueryLimits,
    /// The most that it may use while it runs.
    pub running: RunLimits,
    /// The most that the schema may hold.
    pub schema: Limits,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            storage: otf_sqldb_storage::Options::default(),
            policy: Arc::new(AllowAll),
            host: Arc::new(System::default()),
            foreign_keys: true,
            recursive_triggers: false,
            strict_tables: false,
            busy_timeout: Duration::from_secs(5),
            statements: otf_sqldb_syntax::Options::default(),
            queries: QueryLimits::default(),
            running: RunLimits::default(),
            schema: Limits::default(),
        }
    }
}

impl Options {
    /// Low limits, for SQL from someone who is not trusted. The policy still allows
    /// everything.
    #[must_use]
    pub fn untrusted() -> Self {
        Self {
            statements: otf_sqldb_syntax::Options::untrusted(),
            queries: QueryLimits::untrusted(),
            running: RunLimits::untrusted(),
            schema: Limits {
                objects: 100,
                columns: 100,
            },
            ..Self::default()
        }
    }
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("storage", &self.storage)
            .field("foreign_keys", &self.foreign_keys)
            .field("recursive_triggers", &self.recursive_triggers)
            .field("strict_tables", &self.strict_tables)
            .field("busy_timeout", &self.busy_timeout)
            .field("statements", &self.statements)
            .field("queries", &self.queries)
            .field("running", &self.running)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}
