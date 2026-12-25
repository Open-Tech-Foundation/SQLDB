use std::cell::Cell;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use otf_sqldb_engine::{
    Checker, Checking, ErrorCode, ErrorKind, ForeignKeys, KeptRows, Later, Lister, Making, Program,
    QueryLimits, Schema, Session, Table, Undoes, change_schema, check_foreign_keys, check_later,
    compile, constant_rows, permit, resolve, trees,
};
use otf_sqldb_format::{Header, PageNumber};
use otf_sqldb_storage::{Changes, Database, Reader, Savepoint, Source, Storage};
use otf_sqldb_syntax::{Begin, Name, ObjectName, Parsed, PragmaValue, Statement, parse};

use crate::rows::Running;
use crate::{Error, Options, Result, Rows, Value};

/// What a transaction is begun for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// To read, and perhaps to write later: `BEGIN`. If someone else commits after it
    /// first read, it cannot write any more, and has to start again.
    Read,
    /// To write: `BEGIN IMMEDIATE`. It waits for its turn first.
    Write,
}

/// What a connection has open.
enum State<'d, S: Storage> {
    /// Nothing, or a transaction that has not read yet.
    Nothing,
    Reading(Reader<S>),
    Writing(Box<otf_sqldb_storage::Transaction<'d, S>>),
}

/// How a transaction was begun.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Begun {
    ByBegin,
    /// By the first `SAVEPOINT`, whose `RELEASE` commits.
    BySavepoint,
}

struct Point {
    name: Box<str>,
    /// `None` while the transaction has not written.
    at: Option<Savepoint>,
    /// How many foreign keys were to be checked then.
    later: usize,
}

/// A connection to a [`Database`](crate::Database), with at most one transaction.
///
/// A statement outside a transaction is one of its own. If a statement fails, it leaves
/// nothing behind, and a transaction it is in goes on, unless `ON CONFLICT` says
/// otherwise. Dropping a connection undoes a transaction that was not committed.
pub struct Connection<'d, S: Storage> {
    database: &'d Database<S>,
    options: &'d Options,
    state: State<'d, S>,
    begun: Option<Begun>,
    points: Vec<Point>,
    /// The foreign keys to be checked when the transaction ends.
    later: Vec<Later>,
    /// The schema, and the version that the file gives it.
    schema: Option<(u32, Arc<Schema>)>,
    foreign_keys: bool,
    recursive_triggers: bool,
    /// How long to wait for others that write.
    patience: Duration,
    /// Until the transaction ends.
    defer_foreign_keys: bool,
    changes: u64,
    total_changes: u64,
    last_insert_rowid: i64,
    /// What the last statement counted, until that is added up.
    counted: Option<Counted>,
    interrupted: Arc<AtomicBool>,
    stop: Box<dyn Fn() -> bool + Send + Sync>,
    /// The query that runs.
    program: Program,
    parameters: Vec<Value>,
    names: Vec<Box<str>>,
}

impl<S: Storage> fmt::Debug for Connection<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("in_transaction", &self.in_transaction())
            .field("foreign_keys", &self.foreign_keys)
            .field("recursive_triggers", &self.recursive_triggers)
            .field("changes", &self.changes)
            .finish_non_exhaustive()
    }
}

/// Stops the statement that a connection runs, from any thread.
#[derive(Debug, Clone)]
pub struct Interrupt(Arc<AtomicBool>);

impl Interrupt {
    /// Stops the running statement, which then fails. Without one this does nothing.
    pub fn interrupt(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn invalid(why: &str) -> Error {
    ErrorKind::Invalid(why.into()).into()
}

fn gives_rows(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::Pragma(_, None) => true,
        Statement::Pragma(name, _) => {
            Lister::named(&name.name.text).is_some() || Check::named(&name.name.text).is_some()
        }
        statement => returns(statement),
    }
}

/// Whether a statement writes and gives rows.
fn returns(statement: &Statement) -> bool {
    match statement {
        Statement::Insert(insert) => !insert.returning.is_empty(),
        Statement::Update(update) => !update.returning.is_empty(),
        Statement::Delete(delete) => !delete.returning.is_empty(),
        _ => false,
    }
}

/// A pragma that checks the database.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// All of it.
    Whole,
    /// All but what takes longest.
    Quick,
    ForeignKeys,
}

impl Check {
    fn named(name: &str) -> Option<Self> {
        match &*name.to_ascii_lowercase() {
            "integrity_check" => Some(Self::Whole),
            "quick_check" => Some(Self::Quick),
            "foreign_key_check" => Some(Self::ForeignKeys),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Whole => "integrity_check",
            Self::Quick => "quick_check",
            Self::ForeignKeys => "foreign_key_check",
        }
    }
}

/// How many problems a check looks for when nothing is said, as in SQLite.
const PROBLEMS: usize = 100;

/// Whether an error says that the database is damaged.
fn is_damage(error: &Error) -> bool {
    error.code() == ErrorCode::Corrupt
}

/// Fails if a pragma is about another database than the only one.
fn only_main(name: &ObjectName) -> Result<()> {
    if let Some(schema) = &name.schema
        && !schema.text.eq_ignore_ascii_case("main")
    {
        let kind = ErrorKind::NoSuch {
            what: "database",
            name: schema.text.to_string(),
        };
        return Err(kind.into());
    }
    Ok(())
}

/// A pragma that describes the schema, as the query it stands for.
fn listing(name: &ObjectName, value: Option<&PragmaValue>) -> Result<Option<String>> {
    let Some(lister) = Lister::named(&name.name.text) else {
        return Ok(None);
    };
    only_main(name)?;
    let pragma = lister.name();
    let given = value.map(|value| match value {
        PragmaValue::Name(name) => &*name.text,
        PragmaValue::Number(number) => number,
    });
    Ok(Some(match given {
        None => format!("SELECT * FROM pragma_{pragma}"),
        Some(text) => {
            let text = text.replace('\'', "''");
            format!("SELECT * FROM pragma_{pragma}('{text}')")
        }
    }))
}

/// The one statement in a text. `None` if there is only space and comments.
fn single(sql: &str, options: &Options) -> Result<Option<Parsed>> {
    let Some(parsed) = parse(sql, 0, &options.statements)? else {
        return Ok(None);
    };
    match parse(sql, parsed.next, &options.statements) {
        Ok(None) => Ok(Some(parsed)),
        _ => Err(invalid(
            "more than one statement: use execute_script() for several",
        )),
    }
}

/// The version of the schema, and the format that says how to read it.
fn version(source: &impl Source) -> Result<(u32, u32)> {
    let page = source.page(PageNumber::MIN)?;
    let header = Header::parse(&page).map_err(|error| otf_sqldb_storage::Error::Page(1, error))?;
    Ok((header.schema_cookie, header.schema_format))
}

/// What a statement counted.
#[derive(Default)]
struct Counted {
    changes: u64,
    /// With those of foreign keys and triggers.
    in_all: u64,
    inserted: Option<i64>,
}

/// What a statement did.
#[derive(Default)]
struct Done {
    /// The schema now, if it changed.
    schema: Option<Schema>,
    /// What `RETURNING` gave.
    rows: KeptRows,
    names: Vec<Box<str>>,
}

impl<'d, S: Storage> Connection<'d, S> {
    pub(crate) fn new(database: &'d Database<S>, options: &'d Options) -> Self {
        let interrupted = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&interrupted);
        Self {
            database,
            options,
            state: State::Nothing,
            begun: None,
            points: Vec::new(),
            later: Vec::new(),
            schema: None,
            foreign_keys: options.foreign_keys,
            recursive_triggers: options.recursive_triggers,
            patience: options.busy_timeout,
            defer_foreign_keys: false,
            changes: 0,
            total_changes: 0,
            counted: None,
            last_insert_rowid: 0,
            interrupted,
            stop: Box::new(move || flag.load(Ordering::Relaxed)),
            program: Program::default(),
            parameters: Vec::new(),
            names: Vec::new(),
        }
    }

    /// Runs a statement that gives no rows. Returns how many rows it inserted, updated
    /// or deleted.
    ///
    /// # Errors
    ///
    /// When the text is not one statement or is a query, the number of parameters is
    /// not the statement's, or the statement fails.
    pub fn execute(&mut self, sql: &str, parameters: &[Value]) -> Result<u64> {
        let Some(parsed) = single(sql, self.options)? else {
            return Ok(0);
        };
        if gives_rows(&parsed.statement) {
            return Err(invalid("a statement that gives rows: use query()"));
        }
        self.start(&parsed, parameters)?;
        self.run(&parsed, sql, parameters)
    }

    /// Runs a query. Its rows are read from the database as it is now, whatever others
    /// commit meanwhile.
    ///
    /// # Errors
    ///
    /// When the text is not one statement or no query, the number of parameters is not
    /// the statement's, or the query makes no sense.
    pub fn query(&mut self, sql: &str, parameters: &[Value]) -> Result<Rows<'_, S>> {
        let parsed = single(sql, self.options)?;
        let parsed = parsed.filter(|parsed| gives_rows(&parsed.statement));
        let parsed = parsed.ok_or_else(|| invalid("no query: use execute()"))?;
        self.start(&parsed, parameters)?;
        if self.prepare_listing(&parsed.statement)? || self.prepare_check(&parsed, sql)? {
            return self.rows();
        }
        if let Statement::Pragma(name, _) = &parsed.statement {
            permit(&parsed, sql, &*self.options.policy)?;
            let value = self.pragma_value(&name.name)?;
            let sql = format!("SELECT {value}");
            let parsed = parse(&sql, 0, &self.options.statements)?;
            let parsed = parsed.ok_or_else(|| invalid("no query"))?;
            let schema = Schema::empty()?;
            let own = resolve(
                &parsed,
                &sql,
                &schema,
                &otf_sqldb_engine::AllowAll,
                &QueryLimits::default(),
            )?;
            self.program = compile(&own, &QueryLimits::default())?;
            self.names = vec![name.name.text.clone()];
            return self.rows();
        }
        if returns(&parsed.statement) {
            let done = self.change(&parsed, sql, parameters)?;
            self.names = done.names;
            return Ok(Rows {
                running: Running::Kept(done.rows),
                names: &self.names,
            });
        }
        self.parameters = parameters.to_vec();
        self.prepare(&parsed, sql)?;
        self.rows()
    }

    /// Runs several statements, one after another, up to the first that fails. The rows
    /// of queries are dropped.
    ///
    /// Each statement outside a transaction is one of its own: begin one first if all
    /// or nothing should be done.
    ///
    /// # Errors
    ///
    /// When a statement fails or has parameters.
    pub fn execute_script(&mut self, sql: &str) -> Result<()> {
        let mut from = 0;
        while let Some(parsed) = parse(sql, from, &self.options.statements)? {
            from = parsed.next;
            // Places in it, as in the message of an error, are those in the script.
            self.start(&parsed, &[])?;
            if matches!(parsed.statement, Statement::Select(_)) {
                self.parameters.clear();
                self.prepare(&parsed, sql)?;
                let mut rows = self.rows()?;
                while rows.next()?.is_some() {}
            } else if self.prepare_listing(&parsed.statement)?
                || self.prepare_check(&parsed, sql)?
            {
                let mut rows = self.rows()?;
                while rows.next()?.is_some() {}
            } else if let Statement::Pragma(name, None) = &parsed.statement {
                permit(&parsed, sql, &*self.options.policy)?;
                self.pragma_value(&name.name)?;
            } else {
                self.run(&parsed, sql, &[])?;
            }
        }
        Ok(())
    }

    /// Begins a transaction. Dropping it undoes what it did.
    ///
    /// # Errors
    ///
    /// When there is one already, the policy refuses, or [`Mode::Write`] has to wait
    /// for too long.
    pub fn begin(&mut self, mode: Mode) -> Result<Transaction<'_, 'd, S>> {
        self.execute(
            match mode {
                Mode::Read => "BEGIN",
                Mode::Write => "BEGIN IMMEDIATE",
            },
            &[],
        )?;
        Ok(Transaction { connection: self })
    }

    /// Whether a transaction was begun and has not ended.
    #[must_use]
    pub fn in_transaction(&self) -> bool {
        self.begun.is_some()
    }

    /// How many rows the last `INSERT`, `UPDATE` or `DELETE` changed.
    #[must_use]
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// How many rows were changed since the connection was made.
    #[must_use]
    pub fn total_changes(&self) -> u64 {
        self.total_changes
    }

    /// The number of the last row that an `INSERT` added, or 0.
    #[must_use]
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }

    /// Something to stop the running statement with.
    #[must_use]
    pub fn interrupt_handle(&self) -> Interrupt {
        Interrupt(Arc::clone(&self.interrupted))
    }

    /// What is checked for every statement before it runs.
    fn start(&mut self, parsed: &Parsed, parameters: &[Value]) -> Result<()> {
        self.interrupted.store(false, Ordering::Relaxed);
        if parsed.explain.is_some() {
            return Err(ErrorKind::Unsupported("EXPLAIN, for now".into()).into());
        }
        let wanted = parsed.tree.parameters().len();
        if parameters.len() != wanted {
            let why = format!(
                "the statement has {wanted} parameters, and {} are given",
                parameters.len()
            );
            return Err(invalid(&why));
        }
        Ok(())
    }

    /// What the functions of a statement can ask for.
    fn session(&self) -> Session<'d> {
        Session {
            host: Some(&*self.options.host),
            changes: self.changes,
            total_changes: self.total_changes,
            last_insert_rowid: self.last_insert_rowid,
        }
    }

    fn limits(&self) -> QueryLimits {
        QueryLimits {
            foreign_keys: match (self.foreign_keys, self.defer_foreign_keys) {
                (false, _) => ForeignKeys::Off,
                (true, false) => ForeignKeys::On,
                (true, true) => ForeignKeys::Deferred,
            },
            recursive_triggers: self.recursive_triggers,
            ..self.options.queries
        }
    }

    /// The schema of what is open, which is something.
    fn schema(&mut self) -> Result<Arc<Schema>> {
        match &self.state {
            State::Nothing => Err(ErrorKind::Internal("nothing is open".into()).into()),
            State::Reading(reader) => read_schema(&mut self.schema, reader, self.options),
            State::Writing(changes) => read_schema(&mut self.schema, &***changes, self.options),
        }
    }

    /// Compiles a query for the snapshot it will read, and opens that.
    fn prepare(&mut self, parsed: &Parsed, sql: &str) -> Result<()> {
        if matches!(self.state, State::Nothing) {
            self.state = State::Reading(self.database.read());
        }
        let done = self.compile_query(parsed, sql);
        if done.is_err() && self.begun.is_none() {
            self.state = State::Nothing;
        }
        done
    }

    /// The same for a pragma that describes the schema. `false` if it is none.
    fn prepare_listing(&mut self, statement: &Statement) -> Result<bool> {
        let Statement::Pragma(name, value) = statement else {
            return Ok(false);
        };
        let Some(sql) = listing(name, value.as_ref())? else {
            return Ok(false);
        };
        let parsed = parse(&sql, 0, &Options::default().statements)?;
        let parsed = parsed.ok_or_else(|| invalid("no query"))?;
        self.parameters.clear();
        // Nobody has seen the text that a place would be in.
        self.prepare(&parsed, &sql)
            .map_err(|error| Error { at: None, ..error })?;
        Ok(true)
    }

    /// The same for a pragma that checks the database.
    fn prepare_check(&mut self, parsed: &Parsed, sql: &str) -> Result<bool> {
        let Statement::Pragma(name, value) = &parsed.statement else {
            return Ok(false);
        };
        let Some(check) = Check::named(&name.name.text) else {
            return Ok(false);
        };
        only_main(name)?;
        permit(parsed, sql, &*self.options.policy)?;
        if matches!(self.state, State::Nothing) {
            self.state = State::Reading(self.database.read());
        }
        self.parameters.clear();
        match self.compile_check(check, value.as_ref()) {
            Ok(program) => {
                self.names = program.columns().to_vec();
                self.program = program;
                Ok(true)
            }
            Err(error) => {
                if self.begun.is_none() {
                    self.state = State::Nothing;
                }
                Err(error)
            }
        }
    }

    /// Does the check, and makes a program that gives what it found.
    fn compile_check(&mut self, check: Check, value: Option<&PragmaValue>) -> Result<Program> {
        let limits = self.limits();
        let number = value.and_then(|value| match value {
            PragmaValue::Number(number) => Some(&**number),
            PragmaValue::Name(name) => Some(&*name.text).filter(|text| text.parse::<i64>().is_ok()),
        });
        let most = match number.filter(|_| check != Check::ForeignKeys) {
            None => PROBLEMS,
            Some(number) => {
                let most = number.parse().ok().filter(|most| *most > 0);
                most.ok_or_else(|| invalid("the number of problems must be at least 1"))?
            }
        };
        let name = value.filter(|_| check == Check::ForeignKeys || number.is_none());
        let name = name.map(|value| match value {
            PragmaValue::Name(name) => &*name.text,
            PragmaValue::Number(number) => number,
        });
        let schema = self.schema();
        let schema = match schema {
            // The damage may be what keeps the schema from being read.
            Err(error) if check != Check::ForeignKeys && name.is_none() && is_damage(&error) => {
                let mut problems = self.structure(None, most)?;
                if problems.len() < most {
                    problems.push(format!("cannot read the schema: {error}"));
                }
                return Ok(found(check, problems));
            }
            schema => schema?,
        };
        let only = match name {
            None => None,
            Some(name) => Some(schema.table(name).ok_or_else(|| ErrorKind::NoSuch {
                what: "table",
                name: name.into(),
            })?),
        };
        if check == Check::ForeignKeys {
            return check_foreign_keys(&schema, only, &limits);
        }
        let problems = self.structure(only.map(|table| trees(table)).as_deref(), most)?;
        let checking = Checking {
            query: &limits,
            run: self.options.running,
            stop: Some(&*self.stop),
            session: self.session(),
            quick: check == Check::Quick,
            most,
        };
        let problems = match &self.state {
            State::Nothing => return Err(ErrorKind::Internal("nothing is open".into()).into()),
            State::Reading(reader) => check_tables(reader, &checking, problems, &schema, only)?,
            State::Writing(changes) => {
                check_tables(&***changes, &checking, problems, &schema, only)?
            }
        };
        Ok(found(check, problems))
    }

    /// Checks the pages of the database, or of these trees.
    fn structure(&self, only: Option<&[(PageNumber, bool)]>, most: usize) -> Result<Vec<String>> {
        let most_pages = self.options.running.steps.unwrap_or(u64::MAX);
        let pages = Cell::new(0_u64);
        let stop = || {
            pages.set(pages.get().saturating_add(1));
            pages.get() > most_pages || (self.stop)()
        };
        let problems = match &self.state {
            State::Nothing => Vec::new(),
            State::Reading(reader) => reader.check_with(only, most, &stop)?,
            State::Writing(changes) => changes.check_with(only, most, &stop)?,
        };
        if (self.stop)() {
            return Err(ErrorKind::Interrupted.into());
        }
        if pages.get() > most_pages {
            return Err(ErrorKind::Limit("instructions run").into());
        }
        Ok(problems.iter().map(ToString::to_string).collect())
    }

    fn compile_query(&mut self, parsed: &Parsed, sql: &str) -> Result<()> {
        let schema = self.schema()?;
        let limits = self.limits();
        let resolved = resolve(parsed, sql, &schema, &*self.options.policy, &limits)?;
        self.program = compile(&resolved, &limits)?;
        self.names = resolved.names().to_vec();
        Ok(())
    }

    /// The rows of the program that was compiled last.
    fn rows(&mut self) -> Result<Rows<'_, S>> {
        let limits = self.options.running;
        let session = self.session();
        let program = &self.program;
        let (parameters, stop) = (&*self.parameters, Some(&*self.stop as &dyn Fn() -> bool));
        let alone = self.begun.is_none();
        let running = if alone {
            // The snapshot goes with the rows, as it would keep the WAL from starting
            // again.
            let reader = match std::mem::replace(&mut self.state, State::Nothing) {
                State::Reading(reader) => reader,
                _ => self.database.read(),
            };
            Running::Alone(
                program
                    .run_on(reader, parameters, limits, stop)
                    .within(session),
            )
        } else {
            match &self.state {
                State::Nothing => {
                    let reader = self.database.read();
                    Running::Alone(
                        program
                            .run_on(reader, parameters, limits, stop)
                            .within(session),
                    )
                }
                State::Reading(reader) => Running::Reading(
                    program
                        .run_on(reader, parameters, limits, stop)
                        .within(session),
                ),
                State::Writing(changes) => Running::Writing(
                    program
                        .run_on(&***changes, parameters, limits, stop)
                        .within(session),
                ),
            }
        };
        Ok(Rows {
            running,
            names: &self.names,
        })
    }

    /// Runs a statement that gives no rows.
    fn run(&mut self, parsed: &Parsed, sql: &str, parameters: &[Value]) -> Result<u64> {
        let policy = &*self.options.policy;
        match &parsed.statement {
            Statement::Begin(begin) => {
                permit(parsed, sql, policy)?;
                if self.begun.is_some() {
                    return Err(invalid("cannot start a transaction within a transaction"));
                }
                if *begin != Begin::Deferred {
                    self.write()?;
                }
                self.begun = Some(Begun::ByBegin);
            }
            Statement::Commit => {
                permit(parsed, sql, policy)?;
                if self.begun.is_none() {
                    return Err(invalid("cannot commit - no transaction is active"));
                }
                self.commit()?;
            }
            Statement::Rollback(None) => {
                permit(parsed, sql, policy)?;
                if self.begun.is_none() {
                    return Err(invalid("cannot rollback - no transaction is active"));
                }
                self.end();
            }
            Statement::Rollback(Some(name)) => {
                permit(parsed, sql, policy)?;
                self.roll_back_to(name)?;
            }
            Statement::Savepoint(name) => {
                permit(parsed, sql, policy)?;
                let at = match &mut self.state {
                    State::Writing(changes) => Some(changes.savepoint()?),
                    _ => None,
                };
                self.points.push(Point {
                    name: name.text.clone(),
                    at,
                    later: self.later.len(),
                });
                self.begun.get_or_insert(Begun::BySavepoint);
            }
            Statement::Release(name) => {
                permit(parsed, sql, policy)?;
                self.release(name)?;
            }
            Statement::Pragma(name, Some(value)) => {
                permit(parsed, sql, policy)?;
                self.pragma(&name.name, value)?;
            }
            Statement::Analyze(_) | Statement::Reindex(_) | Statement::Vacuum(_) => {
                permit(parsed, sql, policy)?;
                let what = match &parsed.statement {
                    Statement::Analyze(_) => "ANALYZE, for now",
                    Statement::Reindex(_) => "REINDEX, for now",
                    _ => "VACUUM, for now",
                };
                return Err(ErrorKind::Unsupported(what.into()).into());
            }
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
                self.change(parsed, sql, parameters)?;
                return Ok(self.changes);
            }
            _ => {
                self.change(parsed, sql, parameters)?;
            }
        }
        Ok(0)
    }

    fn pragma_value(&self, name: &Name) -> Result<i64> {
        let truth = match &*name.text.to_ascii_lowercase() {
            "foreign_keys" => self.foreign_keys,
            "defer_foreign_keys" => self.defer_foreign_keys,
            "recursive_triggers" => self.recursive_triggers,
            "busy_timeout" => {
                let millis = i64::try_from(self.patience.as_millis());
                return Ok(millis.unwrap_or(i64::MAX));
            }
            _ => return Err(unknown_pragma(name)),
        };
        Ok(i64::from(truth))
    }

    fn pragma(&mut self, name: &Name, value: &PragmaValue) -> Result<()> {
        let text = match value {
            PragmaValue::Name(name) => name.text.to_ascii_lowercase(),
            PragmaValue::Number(number) => (**number).to_owned(),
        };
        let truth = match &*text {
            "on" | "yes" | "true" | "1" => Some(true),
            "off" | "no" | "false" | "0" => Some(false),
            _ => None,
        };
        let truth = || truth.ok_or_else(|| invalid("expected ON or OFF"));
        match &*name.text.to_ascii_lowercase() {
            "foreign_keys" => {
                // SQLite ignores it there.
                if self.begun.is_some() {
                    return Err(invalid("foreign_keys cannot change within a transaction"));
                }
                self.foreign_keys = truth()?;
            }
            "defer_foreign_keys" => {
                if self.begun.is_none() {
                    return Err(invalid("defer_foreign_keys is for within a transaction"));
                }
                self.defer_foreign_keys = truth()?;
            }
            "recursive_triggers" => self.recursive_triggers = truth()?,
            "busy_timeout" => {
                // As many as SQLite can wait.
                let millis = text
                    .parse::<u32>()
                    .ok()
                    .filter(|own| i32::try_from(*own).is_ok());
                let millis = millis.ok_or_else(|| invalid("expected a number of milliseconds"))?;
                self.patience = Duration::from_millis(millis.into());
            }
            _ => return Err(unknown_pragma(name)),
        }
        Ok(())
    }

    /// Makes sure that what is open can be written to.
    fn write(&mut self) -> Result<&mut Changes<S>> {
        let patience = self.patience;
        let mut begun = match &self.state {
            State::Writing(_) => None,
            State::Nothing => Some(self.database.write(patience)?),
            State::Reading(reader) => Some(self.database.write_from(reader, patience)?),
        };
        if let Some(changes) = &mut begun {
            // Nothing was written before, so all savepoints are here.
            for point in &mut self.points {
                point.at = Some(changes.savepoint()?);
            }
        }
        if let Some(changes) = begun {
            self.state = State::Writing(Box::new(changes));
        }
        match &mut self.state {
            State::Writing(changes) => Ok(changes),
            _ => Err(ErrorKind::Internal("no transaction".into()).into()),
        }
    }

    /// Runs a statement that writes.
    fn change(&mut self, parsed: &Parsed, sql: &str, parameters: &[Value]) -> Result<Done> {
        let before = self.total_changes;
        let done = self.change_open(parsed, sql, parameters);
        if self.begun.is_some() {
            return done;
        }
        let stays = done
            .as_ref()
            .err()
            .is_none_or(|error| error.undoes() == Undoes::Nothing);
        if stays && let Err(error) = self.commit() {
            self.changes = 0;
            self.total_changes = before;
            self.end();
            return Err(error);
        }
        self.end();
        done
    }

    /// The same, in what is open. If it fails, it leaves only what it should.
    fn change_open(&mut self, parsed: &Parsed, sql: &str, parameters: &[Value]) -> Result<Done> {
        let before = self.write()?.savepoint()?;
        let later = self.later.len();
        let done = self.change_with(parsed, sql, parameters);
        let undoes = match &done {
            Ok(_) => Undoes::Nothing,
            Err(error) => error.undoes(),
        };
        if undoes == Undoes::Transaction {
            self.end();
        }
        if let State::Writing(changes) = &mut self.state {
            if undoes == Undoes::Statement {
                self.later.truncate(later);
                changes.roll_back(before)?;
            }
            changes.release(before)?;
        }
        let mut done = match done {
            Err(error) => {
                if let Some(counted) = self.counted.take() {
                    self.count(match undoes {
                        Undoes::Nothing => counted,
                        // What it did is gone.
                        _ => Counted::default(),
                    });
                }
                return Err(error);
            }
            Ok(done) => done,
        };
        if let Some(schema) = done.schema.take() {
            if let State::Writing(changes) = &self.state {
                let (cookie, _) = version(&***changes)?;
                self.schema = Some((cookie, Arc::new(schema)));
            }
            return Ok(done);
        }
        if let Some(counted) = self.counted.take() {
            self.count(counted);
        }
        Ok(done)
    }

    fn count(&mut self, counted: Counted) {
        self.changes = counted.changes;
        self.total_changes = self.total_changes.saturating_add(counted.in_all);
        if let Some(rowid) = counted.inserted {
            self.last_insert_rowid = rowid;
        }
    }

    fn change_with(&mut self, parsed: &Parsed, sql: &str, parameters: &[Value]) -> Result<Done> {
        if let Statement::AlterTable(name, _) = &parsed.statement {
            self.settle_keys(&name.name.text)?;
        }
        let schema = self.schema()?;
        let limits = self.limits();
        let session = self.session();
        let policy = &*self.options.policy;
        let stop = Some(&*self.stop as &dyn Fn() -> bool);
        let State::Writing(changes) = &mut self.state else {
            return Err(ErrorKind::Internal("no transaction".into()).into());
        };
        let is_row_change = matches!(
            parsed.statement,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        );
        if !is_row_change {
            let making = Making {
                policy,
                query: &limits,
                run: self.options.running,
                schema: self.options.schema,
                statements: &self.options.statements,
                strict_tables: self.options.strict_tables,
                parameters,
                stop,
                session,
            };
            let made = change_schema(parsed, sql, &schema, changes, &making)?;
            let mut done = Done::default();
            if let Some(made) = made {
                self.later.extend(made.later);
                done.schema = Some(made.schema);
            }
            return Ok(done);
        }
        let resolved = resolve(parsed, sql, &schema, policy, &limits)?;
        let program = compile(&resolved, &limits)?;
        let mut rows = program
            .write(changes, parameters, self.options.running, stop)
            .within(session);
        let kept = rows.keep();
        self.later.extend(rows.take_later());
        self.counted = Some(Counted {
            changes: rows.changed(),
            in_all: rows.changed_in_all(),
            inserted: rows.inserted(),
        });
        Ok(Done {
            rows: kept?,
            names: resolved.names().to_vec(),
            schema: None,
        })
    }

    /// Commits what is open. If a foreign key is broken, nothing ends.
    fn commit(&mut self) -> Result<()> {
        self.check_keys()?;
        let state = std::mem::replace(&mut self.state, State::Nothing);
        let done = match state {
            State::Writing(changes) => changes.commit(),
            _ => Ok(()),
        };
        // The schema is still right, as its version says.
        let schema = self.schema.take().filter(|_| done.is_ok());
        self.end();
        self.schema = schema;
        Ok(done?)
    }

    /// Forgets the foreign keys of a table and to it that were broken for a while and no
    /// longer are. It is about to be altered, and what is kept of them says how it was.
    /// Fails if one is still broken, or if going back to a savepoint could break it again.
    fn settle_keys(&mut self, table: &str) -> Result<()> {
        let is_about = |later: &Later| {
            let same = |name: &str| name.eq_ignore_ascii_case(table);
            same(&later.child) || same(&later.parent.name)
        };
        if !self.later.iter().any(is_about) {
            return Ok(());
        }
        let refused = || {
            invalid(&format!(
                "cannot alter {table}: a foreign key of it or to it is yet to be checked"
            ))
        };
        let kept = self.points.last().map_or(0, |point| point.later);
        if self.later.iter().take(kept).any(is_about) {
            return Err(refused());
        }
        if let Err(error) = self.check_those(is_about) {
            return Err(match error.kind {
                ErrorKind::Constraint(_) => refused(),
                _ => error,
            });
        }
        self.later.retain(|later| !is_about(later));
        Ok(())
    }

    /// Checks the foreign keys that were broken for a while.
    fn check_keys(&mut self) -> Result<()> {
        self.check_those(|_| true)
    }

    fn check_those(&mut self, which: impl Fn(&Later) -> bool) -> Result<()> {
        if self.later.is_empty() {
            return Ok(());
        }
        let schema = self.schema()?;
        let limits = self.limits();
        let State::Writing(changes) = &mut self.state else {
            return Ok(());
        };
        let stop = Some(&*self.stop as &dyn Fn() -> bool);
        let mut known: Option<(&Later, Option<Program>)> = None;
        for later in self.later.iter().filter(|later| which(later)) {
            let same = |of: &Later| {
                let parent = Arc::ptr_eq(&of.parent, &later.parent);
                of.child == later.child && of.key == later.key && parent
            };
            let program = match &mut known {
                Some((of, program)) if same(of) => program,
                other => {
                    &mut other
                        .insert((later, check_later(later, &schema, &limits)?))
                        .1
                }
            };
            if let Some(program) = program {
                let mut rows = program.write(changes, &later.values, self.options.running, stop);
                while rows.next()?.is_some() {}
            }
        }
        Ok(())
    }

    /// Ends the transaction. What was not committed is undone.
    fn end(&mut self) {
        if matches!(self.state, State::Writing(_)) {
            // It may be one that was never committed.
            self.schema = None;
        }
        self.state = State::Nothing;
        self.begun = None;
        self.points.clear();
        self.later.clear();
        self.defer_foreign_keys = false;
    }

    /// The place of the newest savepoint with a name.
    fn point(&self, name: &Name) -> Result<usize> {
        let same = |point: &Point| point.name.eq_ignore_ascii_case(&name.text);
        self.points.iter().rposition(same).ok_or_else(|| {
            let mut error = invalid(&format!("no such savepoint: {}", name.text));
            error.at = Some(name.at.start as usize);
            error
        })
    }

    fn roll_back_to(&mut self, name: &Name) -> Result<()> {
        let place = self.point(name)?;
        self.points.truncate(place.saturating_add(1));
        if let (Some(point), State::Writing(changes)) = (self.points.last(), &mut self.state) {
            let at = point.at.ok_or_else(|| invalid("no such savepoint"))?;
            self.later.truncate(point.later);
            self.schema = None;
            changes.roll_back(at)?;
        }
        Ok(())
    }

    fn release(&mut self, name: &Name) -> Result<()> {
        let place = self.point(name)?;
        if place == 0 && self.begun == Some(Begun::BySavepoint) {
            return self.commit();
        }
        if let (Some(point), State::Writing(changes)) = (self.points.get(place), &mut self.state) {
            let at = point.at.ok_or_else(|| invalid("no such savepoint"))?;
            changes.release(at)?;
        }
        self.points.truncate(place);
        Ok(())
    }
}

/// Checks one table, or all.
fn check_tables(
    source: &impl Source,
    checking: &Checking<'_>,
    problems: Vec<String>,
    schema: &Schema,
    only: Option<&Arc<Table>>,
) -> Result<Vec<String>> {
    let mut checker = Checker::new(source, checking, problems);
    match only {
        Some(table) => checker.table(schema, table)?,
        None => schema
            .tables()
            .try_for_each(|table| checker.table(schema, table))?,
    }
    Ok(checker.finish())
}

/// A program that gives what a check found.
fn found(check: Check, mut problems: Vec<String>) -> Program {
    if problems.is_empty() {
        problems.push("ok".into());
    }
    let rows = problems.iter().map(|what| vec![Value::text(what)]);
    constant_rows(&[check.name()], rows.collect())
}

fn unknown_pragma(name: &Name) -> Error {
    let mut error: Error = ErrorKind::Unsupported(format!("PRAGMA {}, for now", name.text)).into();
    error.at = Some(name.at.start as usize);
    error
}

/// The schema of a source: the one that is known, unless its version is another.
fn read_schema(
    known: &mut Option<(u32, Arc<Schema>)>,
    source: &impl Source,
    options: &Options,
) -> Result<Arc<Schema>> {
    let (cookie, format) = version(source)?;
    if let Some((own, schema)) = known
        && *own == cookie
    {
        return Ok(Arc::clone(schema));
    }
    let schema = Schema::read(source, format, options.schema, &options.statements)?;
    let schema = Arc::new(schema);
    *known = Some((cookie, Arc::clone(&schema)));
    Ok(schema)
}

/// A transaction of a [`Connection`], which it stands for until it ends. Dropping it
/// undoes what it did.
#[derive(Debug)]
pub struct Transaction<'c, 'd, S: Storage> {
    connection: &'c mut Connection<'d, S>,
}

impl<S: Storage> Transaction<'_, '_, S> {
    /// Commits.
    ///
    /// # Errors
    ///
    /// When a foreign key is broken or the storage fails. Then nothing is committed.
    /// After a failed sync that is not certain: it can be there when the database is
    /// opened again.
    pub fn commit(self) -> Result<()> {
        self.connection.execute("COMMIT", &[]).map(|_| ())
    }

    /// Undoes it, as dropping it does.
    pub fn roll_back(self) {}
}

impl<S: Storage> Drop for Transaction<'_, '_, S> {
    fn drop(&mut self) {
        // After a commit there is nothing to undo.
        self.connection.end();
    }
}

impl<'d, S: Storage> Deref for Transaction<'_, 'd, S> {
    type Target = Connection<'d, S>;

    fn deref(&self) -> &Connection<'d, S> {
        self.connection
    }
}

impl<'d, S: Storage> DerefMut for Transaction<'_, 'd, S> {
    fn deref_mut(&mut self) -> &mut Connection<'d, S> {
        self.connection
    }
}
