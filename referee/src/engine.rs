//! The engines, behind one interface.

use std::cmp::Ordering;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::{Arc, mpsc};

use rusqlite::ErrorCode;
use rusqlite::types::ValueRef;

/// A value as SQLite stores it.
#[derive(Debug, Clone)]
pub enum Value {
    /// `NULL`.
    Null,
    /// An integer.
    Int(i64),
    /// A real number.
    Real(f64),
    /// Text. Kept as bytes: it need not be valid UTF-8.
    Text(Vec<u8>),
    /// A blob.
    Blob(Vec<u8>),
}

impl Value {
    fn rank(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Int(_) => 1,
            Self::Real(_) => 2,
            Self::Text(_) => 3,
            Self::Blob(_) => 4,
        }
    }
}

/// Reals are the same when they agree to 15 digits, which is what SQLite
/// promises to keep and print. Integers and reals are never the same: the type
/// is part of the answer.
impl Ord for Value {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Real(a), Self::Real(b)) => {
                if a == b || format!("{a:.14e}") == format!("{b:.14e}") {
                    Ordering::Equal
                } else {
                    a.total_cmp(b)
                }
            }
            (Self::Text(a), Self::Text(b)) | (Self::Blob(a), Self::Blob(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Value {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Value {}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Int(value) => write!(f, "{value}"),
            Self::Real(value) => write!(f, "{value:?}"),
            Self::Text(text) => write!(f, "'{}'", String::from_utf8_lossy(text)),
            Self::Blob(bytes) => {
                f.write_str("x'")?;
                bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))?;
                f.write_str("'")
            }
        }
    }
}

/// The rows of an answer.
pub type Rows = Vec<Vec<Value>>;

/// What kind of failure, as an application would tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    /// `UNIQUE` or `PRIMARY KEY`.
    Unique,
    /// `NOT NULL`.
    NotNull,
    /// `CHECK`.
    Check,
    /// A foreign key.
    ForeignKey,
    /// The value does not have the column's type.
    Datatype,
    /// Locked by someone else.
    Busy,
    /// The file is damaged.
    Corrupt,
    /// The engine says it does not have this feature.
    Unsupported,
    /// The engine failed by its own fault: a panic or an internal error.
    Broken,
    /// Stopped by the referee, for running too long.
    Stopped,
    /// Any other error: syntax, unknown names, overflow.
    Error,
}

/// A failed statement.
#[derive(Debug, Clone)]
pub struct Failure {
    /// What kind.
    pub class: Class,
    /// The engine's own words.
    pub message: String,
    /// Whether the statement compiled, and failed only as it ran.
    pub running: bool,
}

impl Failure {
    fn while_running(self) -> Self {
        Self {
            running: true,
            ..self
        }
    }
}

/// What a statement gave.
pub type Outcome = Result<Rows, Failure>;

/// One open connection.
pub trait Engine {
    /// Runs one statement to its end.
    fn run(&mut self, sql: &str) -> Outcome;
}

/// Which engine to test.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SQLite, against itself.
    Sqlite,
    /// Turso.
    Turso,
    /// SQLDB.
    Sqldb,
    /// SQLite with a fault added on purpose.
    Planted(crate::planted::Fault),
}

impl Kind {
    /// Reads a name from the command line.
    ///
    /// # Errors
    ///
    /// When there is no such engine.
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "sqlite" => Ok(Self::Sqlite),
            "turso" => Ok(Self::Turso),
            "sqldb" => Ok(Self::Sqldb),
            _ => name
                .strip_prefix("planted:")
                .and_then(crate::planted::Fault::parse)
                .map(Self::Planted)
                .ok_or_else(|| format!("no engine named {name}")),
        }
    }

    /// The name [`parse`](Self::parse) reads.
    #[must_use]
    pub fn name(self) -> String {
        match self {
            Self::Sqlite => "sqlite".into(),
            Self::Turso => "turso".into(),
            Self::Sqldb => "sqldb".into(),
            Self::Planted(fault) => format!("planted:{}", fault.name()),
        }
    }

    /// Opens a database file, creating it if there is none.
    ///
    /// # Errors
    ///
    /// When the engine cannot open it.
    pub fn open(self, path: &Path) -> Result<Box<dyn Engine>, Failure> {
        match self {
            Self::Sqlite => Ok(Box::new(Sqlite::open(path)?)),
            Self::Turso => Ok(Box::new(Turso::open(path)?)),
            Self::Sqldb => Ok(Box::new(Sqldb::open(path)?)),
            Self::Planted(fault) => Ok(Box::new(fault.open(path)?)),
        }
    }
}

/// SQLite itself.
pub struct Sqlite(rusqlite::Connection);

/// How many instructions a statement may run before the referee stops it.
const INSTRUCTIONS: u64 = 50_000_000;

impl Sqlite {
    /// Opens a file, or memory for `:memory:`.
    ///
    /// # Errors
    ///
    /// When SQLite cannot open it.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        let connection = rusqlite::Connection::open(path).map_err(sqlite_failure)?;
        Ok(Self(connection))
    }
}

impl Engine for Sqlite {
    fn run(&mut self, sql: &str) -> Outcome {
        let mut calls = 0;
        let stop = move || {
            calls += 1;
            calls * 10_000 > INSTRUCTIONS
        };
        self.0
            .progress_handler(10_000, Some(stop))
            .map_err(sqlite_failure)?;
        let mut statement = self.0.prepare(sql).map_err(sqlite_failure)?;
        let columns = statement.column_count();
        let mut rows = statement.raw_query();
        let mut found = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| sqlite_failure(error).while_running())?
        {
            let values = (0..columns).map(|index| {
                row.get_ref(index).map(|value| match value {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(value) => Value::Int(value),
                    ValueRef::Real(value) => Value::Real(value),
                    ValueRef::Text(text) => Value::Text(text.to_vec()),
                    ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
                })
            });
            found.push(values.collect::<Result<_, _>>().map_err(sqlite_failure)?);
        }
        Ok(found)
    }
}

fn sqlite_failure(error: rusqlite::Error) -> Failure {
    let class = match error.sqlite_error() {
        Some(code) => match code.extended_code.get() {
            // SQLITE_CONSTRAINT_ UNIQUE, PRIMARYKEY and ROWID.
            2067 | 1555 | 2579 => Class::Unique,
            1299 => Class::NotNull,
            275 => Class::Check,
            787 => Class::ForeignKey,
            // SQLITE_CONSTRAINT_DATATYPE.
            3091 => Class::Datatype,
            _ => match code.code {
                ErrorCode::TypeMismatch => Class::Datatype,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => Class::Busy,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => Class::Corrupt,
                ErrorCode::OperationInterrupted => Class::Stopped,
                _ => Class::Error,
            },
        },
        None => Class::Error,
    };
    Failure {
        class,
        message: error.to_string(),
        running: false,
    }
}

/// SQLDB. A connection borrows its database, so both live in a thread of their own.
pub struct Sqldb {
    ask: Option<mpsc::Sender<String>>,
    answers: mpsc::Receiver<Outcome>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Sqldb {
    /// Opens a file.
    ///
    /// # Errors
    ///
    /// When SQLDB cannot open it.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        let mut options = otf_sqldb::Options::default();
        options.running.steps = Some(INSTRUCTIONS);
        let storage = otf_sqldb_os::FileStorage::open(path);
        let storage = storage.map_err(|error| sqldb_failure(&error.into()))?;
        let database = otf_sqldb::Database::open(storage, options);
        let database = database.map_err(|error| sqldb_failure(&error))?;
        let (ask, asked) = mpsc::channel::<String>();
        let (answer, answers) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut connection = database.connect();
            for sql in asked {
                if answer.send(sqldb_run(&mut connection, &sql)).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            ask: Some(ask),
            answers,
            thread: Some(thread),
        })
    }
}

impl Engine for Sqldb {
    fn run(&mut self, sql: &str) -> Outcome {
        let sent = self.ask.as_ref().map(|ask| ask.send(sql.to_owned()));
        let answer = self.answers.recv();
        match (sent, answer) {
            (Some(Ok(())), Ok(outcome)) => outcome,
            _ => Err(Failure {
                class: Class::Broken,
                message: "panic".into(),
                running: true,
            }),
        }
    }
}

impl Drop for Sqldb {
    fn drop(&mut self) {
        // The file is only free again when the thread has ended.
        self.ask = None;
        let _ = self.thread.take().map(std::thread::JoinHandle::join);
    }
}

fn sqldb_run(
    connection: &mut otf_sqldb::Connection<'_, otf_sqldb_os::FileStorage>,
    sql: &str,
) -> Outcome {
    use otf_sqldb::Value as Ours;
    use otf_sqldb_engine::Lister;
    use otf_sqldb_syntax::{Options, Statement, parse};
    let failure = |error: otf_sqldb::Error| sqldb_failure(&error);
    let gives_rows = parse(sql, 0, &Options::default()).is_ok_and(|parsed| {
        parsed.is_some_and(|parsed| match &parsed.statement {
            Statement::Select(_) | Statement::Pragma(_, None) => true,
            Statement::Pragma(name, _) => Lister::named(&name.name.text).is_some(),
            Statement::Insert(insert) => !insert.returning.is_empty(),
            Statement::Update(update) => !update.returning.is_empty(),
            Statement::Delete(delete) => !delete.returning.is_empty(),
            _ => false,
        })
    });
    if !gives_rows {
        return connection
            .execute(sql, &[])
            .map(|_| Vec::new())
            .map_err(failure);
    }
    let mut rows = connection.query(sql, &[]).map_err(failure)?;
    let mut found = Vec::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| failure(error).while_running())?
    {
        let values = row.values().map(|value| match value {
            Ours::Null => Value::Null,
            Ours::Integer(value) => Value::Int(*value),
            Ours::Real(value) => Value::Real(*value),
            Ours::Text(text) => Value::Text(text.to_vec()),
            Ours::Blob(bytes) => Value::Blob(bytes.to_vec()),
        });
        found.push(values.collect());
    }
    Ok(found)
}

fn sqldb_failure(error: &otf_sqldb::Error) -> Failure {
    use otf_sqldb::ErrorCode as E;
    let class = match error.code() {
        E::UniqueViolation | E::PrimaryKeyViolation => Class::Unique,
        E::NotNullViolation => Class::NotNull,
        E::CheckViolation => Class::Check,
        E::ForeignKeyViolation => Class::ForeignKey,
        E::TypeViolation => Class::Datatype,
        E::Busy | E::BusySnapshot => Class::Busy,
        E::Corrupt => Class::Corrupt,
        E::Unsupported => Class::Unsupported,
        E::Internal => Class::Broken,
        E::Interrupted | E::LimitExceeded => Class::Stopped,
        _ => Class::Error,
    };
    Failure {
        class,
        message: error.to_string(),
        running: false,
    }
}

/// Turso, with the options ES-Runtime uses.
pub struct Turso {
    connection: Arc<turso_core::Connection>,
    /// Kept open as long as the connection.
    _database: Arc<turso_core::Database>,
}

impl Turso {
    /// Opens a file.
    ///
    /// # Errors
    ///
    /// When Turso cannot open it.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        guard(|| {
            let io: Arc<dyn turso_core::IO> = Arc::new(turso_core::PlatformIO::new()?);
            let path = path
                .to_str()
                .ok_or_else(|| turso_core::LimboError::InvalidArgument("path".into()))?;
            let dialect = Arc::new(turso_core::SqliteDialect);
            let database = turso_core::Database::open_file(io, path, dialect)?;
            let connection = database.connect()?;
            Ok(Self {
                connection,
                _database: database,
            })
        })
    }

    fn rows(&self, sql: &str, running: &mut bool) -> turso_core::Result<Rows> {
        use turso_core::{StepResult, Value as Theirs};
        let mut statement = self.connection.prepare(sql)?;
        *running = true;
        let mut found = Vec::new();
        loop {
            match statement.step()? {
                StepResult::Row => {
                    let Some(row) = statement.row() else {
                        return Err(turso_core::LimboError::InternalError("no row".into()));
                    };
                    let values = row.get_values().map(|value| match value {
                        Theirs::Null => Value::Null,
                        Theirs::Numeric(turso_core::Numeric::Integer(value)) => Value::Int(*value),
                        Theirs::Numeric(turso_core::Numeric::Float(value)) => {
                            Value::Real(f64::from(*value))
                        }
                        Theirs::Text(text) => Value::Text(text.as_str().as_bytes().to_vec()),
                        Theirs::Blob(bytes) => Value::Blob(bytes.to_vec()),
                    });
                    found.push(values.collect());
                }
                StepResult::Done => return Ok(found),
                StepResult::Busy => return Err(turso_core::LimboError::Busy),
                StepResult::Interrupt => return Err(turso_core::LimboError::Interrupt),
                StepResult::IO | StepResult::Yield => {}
                StepResult::Sleep { duration } => std::thread::sleep(duration),
            }
        }
    }
}

impl Engine for Turso {
    fn run(&mut self, sql: &str) -> Outcome {
        let mut running = false;
        guard(|| self.rows(sql, &mut running)).map_err(|failure| Failure { running, ..failure })
    }
}

/// Turns Turso's errors and panics into failures.
fn guard<T>(run: impl FnOnce() -> turso_core::Result<T>) -> Result<T, Failure> {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(turso_failure(&error)),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()));
            Err(Failure {
                class: Class::Broken,
                message: format!("panic: {}", message.unwrap_or_default()),
                running: false,
            })
        }
    }
}

fn turso_failure(error: &turso_core::LimboError) -> Failure {
    use turso_core::LimboError as E;
    let message = error.to_string();
    let lower = message.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let class = if says(&[
        "not supported",
        "unsupported",
        "not implemented",
        "not yet",
        "experimental",
        "not allowed in this build",
    ]) {
        Class::Unsupported
    } else {
        match error {
            // A wrongly declared key is a plain error in SQLite.
            _ if says(&["foreign key mismatch"]) => Class::Error,
            E::ForeignKeyConstraint(_) => Class::ForeignKey,
            E::Busy | E::BusySnapshot | E::TableLocked | E::StatementsInProgress(_) => Class::Busy,
            E::Corrupt(_) | E::NotADB => Class::Corrupt,
            E::InternalError(_) | E::Page1NotAlloc | E::CompletionError(_) => Class::Broken,
            // Turso also says "UNIQUE constraint" when it refuses to compile.
            E::Constraint(_) if says(&["unique", "primary key"]) => Class::Unique,
            E::Constraint(_) if says(&["not null"]) => Class::NotNull,
            E::Constraint(_) if says(&["check"]) => Class::Check,
            E::Constraint(_) if says(&["foreign key"]) => Class::ForeignKey,
            _ if says(&["datatype mismatch", "cannot store"]) => Class::Datatype,
            _ => Class::Error,
        }
    };
    Failure {
        class,
        message,
        running: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> Sqlite {
        Sqlite::open(Path::new(":memory:")).unwrap()
    }

    #[test]
    fn values_compare_by_type_and_fifteen_digits() {
        assert_ne!(Value::Int(1), Value::Real(1.0));
        assert_ne!(Value::Text(b"a".into()), Value::Blob(b"a".into()));
        assert_eq!(Value::Real(0.1 + 0.2), Value::Real(0.3));
        assert_ne!(Value::Real(0.300_000_1), Value::Real(0.3));
        assert_eq!(Value::Real(0.0), Value::Real(-0.0));
    }

    #[test]
    fn sqlite_errors_have_classes() {
        let mut engine = memory();
        for sql in [
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE p(a INTEGER PRIMARY KEY, b UNIQUE, c NOT NULL, d CHECK (d > 0)) STRICT",
        ] {
            let _ = engine.run(sql);
        }
        engine
            .run("CREATE TABLE q(a INTEGER PRIMARY KEY, b UNIQUE, c NOT NULL, d CHECK (d > 0), e REFERENCES q)")
            .unwrap();
        engine.run("INSERT INTO q VALUES (1, 1, 1, 1, 1)").unwrap();
        for (sql, class) in [
            ("INSERT INTO q VALUES (1, 2, 1, 1, 1)", Class::Unique),
            ("INSERT INTO q VALUES (2, 1, 1, 1, 1)", Class::Unique),
            ("INSERT INTO q VALUES (2, 2, NULL, 1, 1)", Class::NotNull),
            ("INSERT INTO q VALUES (2, 2, 1, 0, 1)", Class::Check),
            ("INSERT INTO q VALUES (2, 2, 1, 1, 9)", Class::ForeignKey),
            ("INSERT INTO q VALUES ('x', 2, 1, 1, 1)", Class::Datatype),
            ("SELECT nothing", Class::Error),
        ] {
            assert_eq!(engine.run(sql).unwrap_err().class, class, "{sql}");
        }
    }

    #[test]
    fn a_statement_without_end_is_stopped() {
        let sql =
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT max(x) FROM c";
        assert_eq!(memory().run(sql).unwrap_err().class, Class::Stopped);
    }

    #[test]
    fn a_panic_is_a_failure() {
        let outcome: Result<(), _> = guard(|| panic!("boom"));
        assert_eq!(outcome.unwrap_err().class, Class::Broken);
    }
}
