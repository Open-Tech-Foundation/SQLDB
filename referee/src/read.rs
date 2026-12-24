//! Reads whole databases with SQLDB's storage and compares every table and index
//! with what SQLite says is in it.
//!
//! What a file holds is not what a query returns: a row number stands in for
//! its column, whole reals are kept as integers, columns added later are absent
//! from older rows, and some columns are only calculated. SQLite's own account
//! of the schema says which of these to undo here.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use otf_sqldb_format::{PageNumber, Record, Value as Stored};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Cursor, MemoryStorage, Reader, Role, Storage};
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use rusqlite::types::{Value as Sql, ValueRef};

use crate::generate;
use crate::integrity::check_reader;
use crate::pool::Scratch;
use crate::slt::{self, Expected};

type Row = Vec<Value>;

/// A value whose text need not be UTF-8, and whose reals compare by their bits.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Value {
    Null,
    Int(i64),
    Real(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl From<ValueRef<'_>> for Value {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(value) => Self::Int(value),
            ValueRef::Real(value) => Self::Real(value.to_bits()),
            ValueRef::Text(text) => Self::Text(text.to_vec()),
            ValueRef::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }
}

impl From<Stored<'_>> for Value {
    fn from(value: Stored<'_>) -> Self {
        match value {
            Stored::Null => Self::Null,
            Stored::Integer(value) => Self::Int(value),
            Stored::Real(value) => Self::Real(value.to_bits()),
            Stored::Text(text) => Self::Text(text.to_vec()),
            Stored::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }
}

/// How much was compared.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Count {
    /// Tables, the schema among them.
    pub tables: usize,
    /// Indexes.
    pub indexes: usize,
    /// Rows and index entries.
    pub entries: usize,
}

/// What came of reading many databases.
#[derive(Debug, Default)]
pub struct Summary {
    /// How many files of each source agree.
    pub files: BTreeMap<&'static str, usize>,
    /// What was compared in them.
    pub count: Count,
    /// Files that SQLite does not read either, with its reason.
    pub refused: Vec<String>,
    /// Differences, each with the file it is in.
    pub findings: Vec<String>,
}

/// One database to read.
#[derive(Debug, Clone)]
pub enum Source {
    /// A random one, from this seed.
    Generated(u64),
    /// What the statements of an SQL Logic Test script make.
    Script(PathBuf),
    /// A file, which is copied and never opened itself.
    File(PathBuf),
}

impl Source {
    fn kind(&self) -> &'static str {
        match self {
            Self::Generated(_) => "generated",
            Self::Script(_) => "SQL Logic Test scripts",
            Self::File(_) => "found",
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Generated(seed) => format!("seed {seed}"),
            Self::Script(path) | Self::File(path) => path.display().to_string(),
        }
    }

    /// Makes the database at `path`.
    fn make(&self, path: &Path) -> Result<Option<Connection>, String> {
        let text = |error: rusqlite::Error| error.to_string();
        match self {
            Self::Generated(seed) => generated(*seed, path).map(Some).map_err(text),
            Self::Script(script) => {
                let content = std::fs::read(script).map_err(|error| error.to_string())?;
                let connection = Connection::open(path).map_err(text)?;
                connection
                    .execute_batch("PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; BEGIN")
                    .map_err(text)?;
                for record in slt::parse(&String::from_utf8_lossy(&content))? {
                    if record.expected == Expected::Ok {
                        // Some only work on a database left by another script.
                        let _ = connection.execute_batch(&record.sql);
                    }
                }
                if !connection.is_autocommit() {
                    connection.execute_batch("COMMIT").map_err(text)?;
                }
                Ok(Some(connection))
            }
            Self::File(from) => {
                for end in ["", "-wal", "-journal"] {
                    let part = |path: &Path| PathBuf::from(format!("{}{end}", path.display()));
                    if part(from).exists() {
                        std::fs::copy(part(from), part(path)).map_err(|error| error.to_string())?;
                    }
                }
                Ok(None)
            }
        }
    }
}

/// Every database under a directory, in order.
///
/// # Errors
///
/// When there is none.
pub fn files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let mut left = vec![root.to_path_buf()];
    while let Some(path) = left.pop() {
        if path.is_dir() {
            let entries = std::fs::read_dir(&path).map_err(|error| error.to_string())?;
            left.extend(entries.flatten().map(|entry| entry.path()));
        } else if path.extension().is_some_and(|end| end == "db") {
            found.push(path);
        }
    }
    found.sort();
    if found.is_empty() {
        return Err(format!("no databases in {}", root.display()));
    }
    Ok(found)
}

/// Reads each of them, several at once.
///
/// # Errors
///
/// When a database cannot be made: the tool's own failure.
pub fn many(sources: &[Source], jobs: usize) -> Result<Summary, String> {
    let next = AtomicUsize::new(0);
    let summary = Mutex::new(Summary::default());
    let work = || -> Result<(), String> {
        let scratch = Scratch::new().map_err(|error| error.to_string())?;
        while let Some(source) = sources.get(next.fetch_add(1, Ordering::Relaxed)) {
            scratch.clear().map_err(|error| error.to_string())?;
            let path = scratch.0.join("a.db");
            let result = one(source, &path).map_err(|error| format!("{}: {error}", source.name()));
            let mut summary = summary.lock().map_err(|error| error.to_string())?;
            match result? {
                Verdict::Same(count) => {
                    *summary.files.entry(source.kind()).or_default() += 1;
                    summary.count.tables += count.tables;
                    summary.count.indexes += count.indexes;
                    summary.count.entries += count.entries;
                }
                Verdict::Refused(why) => {
                    summary.refused.push(format!("{}: {why}", source.name()));
                }
                Verdict::Differs(what) => {
                    summary.findings.push(format!("{}: {what}", source.name()));
                }
            }
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs.max(1)).map(|_| scope.spawn(work)).collect();
        for worker in workers {
            worker.join().map_err(|_| "a worker panicked")??;
        }
        Ok::<(), String>(())
    })?;
    let mut summary = summary.into_inner().map_err(|error| error.to_string())?;
    summary.refused.sort();
    summary.findings.sort();
    Ok(summary)
}

/// What came of one database.
#[derive(Debug)]
pub enum Verdict {
    /// All that is in it was read the same.
    Same(Count),
    /// SQLite cannot read it or finds it damaged.
    Refused(String),
    /// What differs.
    Differs(String),
}

/// Makes one database at `path`, reads it, and compares.
///
/// # Errors
///
/// When it cannot be made.
pub fn one(source: &Source, path: &Path) -> Result<Verdict, String> {
    // Open while we read, or SQLite would remove the WAL.
    let open = source.make(path)?;
    let storage = MemoryStorage::new();
    for (role, end) in [
        (Role::Database, ""),
        (Role::Wal, "-wal"),
        (Role::Journal, "-journal"),
    ] {
        let part = PathBuf::from(format!("{}{end}", path.display()));
        if part.exists() {
            let bytes = std::fs::read(part).map_err(|error| error.to_string())?;
            storage
                .write(role, 0, &bytes)
                .map_err(|error| error.to_string())?;
        }
    }
    let connection = match open {
        Some(connection) => connection,
        None => Connection::open(path).map_err(|error| error.to_string())?,
    };
    let sound = connection.query_row("PRAGMA integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    });
    match sound {
        Ok(text) if text == "ok" => {}
        Ok(text) => return Ok(Verdict::Refused(text)),
        Err(error) => return Ok(Verdict::Refused(error.to_string())),
    }
    let result = catch_unwind(AssertUnwindSafe(|| compare(&connection, storage)));
    Ok(match result {
        Ok(Ok(count)) => Verdict::Same(count),
        Ok(Err(what)) => Verdict::Differs(what),
        Err(_) => Verdict::Differs("our reader panicked".into()),
    })
}

type Outcome<T> = Result<T, String>;

fn told(error: rusqlite::Error) -> String {
    format!("SQLite: {error}")
}

fn select(connection: &Connection, sql: &str) -> Outcome<Vec<Row>> {
    let failed = |error| format!("{} in {sql}", told(error));
    let mut statement = connection.prepare(sql).map_err(failed)?;
    let columns = statement.column_count();
    let mut rows = statement.raw_query();
    let mut found = Vec::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let row: rusqlite::Result<Row> = (0..columns)
            .map(|index| Ok(row.get_ref(index)?.into()))
            .collect();
        found.push(row.map_err(failed)?);
    }
    Ok(found)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A column as `PRAGMA table_xinfo` tells of it.
struct Column {
    name: String,
    real: bool,
    declared: String,
    default: Option<String>,
    strict: bool,
    /// Calculated when read, and so not stored.
    calculated: bool,
}

struct Table {
    name: String,
    columns: Vec<Column>,
    /// Which column is another name for the row number.
    alias: Option<usize>,
    /// The name by which SQL can ask for the row number. `None` in a table
    /// WITHOUT ROWID, or when columns have taken them all.
    rowid: Option<&'static str>,
    without_rowid: bool,
}

impl Column {
    /// Its value in rows from before it was added.
    fn absent(&self) -> Outcome<Value> {
        let Some(default) = &self.default else {
            return Ok(Value::Null);
        };
        let memory = Connection::open_in_memory().map_err(told)?;
        let end = if self.strict { "STRICT" } else { "" };
        let declared = &self.declared;
        memory
            .execute_batch(&format!(
                "CREATE TABLE d(a {declared} DEFAULT ({default})) {end}; INSERT INTO d DEFAULT VALUES"
            ))
            .map_err(told)?;
        let rows = select(&memory, "SELECT a FROM d")?;
        Ok(rows.into_iter().flatten().next().unwrap_or(Value::Null))
    }
}

/// Whether a column holds reals, by the rules for declared types.
fn holds_reals(declared: &str) -> bool {
    let declared = declared.to_ascii_uppercase();
    let has = |part: &str| declared.contains(part);
    !["INT", "CHAR", "CLOB", "TEXT", "BLOB"]
        .iter()
        .any(|part| has(part))
        && ["REAL", "FLOA", "DOUB"].iter().any(|part| has(part))
}

fn table(connection: &Connection, name: &str, without_rowid: bool, strict: bool) -> Outcome<Table> {
    let mut statement = connection
        .prepare("SELECT name, type, dflt_value, pk, hidden FROM pragma_table_xinfo(?)")
        .map_err(told)?;
    let rows = statement.query_map([name], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    });
    let (mut columns, mut keys, mut alias) = (Vec::new(), 0, None);
    for row in rows.map_err(told)? {
        let (name, declared, default, key, hidden) = row.map_err(told)?;
        keys += usize::from(key > 0);
        if key > 0 && declared.eq_ignore_ascii_case("INTEGER") {
            alias = Some(columns.len());
        }
        columns.push(Column {
            name,
            real: holds_reals(&declared),
            declared,
            default,
            strict,
            calculated: hidden == 2,
        });
    }
    // `INTEGER PRIMARY KEY DESC` is an ordinary column with an index.
    let indexed: i64 = connection
        .query_row(
            "SELECT count(*) FROM pragma_index_list(?) WHERE origin = 'pk'",
            [name],
            |row| row.get(0),
        )
        .map_err(told)?;
    if keys != 1 || indexed > 0 || without_rowid {
        alias = None;
    }
    let taken = |name: &&str| {
        !columns
            .iter()
            .any(|column| column.name.eq_ignore_ascii_case(name))
    };
    let rowid = ["rowid", "_rowid_", "oid"].into_iter().find(taken);
    Ok(Table {
        name: name.to_owned(),
        columns,
        alias,
        rowid: rowid.filter(|_| !without_rowid),
        without_rowid,
    })
}

type Memory<'r> = Cursor<'r, Reader<MemoryStorage>>;

/// Every entry of a tree, with its row number if it has one. Reads it both ways.
fn scan(cursor: &mut Memory<'_>) -> Outcome<Vec<(Option<i64>, Row)>> {
    let ours = |error: otf_sqldb_storage::Error| format!("we: {error}");
    let damaged = |error: otf_sqldb_format::Error| format!("we: {error}");
    let mut found = Vec::new();
    let mut on = cursor.first().map_err(ours)?;
    while on {
        let record = cursor.record().map_err(ours)?.ok_or("we: no record")?;
        let values: Result<Row, _> = Record::parse(&record)
            .map_err(damaged)?
            .values()
            .map(|value| value.map(Value::from))
            .collect();
        found.push((cursor.rowid().map_err(ours)?, values.map_err(damaged)?));
        on = cursor.forward().map_err(ours)?;
    }
    let mut left = found.len();
    let mut on = cursor.last().map_err(ours)?;
    while on {
        left = left.checked_sub(1).ok_or("we: more entries backward")?;
        if cursor.rowid().map_err(ours)? != found[left].0 {
            return Err("we: another order backward".into());
        }
        on = cursor.backward().map_err(ours)?;
    }
    if left > 0 {
        return Err("we: fewer entries backward".into());
    }
    Ok(found)
}

/// Undoes how reals are stored.
fn real(value: Value, column: &Column) -> Value {
    match value {
        #[allow(clippy::cast_precision_loss)]
        Value::Int(value) if column.real => Value::Real((value as f64).to_bits()),
        other => other,
    }
}

fn same(what: &str, ours: &[Row], theirs: &[Row]) -> Outcome<()> {
    if ours.len() != theirs.len() {
        let (ours, theirs) = (ours.len(), theirs.len());
        return Err(format!(
            "{what}: we read {ours} entries, SQLite has {theirs}"
        ));
    }
    let Some(at) = (0..ours.len()).find(|at| ours[*at] != theirs[*at]) else {
        return Ok(());
    };
    let short = |row: &Row| format!("{row:?}").chars().take(300).collect::<String>();
    Err(format!(
        "{what}, entry {at}: we read {}, SQLite {}",
        short(&ours[at]),
        short(&theirs[at])
    ))
}

fn compare(connection: &Connection, storage: MemoryStorage) -> Outcome<Count> {
    let mut count = Count::default();
    // Of every size, from one page to all of the file.
    let size = storage.size(Role::Database).ok().flatten().unwrap_or(0);
    let cache = [0, 40_000, 1 << 24][usize::try_from(size / 512 % 3).unwrap_or(0)];
    let Some(reader) =
        Reader::with_cache(storage, cache).map_err(|error| format!("we: {error}"))?
    else {
        let rows = select(connection, "SELECT 1 FROM sqlite_schema")?;
        return if rows.is_empty() {
            Ok(count)
        } else {
            Err("we find it empty".into())
        };
    };
    let problems = reader.check(1).map_err(|error| format!("we: {error}"))?;
    if let Some(problem) = problems.first() {
        return Err(format!("only our check finds: {problem}"));
    }

    let read = crate::schema::read(&reader).map_err(|error| format!("we: {error}"))?;
    crate::schema::compare(connection, &read).map_err(|what| format!("the schema: {what}"))?;

    // The schema first, as the rest is found through it.
    let schema = scan(&mut reader.table(PageNumber::MIN))?;
    let rows: Vec<Row> = schema.iter().map(|(_, row)| row.clone()).collect();
    let sql = "SELECT * FROM sqlite_schema ORDER BY rowid";
    same("the schema", &rows, &select(connection, sql)?)?;
    count.tables += 1;
    count.entries += rows.len();
    let mut roots = BTreeMap::new();
    let mut texts = BTreeMap::new();
    for row in rows {
        let [
            Value::Text(kind),
            Value::Text(name),
            _,
            Value::Int(root),
            sql,
        ] = &row[..]
        else {
            return Err("an odd row in the schema".into());
        };
        // Turso writes them in lower case here, and as they are in the SQL.
        let name = String::from_utf8_lossy(name).to_ascii_lowercase();
        if let Value::Text(sql) = sql {
            texts.insert(name.clone(), String::from_utf8_lossy(sql).into_owned());
        }
        let root = u32::try_from(*root).ok().and_then(PageNumber::new);
        if let Some(root) = root.filter(|_| kind == b"table" || kind == b"index") {
            roots.insert(name, root);
        }
    }

    let mut statement = connection
        .prepare(
            "SELECT name, wr, strict FROM pragma_table_list
             WHERE schema = 'main' AND type IN ('table', 'shadow') AND name <> 'sqlite_schema'",
        )
        .map_err(told)?;
    let tables = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
    });
    for row in tables.map_err(told)? {
        let (name, without_rowid, strict) = row.map_err(told)?;
        let table = table(connection, &name, without_rowid, strict)?;
        if !without_rowid {
            let root = roots
                .remove(&name.to_ascii_lowercase())
                .ok_or(format!("{name} has no root"))?;
            count.entries += rowid_table(connection, &table, &mut reader.table(root))?;
        }
        count.tables += 1;
        for index in indexes(connection, &table)? {
            // The tree of a table WITHOUT ROWID is that of its primary key.
            let own = without_rowid && index.origin == "pk";
            let stored = if own { &name } else { &index.name };
            let root = roots
                .remove(&stored.to_ascii_lowercase())
                .ok_or(format!("{stored} has no root"))?;
            let sql = texts
                .get(&index.name.to_ascii_lowercase())
                .map(String::as_str);
            let mut cursor = reader.index(root);
            count.entries += index_entries(connection, &table, &index, sql, &mut cursor)?;
            count.indexes += usize::from(!own);
        }
    }
    if let Some(name) = roots.keys().next() {
        return Err(format!("{name} was not compared"));
    }

    // Last, so that it does not hide what is read wrongly.
    let problems = check_reader(&reader, 100).map_err(|error| format!("we: {error}"))?;
    // Some definitions call functions that we do not have yet, and we say so. SQLite
    // never looks at what stands before `IN ()`, so that it can name a lost column.
    let empty = "SELECT count(*) FROM sqlite_schema WHERE sql LIKE '%IN ()%'";
    let empty = select(connection, empty)? != select(connection, "SELECT 0")?;
    let is_known = |problem: &String| {
        let unchecked = problem.starts_with("cannot check the rows");
        unchecked && (empty || problem.contains("not supported: the function"))
    };
    if let Some(problem) = problems.iter().find(|problem| !is_known(problem)) {
        return Err(format!("only our check finds: {problem}"));
    }
    Ok(count)
}

fn rowid_table(connection: &Connection, table: &Table, cursor: &mut Memory<'_>) -> Outcome<usize> {
    let stored: Vec<usize> = (0..table.columns.len())
        .filter(|index| !table.columns[*index].calculated)
        .collect();
    let mut ours = Vec::new();
    for (rowid, values) in scan(cursor)? {
        let rowid = rowid.ok_or("a row without a number")?;
        if values.len() > stored.len() {
            return Err(format!("{}: a row with too many values", table.name));
        }
        let mut row = vec![Value::Int(rowid)];
        let mut values = values.into_iter();
        for index in &stored {
            let column = &table.columns[*index];
            let value = values.next();
            row.push(if table.alias == Some(*index) {
                // Empty, or as Turso writes it, a copy. SQLite looks at neither.
                Value::Int(rowid)
            } else if let Some(value) = value {
                real(value, column)
            } else {
                column.absent()?
            });
        }
        ours.push(row);
    }
    let names: Vec<_> = stored
        .iter()
        .map(|index| quoted(&table.columns[*index].name))
        .collect();
    let names = names.join(", ");
    let from = quoted(&table.name);
    let sql = if let Some(rowid) = table.rowid {
        format!("SELECT {rowid}, {names} FROM {from} NOT INDEXED ORDER BY {rowid}")
    } else {
        // SQL cannot name the row number. The table is still read in its order.
        for row in &mut ours {
            row.remove(0);
        }
        format!("SELECT {names} FROM {from} NOT INDEXED")
    };
    same(&table.name, &ours, &select(connection, &sql)?)?;
    Ok(ours.len())
}

struct Index {
    name: String,
    origin: String,
    partial: bool,
    /// The column each value is of: -1 is the row number, -2 an expression.
    terms: Vec<(i64, bool, String)>,
}

fn indexes(connection: &Connection, table: &Table) -> Outcome<Vec<Index>> {
    let mut list = connection
        .prepare("SELECT name, origin, partial FROM pragma_index_list(?)")
        .map_err(told)?;
    let rows = list.query_map([&table.name], |row| {
        Ok(Index {
            name: row.get(0)?,
            origin: row.get(1)?,
            partial: row.get(2)?,
            terms: Vec::new(),
        })
    });
    let mut found: Vec<Index> = rows
        .map_err(told)?
        .collect::<rusqlite::Result<_>>()
        .map_err(told)?;
    for index in &mut found {
        let mut terms = connection
            .prepare("SELECT cid, desc, coll FROM pragma_index_xinfo(?) ORDER BY seqno")
            .map_err(told)?;
        let rows = terms.query_map([&index.name], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        });
        index.terms = rows
            .map_err(told)?
            .collect::<rusqlite::Result<_>>()
            .map_err(told)?;
    }
    Ok(found)
}

fn index_entries(
    connection: &Connection,
    table: &Table,
    index: &Index,
    sql: Option<&str>,
    cursor: &mut Memory<'_>,
) -> Outcome<usize> {
    let what = format!("index {}", index.name);
    let (written, filter) = sql.map(parts).unwrap_or_default();
    if index.partial && filter.is_none() {
        return Err(format!("{what}: its WHERE was not found"));
    }
    let mut names = Vec::new();
    let mut order = Vec::new();
    for (place, (column, descending, collation)) in index.terms.iter().enumerate() {
        let name = match *column {
            -1 => match table.rowid {
                Some(rowid) => rowid.to_owned(),
                // Its value is compared through the column that has the name.
                None => match table.alias {
                    Some(alias) => quoted(&table.columns[alias].name),
                    None => return Err(format!("{what}: no name for the row number")),
                },
            },
            -2 => written
                .get(place)
                .ok_or(format!("{what}: no expression {place}"))?
                .clone(),
            column => usize::try_from(column)
                .ok()
                .and_then(|column| table.columns.get(column))
                .map(|column| quoted(&column.name))
                .ok_or(format!("{what}: no column {column}"))?,
        };
        let direction = if *descending { "DESC" } else { "ASC" };
        // By its place among the results, as an expression that is a number would
        // be taken for one.
        order.push(format!(
            "{} COLLATE {} {direction}",
            place + 1,
            quoted(collation)
        ));
        names.push(name);
    }
    let sql = format!(
        "SELECT {} FROM {} NOT INDEXED {} ORDER BY {}",
        names.join(", "),
        quoted(&table.name),
        filter.map_or(String::new(), |filter| format!("WHERE {filter}")),
        order.join(", ")
    );
    let mut ours = Vec::new();
    for (_, values) in scan(cursor)? {
        if values.len() != index.terms.len() && !table.without_rowid {
            return Err(format!("{what}: an entry of {} values", values.len()));
        }
        let mut row = Row::new();
        let mut values = values.into_iter();
        for (column, ..) in &index.terms {
            let column = usize::try_from(*column)
                .ok()
                .and_then(|column| table.columns.get(column));
            row.push(match (values.next(), column) {
                (Some(value), Some(column)) => real(value, column),
                (Some(value), None) => value,
                // Added to a table WITHOUT ROWID after this row.
                (None, Some(column)) => column.absent()?,
                (None, None) => return Err(format!("{what}: an entry without its row")),
            });
        }
        ours.push(row);
    }
    same(&what, &ours, &select(connection, &sql)?)?;
    Ok(ours.len())
}

/// The terms of a `CREATE INDEX` without their direction, and its `WHERE`.
fn parts(sql: &str) -> (Vec<String>, Option<String>) {
    let mut terms = Vec::new();
    let (mut depth, mut start, mut end) = (0, 0, sql.len());
    let mut quote = None;
    for (at, letter) in sql.char_indices() {
        if let Some(close) = quote {
            if letter == close {
                quote = None;
            }
            continue;
        }
        match letter {
            '\'' | '"' | '`' => quote = Some(letter),
            '[' => quote = Some(']'),
            '(' => {
                depth += 1;
                if depth == 1 {
                    start = at + 1;
                }
            }
            ')' | ',' if depth == 1 => {
                terms.push(term(&sql[start..at]));
                start = at + 1;
                if letter == ')' {
                    end = at + 1;
                    break;
                }
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    let rest = sql[end..].trim();
    let filter = rest
        .get(..5)
        .filter(|word| word.eq_ignore_ascii_case("WHERE"))
        .map(|_| rest[5..].to_owned());
    (terms, filter)
}

fn term(text: &str) -> String {
    let text = text.trim();
    for direction in ["ASC", "DESC"] {
        let cut = text.len().saturating_sub(direction.len());
        if let (Some(before), Some(end)) = (text.get(..cut), text.get(cut..))
            && end.eq_ignore_ascii_case(direction)
            && before.ends_with([' ', ')', '\n', '\t'])
        {
            return before.trim().to_owned();
        }
    }
    text.to_owned()
}

/// A random database: the schema of a case for [`diff`](crate::diff), in a file of any kind,
/// with more and larger rows.
fn generated(seed: u64, path: &Path) -> rusqlite::Result<Connection> {
    let mut rng = Rng::new(seed ^ 0x5eed);
    let size = 512_usize << rng.index(8);
    let connection = Connection::open(path)?;
    // Schema format 1, in which DESC in an index means nothing.
    let old = rng.percent(15);
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, old)?;
    let vacuum = ["NONE", "NONE", "FULL", "INCREMENTAL"][rng.index(4)];
    let journal = ["MEMORY", "WAL"][rng.index(2)];
    connection.execute_batch(&format!(
        "PRAGMA page_size = {size}; PRAGMA auto_vacuum = {vacuum}; PRAGMA synchronous = OFF;
         PRAGMA journal_mode = {journal}; PRAGMA wal_autocheckpoint = {}",
        [0, 10, 1000][rng.index(3)]
    ))?;
    // Any of these may fail: not every statement of a case is right.
    let run = |sql: &str| drop(connection.execute_batch(sql));
    for sql in generate::case(seed) {
        run(&sql);
    }
    if !connection.is_autocommit() {
        connection.execute_batch("COMMIT")?;
    }
    let names: Vec<String> = connection
        .prepare(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for round in 0..2 {
        for name in &names {
            let name = quoted(name);
            fill(&connection, &mut rng, &name, size)?;
            if rng.percent(40) {
                run(&format!("DELETE FROM {name} WHERE abs(random()) % 3 = 0"));
            }
            if round == 0 && rng.percent(40) {
                let default = [
                    "TEXT DEFAULT 'later'",
                    "REAL DEFAULT 5",
                    "INTEGER DEFAULT -9",
                    "DEFAULT x'00ff'",
                    "NUMERIC DEFAULT '12'",
                    "",
                ][rng.index(6)];
                run(&format!("ALTER TABLE {name} ADD COLUMN added {default}"));
            }
            if rng.percent(20) {
                run(&format!(
                    "CREATE INDEX added{round} ON {name}(1 + rowid DESC)"
                ));
            }
        }
    }
    if rng.percent(10) {
        run("VACUUM");
    } else if vacuum == "INCREMENTAL" {
        run("PRAGMA incremental_vacuum(3)");
    }
    if rng.percent(20) {
        run("ANALYZE");
    }
    Ok(connection)
}

/// Adds up to a few hundred rows with values of any type and size.
fn fill(
    connection: &Connection,
    rng: &mut Rng,
    name: &str,
    page_size: usize,
) -> rusqlite::Result<()> {
    let columns = connection
        .prepare(&format!("SELECT * FROM {name}"))?
        .column_count();
    let marks = vec!["?"; columns].join(", ");
    let most = if page_size > 8192 { 60 } else { 250 };
    let rows = rng.index(most);
    connection.execute_batch("BEGIN")?;
    // Generated columns take no value, so this fails for tables that have them.
    if let Ok(mut insert) =
        connection.prepare(&format!("INSERT OR IGNORE INTO {name} VALUES ({marks})"))
    {
        for _ in 0..rows {
            let values = (0..columns).map(|_| any(rng, page_size));
            let _ = insert.execute(rusqlite::params_from_iter(values));
        }
    }
    if !connection.is_autocommit() {
        connection.execute_batch("COMMIT")?;
    }
    Ok(())
}

fn any(rng: &mut Rng, page_size: usize) -> Sql {
    match rng.index(9) {
        0 => Sql::Null,
        1 | 2 => {
            let value = (rng.below(u64::MAX) >> rng.below(64)).cast_signed();
            Sql::Integer(if rng.percent(50) { !value } else { value })
        }
        // Whole, and so stored as integers in a column of reals; and not.
        3 => Sql::Real(f64::from(rng.below(1 << 20) as u32) - 500_000.0),
        4 => Sql::Real(f64::from(rng.below(9000) as u32) / 7.0),
        5 => Sql::Text(["", "a", "A", "a ", "é", "10", "1e3"][rng.index(7)].into()),
        6 => Sql::Text("word ".repeat(rng.index(20))),
        7 => Sql::Text("long ".repeat(rng.index(page_size / 2))),
        _ => Sql::Blob(vec![0xab; rng.index(page_size + page_size / 8)]),
    }
}

/// Tells what was read, with every difference.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut out = String::from("# Files read by SQLDB, compared with SQLite\n\n");
    for (kind, files) in &summary.files {
        out.push_str(&format!("- {files} files the same: {kind}\n"));
    }
    let count = summary.count;
    out.push_str(&format!(
        "- in them {} tables, {} indexes, {} rows and entries\n",
        count.tables, count.indexes, count.entries
    ));
    out.push_str(&format!(
        "- {} files SQLite does not accept either\n- {} files differ\n",
        summary.refused.len(),
        summary.findings.len()
    ));
    for (title, list) in [
        ("Different", &summary.findings),
        ("Refused by SQLite", &summary.refused),
    ] {
        if !list.is_empty() {
            out.push_str(&format!("\n## {title}\n\n"));
            for one in list.iter().take(40) {
                out.push_str(&format!("- {}\n", one.replace('\n', " ")));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Scratch;

    /// Compares SQLite's view of a database with our reading of a changed copy.
    fn changed(sql: &str, change: impl Fn(&mut Vec<u8>, &mut Vec<u8>)) -> Outcome<Count> {
        let scratch = Scratch::new().unwrap();
        let path = scratch.0.join("a.db");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(sql).unwrap();
        let mut database = std::fs::read(&path).unwrap();
        let mut wal = std::fs::read(scratch.0.join("a.db-wal")).unwrap_or_default();
        change(&mut database, &mut wal);
        let storage = MemoryStorage::new();
        storage.write(Role::Database, 0, &database).unwrap();
        storage.write(Role::Wal, 0, &wal).unwrap();
        compare(&connection, storage)
    }

    /// Changes the last place that has this, or every place: `ALTER TABLE`
    /// leaves old rows in the free space of a page.
    fn replace(bytes: &mut [u8], from: &[u8], to: &[u8], every: bool) {
        let places = (0..bytes.len()).filter(|at| bytes[*at..].starts_with(from));
        let mut places: Vec<_> = places.collect();
        if !every {
            places.drain(..places.len() - 1);
        }
        for at in places {
            bytes[at..at + to.len()].copy_from_slice(to);
        }
    }

    const TABLES: &str = "
        CREATE TABLE t(id INTEGER PRIMARY KEY, a, r REAL);
        CREATE INDEX plain ON t(a COLLATE NOCASE DESC);
        CREATE INDEX part ON t(upper(a), 7) WHERE r > 1;
        CREATE TABLE w(a, k PRIMARY KEY, r REAL) WITHOUT ROWID;
        INSERT INTO t VALUES (1, 'first', 2), (2, 'second', 2.5), (3, 'third', 0), (4, 'FIRST', 9);
        INSERT INTO w VALUES ('some', 'key', 3), ('more', 'other', 4);
        ALTER TABLE t ADD COLUMN later REAL DEFAULT 5;
        ALTER TABLE w ADD COLUMN later DEFAULT 'x';
        INSERT INTO t VALUES (9, 'ninth', 1, 7);";

    #[test]
    fn what_is_the_same() {
        let count = changed(TABLES, |_, _| ()).unwrap();
        assert_eq!((count.tables, count.indexes), (3, 2));
        // The schema's rows; five rows in t, two in w; five and three entries.
        assert_eq!(count.entries, 4 + 5 + 2 + 5 + 3);
    }

    #[test]
    fn what_differs() {
        for (from, to, what) in [
            (&b"ninth"[..], &b"nonth"[..], "index plain"),
            (b"SECOND", b"SECONE", "index part"),
            (b"othermore", b"othesmore", "index sqlite_autoindex_w_1"),
            (b"CREATE TABLE w(a", b"CREATE TABLE w(b", "the schema"),
        ] {
            let found = changed(TABLES, |database, _| {
                replace(database, from, to, what != "index plain")
            });
            let found = found.unwrap_err();
            assert!(found.starts_with(what), "{what}: {found}");
        }
        // The row itself, which comes before the entry of its index.
        let row = |database: &mut Vec<u8>, _: &mut Vec<u8>| {
            let at = database.windows(5).position(|part| part == b"ninth");
            database[at.unwrap()] = b'm';
        };
        let found = changed(TABLES, row).unwrap_err();
        assert!(found.starts_with("t, entry 4"), "{found}");
    }

    #[test]
    fn a_state_from_before() {
        let sql = format!("PRAGMA journal_mode = WAL; {TABLES}");
        assert!(changed(&sql, |_, _| ()).is_ok());
        let last = changed(&sql, |_, wal| wal.truncate(wal.len() - 1));
        assert!(last.is_err());
    }

    /// The random databases are of every kind.
    #[test]
    fn how_varied_they_are() {
        let scratch = Scratch::new().unwrap();
        let path = scratch.0.join("a.db");
        let mut seen = std::collections::BTreeSet::new();
        for seed in 0..120 {
            scratch.clear().unwrap();
            let connection = generated(seed, &path).unwrap();
            let mut have = |what: &'static str, sql: &str| {
                let rows = select(&connection, sql).unwrap();
                if rows.iter().flatten().any(|value| *value != Value::Int(0)) {
                    seen.insert(what);
                }
            };
            have(
                "without rowid",
                "SELECT wr FROM pragma_table_list WHERE schema = 'main'",
            );
            have(
                "strict",
                "SELECT strict FROM pragma_table_list WHERE schema = 'main'",
            );
            have(
                "partial",
                "SELECT 1 FROM sqlite_schema WHERE type = 'index' AND sql LIKE '% WHERE %'",
            );
            have(
                "added",
                "SELECT 1 FROM sqlite_schema WHERE sql LIKE '%added%'",
            );
            have("free pages", "PRAGMA freelist_count");
            have("auto_vacuum", "PRAGMA auto_vacuum");
            let bytes = std::fs::read(&path).unwrap();
            if bytes[47] == 1 {
                seen.insert("schema format 1");
            }
            if std::fs::metadata(scratch.0.join("a.db-wal")).is_ok_and(|wal| wal.len() > 32) {
                seen.insert("a WAL");
            }
            seen.insert(match bytes[16..18] {
                [0, 1] => "65536",
                [2, 0] => "512",
                _ => "another size",
            });
        }
        assert_eq!(seen.len(), 11, "{seen:?}");
    }

    #[test]
    fn the_parts_of_an_index() {
        let (terms, filter) = parts(
            "CREATE INDEX \"i(\" ON t(a DESC, (b || ',)') COLLATE NOCASE asc, [x,y], descr) where a > (1)",
        );
        assert_eq!(terms, ["a", "(b || ',)') COLLATE NOCASE", "[x,y]", "descr"]);
        assert_eq!(filter.as_deref(), Some(" a > (1)"));
        assert_eq!(parts("CREATE INDEX i ON t(a)").1, None);
    }

    #[test]
    fn which_columns_hold_reals() {
        for (declared, expected) in [
            ("REAL", true),
            ("double precision", true),
            ("FLOAT", true),
            ("FLOATING POINT", false),
            ("NUMERIC", false),
            ("", false),
            ("TEXT", false),
        ] {
            assert_eq!(holds_reals(declared), expected, "{declared}");
        }
    }
}
