//! The parser of SQLDB beside that of SQLite.
//!
//! - What SQLite prepares, SQLDB must read, and what one refuses for its syntax
//!   the other must refuse. Tried on every kind of statement, broken at random.
//! - A tree written as SQL again, with every operator in brackets, must give the
//!   same rows as the text it came from. That shows which operator binds what.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb_sim::Rng;
use otf_sqldb_syntax::{ErrorKind, Options, parse, print};
use rusqlite::Connection;

use crate::engine::{Engine, Outcome, Sqlite};
use crate::{generate, slt};

/// One statement of every kind, each on a line.
pub const STATEMENTS: &str = include_str!("syntax.sql");

const SCHEMA: &str = "
    CREATE TABLE t(a UNIQUE, b, c);
    CREATE INDEX i ON t(a);
    CREATE TABLE u(a UNIQUE, d);
    CREATE TABLE w(k, j, v, PRIMARY KEY (k, j)) WITHOUT ROWID;
    CREATE TABLE k(key, row, rows, first, last, no, of, temp, view, query, plan,
        before, over, filter, \"window\", with);
    CREATE VIEW v AS SELECT * FROM t;
    CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END;
    INSERT INTO t VALUES (1, 2, 3), (4, 'five', NULL);
    INSERT INTO u VALUES (1, 'one'), (2, x'02');";

/// A connection in memory with some tables.
///
/// # Panics
///
/// If SQLite cannot make it.
#[must_use]
pub fn connection() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    connection.execute_batch(SCHEMA).unwrap();
    connection
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Prepared.
    Good,
    Syntax,
    Incomplete,
    Unrecognized,
    /// Refused for another reason, perhaps before all of it was read.
    Other,
}

fn sqlite(connection: &Connection, sql: &str) -> Verdict {
    let Err(error) = connection.prepare(sql) else {
        return Verdict::Good;
    };
    if matches!(error, rusqlite::Error::MultipleStatement) {
        return Verdict::Good;
    }
    let text = error.to_string();
    if text.contains("incomplete input") {
        Verdict::Incomplete
    } else if text.contains("unrecognized token") {
        Verdict::Unrecognized
    } else if text.contains("syntax error") && !text.contains("after column name") {
        Verdict::Syntax
    } else {
        Verdict::Other
    }
}

/// Reads the statement as both do. Says what differs.
#[must_use]
pub fn compare(connection: &Connection, sql: &str) -> Option<String> {
    let ours = parse(sql, 0, &Options::default());
    // rusqlite looks at what follows the first statement too.
    let first = match &ours {
        Ok(Some(parsed)) => &sql[..parsed.next],
        _ => sql,
    };
    let theirs = sqlite(connection, first);
    let parsed = match ours {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            // rusqlite refuses an empty text by itself.
            let same = matches!(theirs, Verdict::Good | Verdict::Other);
            return (!same).then(|| format!("nothing in it for us, SQLite: {theirs:?}"));
        }
        Err(error) => {
            let ours = match error.kind {
                ErrorKind::Unsupported(_) | ErrorKind::Attach(_) => return None,
                ErrorKind::Syntax(_) => Verdict::Syntax,
                ErrorKind::Incomplete => Verdict::Incomplete,
                ErrorKind::Unrecognized => Verdict::Unrecognized,
                _ => Verdict::Other,
            };
            // SQLite stops at the first error of any kind.
            let same = theirs == ours
                || (theirs == Verdict::Other)
                || (ours == Verdict::Other && theirs != Verdict::Good);
            return (!same).then(|| format!("we say: {error}; SQLite: {theirs:?}"));
        }
    };
    if !matches!(theirs, Verdict::Good | Verdict::Other) {
        return Some(format!("we accept it, SQLite: {theirs:?}"));
    }
    let printed = print(&parsed);
    let again = match parse(&printed, 0, &Options::default()) {
        Ok(Some(again)) => print(&again),
        other => return Some(format!("printed as {printed}, which gives {other:?}")),
    };
    if again != printed {
        return Some(format!("printed as {printed}, and then as {again}"));
    }
    let printed_verdict = sqlite(connection, &printed);
    if theirs == Verdict::Good && printed_verdict != Verdict::Good {
        let error = connection.prepare(&printed).err();
        return Some(format!("printed as {printed}; SQLite: {error:?}"));
    }
    None
}

/// Words and signs to put in the wrong places.
fn pieces(sql: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let kind = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            0
        } else if c.is_whitespace() {
            1
        } else {
            2
        }
    };
    let mut last = 3;
    for (at, c) in sql.char_indices() {
        let now = kind(c);
        if now != last || now == 2 {
            if at > start {
                pieces.push(&sql[start..at]);
            }
            start = at;
        }
        last = now;
    }
    pieces.push(&sql[start..]);
    pieces.retain(|piece| !piece.trim().is_empty());
    pieces
}

fn break_it(rng: &mut Rng, sql: &str, pool: &[&str]) -> String {
    let mut parts = pieces(sql);
    for _ in 0..1 + rng.index(3) {
        let at = rng.index(parts.len());
        let any = pool[rng.index(pool.len())];
        match rng.index(6) {
            0 | 1 => parts[at] = any,
            2 => parts.insert(at, any),
            3 if parts.len() > 1 => {
                parts.remove(at);
            }
            4 => {
                let other = rng.index(parts.len());
                parts.swap(at, other);
            }
            _ if at > 0 => parts.truncate(at),
            _ => {}
        }
    }
    let mut broken = String::new();
    for part in parts {
        broken.push_str(part);
        // Mostly apart, so that not all words grow together.
        if rng.percent(93) {
            broken.push(' ');
        }
    }
    broken
}

/// A random expression with few brackets.
fn expression(rng: &mut Rng, length: usize) -> String {
    const OPERANDS: [&str; 14] = [
        "0", "1", "2", "3", "-1", "NULL", "'1'", "'a'", "1.5", "a", "b", "c", "x'31'", "(1 OR 0)",
    ];
    const BETWEEN: [&str; 32] = [
        "+",
        "-",
        "*",
        "/",
        "%",
        "||",
        "&",
        "|",
        "<<",
        ">>",
        "=",
        "==",
        "<>",
        "!=",
        "<",
        "<=",
        ">",
        ">=",
        "AND",
        "OR",
        "AND",
        "OR",
        "IS",
        "IS NOT",
        "IS DISTINCT FROM",
        "IS NOT DISTINCT FROM",
        "LIKE",
        "NOT LIKE",
        "GLOB",
        "NOT GLOB",
        "->",
        "->>",
    ];
    let mut sql = String::new();
    // An `AND` that is still owed to a `BETWEEN`.
    let mut owed = 0;
    for index in 0..length {
        if index > 0 {
            sql.push(' ');
            if owed > 0 && rng.percent(50) {
                owed -= 1;
                sql.push_str("AND");
            } else if rng.percent(10) {
                owed += 1;
                sql.push_str(["BETWEEN", "NOT BETWEEN"][rng.index(2)]);
            } else {
                sql.push_str(BETWEEN[rng.index(BETWEEN.len())]);
            }
            sql.push(' ');
        }
        while rng.percent(20) {
            sql.push_str(["NOT ", "- ", "+ ", "~ "][rng.index(4)]);
        }
        sql.push_str(OPERANDS[rng.index(OPERANDS.len())]);
        if sql.contains("LIKE") && rng.percent(5) {
            sql.push_str(" ESCAPE 'a'");
        }
        while rng.percent(12) {
            sql.push_str(
                [
                    " COLLATE nocase",
                    " ISNULL",
                    " NOTNULL",
                    " NOT NULL",
                    " IN (1, 2)",
                    " NOT IN ()",
                    " IN (SELECT a FROM u)",
                ][rng.index(7)],
            );
        }
    }
    for _ in 0..owed {
        sql.push_str(" AND 2");
    }
    sql
}

fn printed(sql: &str) -> Result<Option<String>, String> {
    match parse(sql, 0, &Options::default()) {
        Ok(Some(parsed)) => Ok(Some(print(&parsed))),
        Ok(None) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn same(one: &Outcome, two: &Outcome) -> bool {
    match (one, two) {
        (Ok(one), Ok(two)) => one == two,
        (Err(one), Err(two)) => one.class == two.class,
        _ => false,
    }
}

/// Runs a text, and what our printer makes of it, on SQLite. `Err` when the text
/// alone gives one thing now and another then, such as a random row number.
fn same_meaning(engines: &mut [Sqlite; 3], sql: &str) -> Result<Option<String>, ()> {
    let [text, twice, tree] = engines;
    let expected = text.run(sql);
    if !same(&expected, &twice.run(sql)) {
        return Err(());
    }
    Ok(differs(tree, sql, &expected))
}

fn differs(tree: &mut Sqlite, sql: &str, expected: &Outcome) -> Option<String> {
    let printed = match printed(sql) {
        Ok(printed) => printed?,
        Err(error) if expected.is_ok() => return Some(format!("we say: {error}")),
        Err(_) => return None,
    };
    let found = tree.run(&printed);
    (!same(expected, &found))
        .then(|| format!("printed as {printed}\n  text: {expected:?}\n  tree: {found:?}"))
}

/// One round of each kind of comparison, all from a seed. Returns how many texts
/// were compared, and what differs with the text it is about.
///
/// # Panics
///
/// If SQLite cannot open a database in memory.
#[must_use]
pub fn round(seed: u64) -> (u64, Vec<(String, String)>) {
    let mut rng = Rng::new(seed);
    let mut findings = Vec::new();
    let mut count = 0;
    let statements: Vec<&str> = STATEMENTS.lines().collect();
    let pool: Vec<&str> = statements.iter().flat_map(|sql| pieces(sql)).collect();
    let connection = connection();
    for _ in 0..400 {
        let sql = statements[rng.index(statements.len())];
        let broken = break_it(&mut rng, sql, &pool);
        count += 1;
        if let Some(what) = compare(&connection, &broken) {
            findings.push((broken, what));
        }
    }
    let open = || {
        let mut engine = Sqlite::open(":memory:".as_ref()).unwrap();
        for sql in SCHEMA.split(";\n") {
            engine.run(sql).unwrap();
        }
        engine
    };
    let mut engines = [open(), open(), open()];
    for _ in 0..200 {
        let length = 2 + rng.index(7);
        let sql = format!("SELECT {} FROM t", expression(&mut rng, length));
        count += 1;
        if let Ok(Some(what)) = same_meaning(&mut engines, &sql) {
            findings.push((sql, what));
        }
    }
    let memory = || Sqlite::open(":memory:".as_ref()).unwrap();
    let mut engines = [memory(), memory(), memory()];
    for sql in generate::case(seed) {
        count += 1;
        match same_meaning(&mut engines, &sql) {
            Ok(None) => {}
            // From here on they may differ for that reason alone.
            Ok(Some(what)) => {
                findings.push((sql, what));
                break;
            }
            Err(()) => break,
        }
    }
    (count, findings)
}

/// What [`many`] found.
#[derive(Debug, Default)]
pub struct Summary {
    /// Texts compared.
    pub texts: u64,
    /// Statements of the corpus that were read.
    pub records: u64,
    /// The text, and what differs.
    pub findings: Vec<(String, String)>,
}

/// Runs rounds until the time is over, and reads all statements of the scripts.
///
/// # Errors
///
/// When a script cannot be read.
///
/// # Panics
///
/// If another thread did.
pub fn many(
    first: u64,
    time: Duration,
    scripts: &[PathBuf],
    jobs: usize,
) -> Result<Summary, String> {
    let end = Instant::now() + time;
    let (seed, script) = (AtomicU64::new(first), AtomicUsize::new(0));
    let all = Mutex::new((Summary::default(), None));
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                while let Some(path) = scripts.get(script.fetch_add(1, Ordering::Relaxed)) {
                    let read = std::fs::read(path).map_err(|error| error.to_string());
                    let text = read.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                    let records = text.and_then(|text| slt::parse(&text));
                    let mut found = BTreeMap::new();
                    match records {
                        Err(error) => all.lock().unwrap().1 = Some(error),
                        Ok(records) => {
                            let mut count = 0;
                            for record in records {
                                if record.expected == slt::Expected::Error {
                                    continue;
                                }
                                count += 1;
                                let again = printed(&record.sql)
                                    .map(Option::unwrap_or_default)
                                    .and_then(|sql| Ok((printed(&sql)?.unwrap_or_default(), sql)));
                                match again {
                                    Ok((again, once)) if again == once => {}
                                    Ok((_, once)) => {
                                        found.insert("printed twice".to_owned(), once);
                                    }
                                    Err(error) => {
                                        found.insert(error, record.sql);
                                    }
                                }
                            }
                            let mut all = all.lock().unwrap();
                            all.0.records += count;
                            let found = found.into_iter().map(|(what, sql)| (sql, what));
                            all.0.findings.extend(found);
                        }
                    }
                }
                while Instant::now() < end {
                    let (count, found) = round(seed.fetch_add(1, Ordering::Relaxed));
                    let mut all = all.lock().unwrap();
                    all.0.texts += count;
                    all.0.findings.extend(found);
                }
            });
        }
    });
    let (summary, error) = all.into_inner().unwrap();
    error.map_or(Ok(summary), Err)
}

/// The summary as text, with the shortest findings.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(sql, _)| sql.len());
    let mut text = format!(
        "{} texts compared with SQLite, {} statements of scripts read, {} differences.",
        summary.texts,
        summary.records,
        findings.len()
    );
    for (sql, what) in findings.iter().take(40) {
        text.push_str(&format!("\n\n{sql}\n  {what}"));
    }
    text
}
