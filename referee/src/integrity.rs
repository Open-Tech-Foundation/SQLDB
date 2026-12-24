//! `integrity_check`, `quick_check` and `foreign_key_check` of databases whose rows,
//! indexes and definitions do not fit together, beside those of SQLite.
//!
//! SQLite makes each database. What is wrong with it comes from changing definitions
//! behind its back, and from changing rows while it does not know of an index. Pages
//! and trees stay whole: `tests/check.rs` compares what is found when they are not.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb::{Database, MemoryStorage, Options, Value};
use otf_sqldb_engine::{Checker, Checking, QueryLimits, RunLimits, Session};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Reader, Role, Storage};
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;

/// What was compared.
#[derive(Debug, Default)]
pub struct Summary {
    /// Databases.
    pub databases: u64,
    /// Those that SQLite calls sound.
    pub sound: u64,
    /// Problems that both found.
    pub problems: u64,
    /// Indexes that only we call out of order. SQLite looks each row up, which can
    /// succeed all the same.
    pub order: u64,
    /// Rows that `foreign_key_check` gave.
    pub keys: u64,
    /// Scripts that make a database, and what differs.
    pub findings: Vec<(String, String)>,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// What we find in a file of any kind, also one that we can only read, which no
/// connection opens yet.
///
/// # Errors
///
/// When it cannot be checked.
pub fn check_reader(reader: &Reader<MemoryStorage>, most: usize) -> Result<Vec<String>, String> {
    let problems = reader.check(most).map_err(text)?;
    let mut problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
    let checking = Checking {
        query: &QueryLimits::default(),
        run: RunLimits::default(),
        stop: None,
        session: Session::default(),
        quick: false,
        most,
    };
    match crate::schema::read(reader) {
        Ok(schema) => {
            let mut checker = Checker::new(reader, &checking, problems);
            for table in schema.tables() {
                checker.table(&schema, table).map_err(text)?;
            }
            problems = checker.finish();
        }
        Err(error) => problems.push(error.to_string()),
    }
    Ok(problems)
}

/// How often each line is there.
type Lines = BTreeMap<String, u64>;

fn count(lines: impl IntoIterator<Item = String>) -> Lines {
    let mut all = Lines::new();
    for line in lines {
        *all.entry(line).or_default() += 1;
    }
    all
}

fn their_lines(connection: &Connection, sql: &str) -> Result<Vec<String>, String> {
    let mut statement = connection.prepare(sql).map_err(text)?;
    let width = statement.column_count();
    let mut rows = statement.query([]).map_err(text)?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next().map_err(text)? {
        let values = (0..width).map(|column| match row.get_ref_unwrap(column) {
            ValueRef::Null => "NULL".to_owned(),
            ValueRef::Integer(value) => value.to_string(),
            ValueRef::Text(value) => String::from_utf8_lossy(value).into_owned(),
            other => format!("{other:?}"),
        });
        lines.push(values.collect::<Vec<_>>().join(" "));
    }
    Ok(lines)
}

fn our_lines(database: &Database<MemoryStorage>, sql: &str) -> Result<Vec<String>, String> {
    let mut connection = database.connect();
    let mut rows = connection.query(sql, &[]).map_err(text)?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next().map_err(text)? {
        let values = row.values().map(|value| match value {
            Value::Null => "NULL".to_owned(),
            Value::Integer(value) => value.to_string(),
            Value::Text(value) => String::from_utf8_lossy(value).into_owned(),
            other => format!("{other:?}"),
        });
        lines.push(values.collect::<Vec<_>>().join(" "));
    }
    Ok(lines)
}

/// A problem without the number of its row: SQLite counts rows, and does not always
/// say which one it is. `None` for one that only we look for.
fn plain(line: &str) -> Option<String> {
    let mut words: Vec<&str> = line.split(' ').collect();
    if line.contains("out of order in index") {
        return None;
    }
    // Said in other words.
    if line.starts_with("***") || line.starts_with("page ") {
        return Some("a page".to_owned());
    }
    if let Some(place) = words
        .iter()
        .position(|word| ["row", "entry"].contains(word))
        && words
            .get(place + 1)
            .is_some_and(|word| word.parse::<i64>().is_ok())
    {
        words.remove(place + 1);
        if place > 0 && words[place - 1].ends_with(',') {
            words.remove(place);
        } else {
            words[place] = "row";
        }
    }
    let line = words.join(" ");
    // SQLite looks around for an entry whose expression came out a little different.
    let near = "stores an imprecise floating-point value for row";
    Some(match line.split_once(near) {
        Some((index, _)) => format!("row missing from {}", index.trim_end()),
        None => line.trim_end_matches(',').to_owned(),
    })
}

/// Makes a database with a script, and compares what is said about it.
///
/// # Errors
///
/// When the script cannot run at all.
fn compare(path: &Path, script: &str, summary: &mut Summary) -> Result<Option<String>, String> {
    let _ = std::fs::remove_file(path);
    // After each part SQLite reads the schema again.
    for part in script.split("\n--\n") {
        let Ok(connection) = open(path) else {
            return Ok(None);
        };
        for sql in part.split(";\n") {
            // Some rows break a constraint, and are left out.
            let _ = connection.execute_batch(sql);
        }
        // Or the file keeps a journal.
        if !connection.is_autocommit() {
            let _ = connection.execute_batch("COMMIT");
        }
    }
    // One whose schema SQLite cannot read has nothing to be compared.
    let Ok(connection) = open(path) else {
        return Ok(None);
    };
    let bytes = std::fs::read(path).map_err(text)?;
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, &bytes).map_err(text)?;
    let database = Database::open(storage, Options::default()).map_err(text)?;
    summary.databases += 1;
    for pragma in ["integrity_check", "quick_check"] {
        let sql = format!("PRAGMA {pragma}(1000000)");
        let (ours, theirs) = (our_lines(&database, &sql), their_lines(&connection, &sql));
        let (ours, theirs) = match (ours, theirs) {
            (Ok(ours), Ok(theirs)) => (ours, theirs),
            (Err(_), Err(_)) => continue,
            (Err(ours), Ok(theirs)) => {
                return Ok(Some(format!(
                    "{pragma}: we fail: {ours}, SQLite: {theirs:?}"
                )));
            }
            // Of a table that cannot be checked we say so, and go on.
            (Ok(ours), Err(theirs)) => {
                // It also fails at a calculated value of the wrong type.
                let wrong = theirs.starts_with("cannot store") && ours[0] != "ok";
                if wrong || ours.iter().any(|line| line.starts_with("cannot check")) {
                    continue;
                }
                return Ok(Some(format!(
                    "{pragma}: we say {ours:?}, SQLite fails: {theirs}"
                )));
            }
        };
        // What SQLite finds in an index that is out of order is up to chance. One whose
        // entries have too few values we do not count.
        let astray: Vec<&str> = ours
            .iter()
            .filter_map(|line| {
                let order = line.split_once("out of order in index ");
                let short = || line.strip_prefix("cannot check index ")?.split_once(':');
                order
                    .map(|(_, index)| index)
                    .or(short().map(|(index, _)| index))
            })
            .collect();
        let known = |line: &String| {
            !astray
                .iter()
                .any(|index| line.ends_with(&format!("index {index}")))
        };
        let mut own = count(ours.iter().filter_map(|line| plain(line)).filter(known));
        let mut their = count(theirs.iter().filter_map(|line| plain(line)).filter(known));
        summary.order += u64::from(!astray.is_empty());
        // We look at each entry of an index, and SQLite only at those that a row finds.
        let mut more = vec!["cannot check index", "rowid not", "non-unique"];
        if pragma == "quick_check" {
            // Of those that do not hold all rows.
            more.push("wrong #");
        }
        let before = own.len();
        own.retain(|line, number| {
            if more.iter().any(|more| line.starts_with(more)) {
                *number = their.get(line).map_or(0, |their| (*number).min(*their));
            }
            *number > 0
        });
        if own.len() < before || !astray.is_empty() {
            own.remove("ok");
            their.remove("ok");
        }
        if own != their {
            return Ok(Some(format!(
                "{pragma}:\n  ours:   {own:?}\n  SQLite: {their:?}"
            )));
        }
        summary.sound += u64::from(own.contains_key("ok"));
        summary.problems += own.values().sum::<u64>();
    }
    let sql = "PRAGMA foreign_key_check";
    match (our_lines(&database, sql), their_lines(&connection, sql)) {
        (Ok(ours), Ok(theirs)) => {
            summary.keys += ours.len() as u64;
            let (ours, theirs) = (count(ours), count(theirs));
            if ours != theirs {
                return Ok(Some(format!(
                    "{sql}:\n  ours:   {ours:?}\n  SQLite: {theirs:?}"
                )));
            }
        }
        (Err(_), Err(_)) => {}
        (ours, theirs) => return Ok(Some(format!("{sql}: {ours:?}, SQLite: {theirs:?}"))),
    }
    // The same on its own as with the others.
    let tables = "SELECT name FROM sqlite_schema WHERE type = 'table'";
    for table in our_lines(&database, tables)? {
        let sql = format!("PRAGMA integrity_check({table})");
        let one = our_lines(&database, &sql).map_err(text)?;
        let all = our_lines(&database, "PRAGMA integrity_check(1000000)").map_err(text)?;
        if one[0] != "ok" && one.len() < 100 && !one.iter().all(|line| all.contains(line)) {
            return Ok(Some(format!("{sql}: {one:?}, but of all tables {all:?}")));
        }
    }
    Ok(None)
}

fn open(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(text)?;
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA foreign_keys = OFF;
             PRAGMA writable_schema = ON; PRAGMA ignore_check_constraints = OFF",
        )
        .map_err(text)?;
    for config in [
        DbConfig::SQLITE_DBCONFIG_DEFENSIVE,
        DbConfig::SQLITE_DBCONFIG_DQS_DML,
        DbConfig::SQLITE_DBCONFIG_DQS_DDL,
    ] {
        connection.set_db_config(config, false).map_err(text)?;
    }
    Ok(connection)
}

/// No whole number that is not exactly a real: in the index of a column that became
/// `REAL`, only we find that it is not what the column says.
const VALUES: &[&str] = &[
    "NULL",
    "0",
    "1",
    "2",
    "-1",
    "1.5",
    "2.0",
    "4503599627370497",
    "'1'",
    "'1.5'",
    "'1x'",
    "'a'",
    "'A'",
    "'a '",
    "'B'",
    "''",
    "x'61'",
    "x''",
    "1e30",
    "'9e999'",
    "zeroblob(700)",
];

/// A table that can be defined in several ways, all with the same trees.
struct Shape {
    /// The end of its definition: its key and options.
    end: &'static str,
    unique: bool,
}

struct Writer {
    rng: Rng,
}

impl Writer {
    fn one<'v>(&mut self, of: &[&'v str]) -> &'v str {
        of[self.rng.index(of.len())]
    }

    /// The table `t(k, a, b, c, d)`, whose `d` may be calculated.
    fn table(&mut self, shape: &Shape, stored: Option<bool>) -> String {
        let strict = shape.end.contains("STRICT");
        let types: &[&str] = if strict {
            &["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]
        } else {
            &["", "INT", "REAL", "TEXT", "BLOB", "NUMERIC", "VARCHAR(3)"]
        };
        let mut sql = "CREATE TABLE t(k INTEGER".to_owned();
        for name in ["a", "b", "c"] {
            let _ = write!(sql, ", {name} {}", self.one(types));
            if self.rng.percent(15) {
                sql.push_str(" NOT NULL");
            }
            if self.rng.percent(20) {
                let _ = write!(sql, " COLLATE {}", self.one(&["NOCASE", "RTRIM"]));
            }
            if self.rng.percent(15) {
                sql.push_str(self.one(&[
                    " CHECK (a <> 1)",
                    " CHECK (b > 'a')",
                    " CHECK (typeof(c) <> 'blob')",
                    " CHECK (a IS NOT b)",
                    " CHECK (d OR k)",
                ]));
            }
            if name == "a" && shape.unique {
                sql.push_str(" UNIQUE");
            }
            if name == "c" && self.rng.percent(20) {
                sql.push_str(self.one(&[
                    " REFERENCES p",
                    " REFERENCES p(x)",
                    " REFERENCES gone",
                    " REFERENCES p(none)",
                    " REFERENCES t(k)",
                ]));
            }
        }
        let _ = write!(sql, ", d {}", self.one(types));
        if let Some(stored) = stored {
            let value = self.one(&["a || 'x'", "k + 1", "b", "abs(k) / 2.0", "NULL"]);
            let _ = write!(sql, " AS ({value})");
            sql.push_str(if stored { " STORED" } else { "" });
            if self.rng.percent(20) {
                sql.push_str(" NOT NULL");
            }
        } else if self.rng.percent(30) {
            let _ = write!(sql, " DEFAULT {}", self.one(&["1", "'z'", "NULL", "2.5"]));
        }
        sql.push_str(shape.end);
        sql
    }

    fn index(&mut self, name: &str) -> String {
        let unique = if self.rng.percent(25) { "UNIQUE " } else { "" };
        let mut sql = format!("CREATE {unique}INDEX {name} ON t(");
        for place in 0..=self.rng.index(2) {
            if place > 0 {
                sql.push_str(", ");
            }
            sql.push_str(self.one(&[
                "a", "b", "c", "d", "k", "a", "b", "lower(a)", "k % 3", "b * 1.0", "a || b",
            ]));
            if self.rng.percent(20) {
                let _ = write!(sql, " COLLATE {}", self.one(&["NOCASE", "RTRIM", "BINARY"]));
            }
            if self.rng.percent(25) {
                sql.push_str(" DESC");
            }
        }
        sql.push(')');
        if self.rng.percent(25) {
            let _ = write!(
                sql,
                " WHERE {}",
                self.one(&["a > 1", "b IS NOT NULL", "k % 2", "typeof(c) = 'text'"])
            );
        }
        sql
    }

    /// Something that changes rows of `t`.
    fn change(&mut self) -> String {
        let value = |own: &mut Self| own.one(VALUES).to_owned();
        let row = self.rng.index(14);
        match self.rng.index(5) {
            0 | 1 => {
                let values = [value(self), value(self), value(self)].join(", ");
                format!("INSERT INTO t(k, a, b, c) VALUES ({}, {values})", row + 1)
            }
            2 => format!("DELETE FROM t WHERE k = {row}"),
            _ => {
                let column = self.one(&["a", "b", "c", "k"]);
                format!("UPDATE t SET {column} = {} WHERE k = {row}", value(self))
            }
        }
    }

    fn script(&mut self) -> String {
        let shape = Shape {
            end: self.one(&[
                ")",
                ")",
                ", PRIMARY KEY(k))",
                ", PRIMARY KEY(k)) WITHOUT ROWID",
                ", PRIMARY KEY(b, k)) WITHOUT ROWID",
                ") STRICT",
                ", PRIMARY KEY(k)) STRICT, WITHOUT ROWID",
            ]),
            unique: self.rng.percent(30),
        };
        let stored = match self.rng.index(6) {
            0 => Some(true),
            1 | 2 => Some(false),
            _ => None,
        };
        let size = self.one(&["512", "1024", "4096"]);
        let mut parts = vec![
            format!("PRAGMA page_size = {size}"),
            "CREATE TABLE p(id INTEGER PRIMARY KEY, x UNIQUE)".to_owned(),
            "INSERT INTO p VALUES (1, 1), (2, 'a'), (3, 1.5)".to_owned(),
            self.table(&shape, stored),
        ];
        let indexes = self.rng.index(4);
        for place in 0..indexes {
            parts.push(self.index(&format!("i{place}")));
        }
        for _ in 0..self.rng.index(14) {
            parts.push(self.change());
        }
        let mut again = false;
        for _ in 0..1 + self.rng.index(2) {
            let name = format!("i{}", self.rng.index(indexes.max(1)));
            match self.rng.index(if indexes == 0 { 2 } else { 5 }) {
                0 | 1 => {
                    let sql = self.table(&shape, stored).replace('\'', "''");
                    parts.push(format!(
                        "UPDATE sqlite_schema SET sql = '{sql}' WHERE name = 't'"
                    ));
                }
                2 => {
                    let sql = self.index(&name).replace('\'', "''");
                    parts.push(format!(
                        "UPDATE sqlite_schema SET sql = '{sql}' WHERE name = '{name}'"
                    ));
                }
                _ if !again => {
                    again = true;
                    parts.push(format!(
                        "CREATE TABLE kept AS SELECT * FROM sqlite_schema WHERE name = '{name}';\n\
                         DELETE FROM sqlite_schema WHERE name = '{name}'"
                    ));
                    parts.push("--".to_owned());
                    for _ in 0..1 + self.rng.index(3) {
                        parts.push(self.change());
                    }
                    parts.push(
                        "INSERT INTO sqlite_schema SELECT * FROM kept;\nDROP TABLE kept".to_owned(),
                    );
                }
                _ => {}
            }
            parts.push("--".to_owned());
        }
        parts
            .join(";\n")
            .replace(";\n--;\n", "\n--\n")
            .replace(";\n--", "")
    }
}

/// Compares the database of one seed.
///
/// # Errors
///
/// When it cannot be made.
pub fn round(directory: &Path, seed: u64) -> Result<Summary, String> {
    std::fs::create_dir_all(directory).map_err(text)?;
    let path = directory.join("integrity.db");
    let mut writer = Writer {
        rng: Rng::new(seed),
    };
    let mut script = writer.script();
    let mut summary = Summary::default();
    let wrong = |error| format!("seed {seed}: {error}\n{script}");
    let Some(mut what) = compare(&path, &script, &mut summary).map_err(wrong)? else {
        return Ok(summary);
    };
    // Leaves out what the difference does not need.
    let mut place = 0;
    loop {
        let lines: Vec<&str> = script.split(";\n").collect();
        if place >= lines.len() {
            break;
        }
        let mut fewer = lines;
        fewer.remove(place);
        let shorter = fewer.join(";\n");
        match compare(&path, &shorter, &mut Summary::default()) {
            Ok(Some(now)) => (script, what) = (shorter, now),
            _ => place += 1,
        }
    }
    summary
        .findings
        .push((script, format!("seed {seed}: {what}")));
    Ok(summary)
}

/// Compares the databases that scripts make, which an empty line separates.
///
/// # Errors
///
/// When one cannot be made.
pub fn these(directory: &Path, scripts: &str) -> Result<Summary, String> {
    std::fs::create_dir_all(directory).map_err(text)?;
    let path = directory.join("integrity.db");
    let mut summary = Summary::default();
    for script in scripts
        .split("\n\n")
        .filter(|script| !script.trim().is_empty())
    {
        if let Some(what) = compare(&path, script, &mut summary)? {
            summary.findings.push((script.to_owned(), what));
        }
    }
    Ok(summary)
}

/// Compares random databases for a while.
///
/// # Errors
///
/// When one cannot be made.
///
/// # Panics
///
/// When a round did.
pub fn many(directory: &Path, first: u64, time: Duration, jobs: usize) -> Result<Summary, String> {
    let until = Instant::now() + time;
    let next = AtomicU64::new(first);
    let all = Mutex::new(Summary::default());
    let work = |job: usize| -> Result<(), String> {
        let directory = directory.join(job.to_string());
        while Instant::now() < until && all.lock().unwrap().findings.len() < 20 {
            let found = round(&directory, next.fetch_add(1, Ordering::Relaxed))?;
            let mut all = all.lock().unwrap();
            all.databases += found.databases;
            all.sound += found.sound;
            all.problems += found.problems;
            all.order += found.order;
            all.keys += found.keys;
            all.findings.extend(found.findings);
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let work = &work;
        let jobs: Vec<_> = (0..jobs.max(1))
            .map(|job| scope.spawn(move || work(job)))
            .collect();
        jobs.into_iter()
            .try_for_each(|job| job.join().map_err(|_| "a round panicked".to_owned())?)
    })?;
    Ok(all.into_inner().unwrap())
}

/// The summary as text, the shortest findings first.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut text = format!(
        "{} databases checked by both: {} problems found by both, {} times nothing, {} rows \
         without a parent. {} times only we found an index out of order. {} differences.\n",
        summary.databases,
        summary.problems,
        summary.sound,
        summary.keys,
        summary.order,
        summary.findings.len()
    );
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(script, _)| script.len());
    for (script, what) in findings {
        let _ = write!(text, "\n{script};\n-- {}\n", what.replace('\n', "\n-- "));
    }
    text
}
