//! The SQL Logic Test corpus: millions of queries with recorded answers.
//!
//! Reads the format of `sqllogictest.c`, and prints values the way it does, so
//! the answers can be compared as they were recorded.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use md5::{Digest, Md5};

use crate::engine::{Class, Engine, Kind, Rows, Value};
use crate::pool::{End, Scratch, escape, myself, unescape, watch};

/// How a query's answer is put in order before it is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    /// As it came.
    None,
    /// By row.
    Rows,
    /// By value, forgetting rows.
    Values,
}

/// What a record expects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    /// A statement that works.
    Ok,
    /// A statement that fails.
    Error,
    /// A query with this answer.
    Answer {
        /// One letter for each column: `I`, `R` or `T`.
        types: String,
        /// How to order it.
        sort: Sort,
        /// The values, or one line with their count and hash.
        lines: Vec<String>,
    },
}

/// One statement or query of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The line it starts on, from 1.
    pub line: usize,
    /// The SQL.
    pub sql: String,
    /// What must come of it.
    pub expected: Expected,
}

/// Reads a script, keeping the records meant for SQLite.
///
/// # Errors
///
/// When something in it is not understood. The text names the line.
pub fn parse(text: &str) -> Result<Vec<Record>, String> {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let mut records = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        // A record is a block of lines, ended by an empty one.
        if lines[at].is_empty() || lines[at].starts_with('#') {
            at += 1;
            continue;
        }
        let end = (at..lines.len())
            .find(|line| lines[*line].is_empty())
            .unwrap_or(lines.len());
        let mut wanted = true;
        let mut halt = false;
        while at < end {
            // Comments may follow the words, as in `skipif mysql # why`.
            let line = lines[at].split('#').next().unwrap_or_default();
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                [] => {}
                ["skipif", name] => wanted &= *name != "sqlite",
                ["onlyif", name] => wanted &= *name == "sqlite",
                ["hash-threshold", _] => {}
                ["halt"] => halt = wanted,
                ["statement" | "query", ..] => break,
                _ => return Err(format!("line {}: not understood: {}", at + 1, lines[at])),
            }
            at += 1;
        }
        if halt {
            break;
        }
        if at < end && wanted {
            let record = record(&lines[at..end], at + 1)
                .map_err(|error| format!("line {}: {error}: {}", at + 1, lines[at]))?;
            records.push(record);
        }
        at = end;
    }
    Ok(records)
}

fn record(block: &[&str], line: usize) -> Result<Record, String> {
    let head: Vec<&str> = block[0].split_whitespace().collect();
    let split = block.iter().position(|line| *line == "----");
    let sql = block[1..split.unwrap_or(block.len())].join("\n");
    if sql.is_empty() {
        return Err("no SQL".into());
    }
    let expected = match head.as_slice() {
        ["statement", "ok", ..] => Expected::Ok,
        ["statement", "error", ..] => Expected::Error,
        ["query", types, rest @ ..] => Expected::Answer {
            types: (*types).to_owned(),
            sort: match rest.first() {
                None | Some(&"nosort") => Sort::None,
                Some(&"rowsort") => Sort::Rows,
                Some(&"valuesort") => Sort::Values,
                Some(_) => return Err("unknown order".into()),
            },
            lines: split.map_or(Vec::new(), |split| {
                block[split + 1..]
                    .iter()
                    .map(|line| (*line).to_owned())
                    .collect()
            }),
        },
        _ => return Err("not understood".into()),
    };
    Ok(Record {
        line,
        sql,
        expected,
    })
}

/// The number at the start of a text, as SQLite's casts read it.
fn prefix(text: &[u8]) -> f64 {
    let text = String::from_utf8_lossy(text);
    let text = text.trim_start();
    (0..=text.len())
        .rev()
        .filter(|end| text.is_char_boundary(*end))
        .filter(|end| text[..*end].ends_with(|c: char| c.is_ascii_digit() || c == '.'))
        .find_map(|end| text[..end].parse().ok())
        .unwrap_or(0.0)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn print(value: &Value, as_type: char) -> Result<String, String> {
    Ok(match (as_type, value) {
        ('I' | 'R' | 'T', Value::Null) => "NULL".into(),
        // The original keeps the low 32 bits.
        ('I', Value::Int(value)) => (*value as i32).to_string(),
        ('I', Value::Real(value)) => (*value as i64 as i32).to_string(),
        ('I', Value::Text(bytes) | Value::Blob(bytes)) => (prefix(bytes) as i64 as i32).to_string(),
        ('R', Value::Int(value)) => thousandths(*value as f64),
        ('R', Value::Real(value)) => thousandths(*value),
        ('R', Value::Text(bytes) | Value::Blob(bytes)) => thousandths(prefix(bytes)),
        ('T', Value::Text(bytes) | Value::Blob(bytes)) if bytes.is_empty() => "(empty)".into(),
        ('T', Value::Text(bytes) | Value::Blob(bytes)) => bytes
            .iter()
            .map(|byte| {
                if (b' '..=b'~').contains(byte) {
                    char::from(*byte)
                } else {
                    '@'
                }
            })
            .collect(),
        ('T', other) => other.to_string(),
        _ => return Err(format!("unknown type {as_type}")),
    })
}

/// Compares an answer with the recorded one. `Ok(None)` when they are the same.
fn check(
    rows: &Rows,
    types: &str,
    sort: Sort,
    expected: &[String],
) -> Result<Option<String>, String> {
    let types: Vec<char> = types.chars().collect();
    let mut printed = Vec::new();
    for row in rows {
        if row.len() != types.len() {
            return Ok(Some(format!("{} columns", row.len())));
        }
        let values = row.iter().zip(&types).map(|(value, of)| print(value, *of));
        printed.push(values.collect::<Result<Vec<_>, _>>()?);
    }
    if sort == Sort::Rows {
        printed.sort();
    }
    let mut values = printed.concat();
    if sort == Sort::Values {
        values.sort();
    }
    let hashed = expected.len() == 1 && expected[0].contains(" values hashing to ");
    if hashed {
        let mut hash = Md5::new();
        for value in &values {
            hash.update(value);
            hash.update("\n");
        }
        let hex = hash.finalize().iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        let line = format!("{} values hashing to {hex}", values.len());
        return Ok((line != expected[0]).then_some(line));
    }
    Ok((values != expected).then(|| {
        let shown: Vec<_> = values.iter().take(12).cloned().collect();
        shown.join(" | ")
    }))
}

const LINE: &str = "@line ";
const PASSED: &str = "@passed ";
const FAILED: &str = "@failed ";

/// SQLite's `%.3f`, which keeps 16 significant digits and then writes zeros.
fn thousandths(value: f64) -> String {
    if value.abs() < 1e13 || !value.is_finite() {
        return format!("{value:.3}");
    }
    let text = format!("{:.15e}", value.abs());
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let mut digits = digits.replace('.', "");
    let whole = exponent.parse::<usize>().unwrap_or(0) + 1;
    while digits.len() < whole + 3 {
        digits.push('0');
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let (whole, fraction) = digits.split_at(whole);
    format!("{sign}{whole}.{}", &fraction[..3])
}

/// A `statement` record may hold several, each ending its line with `;`. A
/// trigger has such lines inside it, and is always alone.
fn statements(sql: &str) -> Vec<&str> {
    let words: Vec<_> = sql.split_whitespace().take(3).collect();
    if words
        .iter()
        .any(|word| word.eq_ignore_ascii_case("trigger"))
    {
        return vec![sql];
    }
    let mut parts = Vec::new();
    let (mut start, mut quote) = (0, None);
    for (index, byte) in sql.bytes().enumerate() {
        match (quote, byte) {
            (None, b'\'' | b'"') => quote = Some(byte),
            (Some(open), _) if open == byte => quote = None,
            (None, b';') if sql[index + 1..].starts_with('\n') => {
                parts.push(&sql[start..=index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&sql[start..]);
    parts.retain(|part| !part.trim().is_empty());
    parts
}

/// Runs one script, reporting on standard output. This is the worker.
///
/// # Errors
///
/// When the script cannot be read.
pub fn work(kind: Kind, path: &Path, skip: &BTreeSet<usize>) -> Result<(), String> {
    let text = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let records = parse(&String::from_utf8_lossy(&text))?;
    let scratch = Scratch::new().map_err(|error| error.to_string())?;
    let mut engine: Box<dyn Engine> = kind
        .open(&scratch.0.join("slt.db"))
        .map_err(|failure| failure.message)?;
    // Nothing here has to survive a power cut.
    let _ = engine.run("PRAGMA synchronous = OFF");
    let mut passed = 0;
    for record in records {
        println!("{LINE}{}", record.line);
        if skip.contains(&record.line) {
            continue;
        }
        let outcome = match record.expected {
            Expected::Answer { .. } => engine.run(&record.sql),
            _ => statements(&record.sql)
                .into_iter()
                .try_fold(Vec::new(), |_, sql| engine.run(sql)),
        };
        let failed = match (&record.expected, outcome) {
            (Expected::Ok, Ok(_)) => None,
            (Expected::Error, Err(failure)) if failure.class != Class::Broken => None,
            (Expected::Error, Ok(_)) => Some(("missed an error".to_owned(), String::new())),
            (Expected::Answer { types, sort, lines }, Ok(rows)) => {
                check(&rows, types, *sort, lines)?.map(|got| ("wrong answer".to_owned(), got))
            }
            // The original takes an error in a running query for the end of its
            // rows, so that is how an overflow was recorded.
            (Expected::Answer { lines, .. }, Err(failure))
                if lines.is_empty() && failure.running && failure.class == Class::Error =>
            {
                None
            }
            (_, Err(failure)) => {
                let kind = match failure.class {
                    Class::Unsupported => "not supported",
                    Class::Broken => "broken",
                    _ => "valid SQL refused",
                };
                Some((kind.to_owned(), failure.message))
            }
        };
        match failed {
            None => passed += 1,
            Some((what, got)) => {
                let expected = match &record.expected {
                    Expected::Ok => "success".to_owned(),
                    Expected::Error => "an error".to_owned(),
                    Expected::Answer { lines, .. } => lines
                        .iter()
                        .take(12)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" | "),
                };
                let parts = [&what, &record.sql, &expected, &got].map(|part| escape(part));
                println!("{FAILED}{}\t{}", record.line, parts.join("\t"));
            }
        }
    }
    println!("{PASSED}{passed}");
    Ok(())
}

/// One kind of failure.
#[derive(Debug)]
pub struct Group {
    /// How many records.
    pub count: usize,
    /// The shortest: where it is, its SQL, what was expected and what came.
    pub example: [String; 4],
}

/// What a run gave.
#[derive(Debug, Default)]
pub struct Summary {
    /// Scripts run.
    pub files: usize,
    /// Records that matched.
    pub passed: usize,
    /// Records that did not, by kind.
    pub groups: BTreeMap<String, Group>,
}

impl Summary {
    /// How many records did not match.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.groups.values().map(|group| group.count).sum()
    }

    fn add(&mut self, kind: String, example: [String; 4]) {
        let group = self.groups.entry(kind).or_insert_with(|| Group {
            count: 0,
            example: example.clone(),
        });
        group.count += 1;
        if example[1].len() < group.example[1].len() {
            group.example = example;
        }
    }
}

/// Every script under a directory, or one of each `every`. Sorted, so a run can
/// be repeated.
///
/// # Errors
///
/// When there is none.
pub fn scripts(root: &Path, every: usize) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    let mut left = vec![root.to_path_buf()];
    while let Some(path) = left.pop() {
        if path.is_dir() {
            let entries = std::fs::read_dir(&path).map_err(|error| error.to_string())?;
            left.extend(entries.flatten().map(|entry| entry.path()));
        } else if path.extension().is_some_and(|end| end == "test") {
            found.push(path);
        }
    }
    found.sort();
    if found.is_empty() {
        return Err(format!(
            "no scripts in {}; run `tsr slt:fetch`",
            root.display()
        ));
    }
    Ok(found.into_iter().step_by(every.max(1)).collect())
}

/// Runs scripts in several processes. A record that ends the process or never
/// ends is a failure, and the script starts again without it.
///
/// # Errors
///
/// When the tool itself fails.
pub fn many(
    kind: Kind,
    scripts: &[PathBuf],
    jobs: u64,
    silence: Duration,
) -> Result<Summary, String> {
    let summary = Mutex::new(Summary::default());
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs)
            .map(|_| {
                scope.spawn(|| {
                    while let Some(path) = scripts.get(next.fetch_add(1, Ordering::Relaxed)) {
                        one_script(kind, path, silence, &summary)?;
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err("a worker thread panicked".into()))
        })
    })?;
    summary
        .into_inner()
        .map_err(|_| "a worker thread panicked".into())
}

fn one_script(
    kind: Kind,
    path: &Path,
    silence: Duration,
    summary: &Mutex<Summary>,
) -> Result<(), String> {
    let mut skip: BTreeMap<usize, String> = BTreeMap::new();
    let place = |line: &str| format!("{}:{line}", path.display());
    loop {
        let list: Vec<_> = skip.keys().map(ToString::to_string).collect();
        let mut command = myself().map_err(|error| error.to_string())?;
        command
            .args(["slt-worker", &kind.name()])
            .arg(path)
            .arg(list.join(","));
        let (mut line, mut passed) = (0, 0);
        let mut failed = Vec::new();
        let ended = watch(&mut command, silence, &mut |text| {
            if let Some(number) = text.strip_prefix(LINE) {
                line = number.parse().unwrap_or(line);
            } else if let Some(count) = text.strip_prefix(PASSED) {
                passed = count.parse().unwrap_or(0);
            } else if let Some(rest) = text.strip_prefix(FAILED) {
                failed.push(rest.split('\t').map(unescape).collect::<Vec<_>>());
            }
        })
        .map_err(|error| error.to_string())?;
        let what = match ended {
            End::Finished => {
                let mut summary = summary.lock().map_err(|_| "a worker thread panicked")?;
                summary.files += 1;
                summary.passed += passed;
                for parts in failed {
                    let [line, kind, sql, expected, got] = parts.as_slice() else {
                        return Err("a worker wrote a line that cannot be read".into());
                    };
                    let kind = if kind == "wrong answer" || kind == "missed an error" {
                        kind.clone()
                    } else {
                        format!("{kind}: {}", crate::diff::outline(got))
                    };
                    summary.add(
                        kind,
                        [place(line), sql.clone(), expected.clone(), got.clone()],
                    );
                }
                for (line, what) in skip {
                    let sql = "see the script".to_owned();
                    summary.add(
                        what,
                        [
                            place(&line.to_string()),
                            sql,
                            "an answer".into(),
                            "none".into(),
                        ],
                    );
                }
                return Ok(());
            }
            End::Silent => "process: never ends".to_owned(),
            End::Died(how) if how.contains("referee:") => return Err(place(&how)),
            End::Died(how) => format!("process: ended by {}", crate::diff::outline(&how)),
        };
        if skip.insert(line, what).is_some() || skip.len() > 50 {
            return Err(place("ends the process again and again"));
        }
    }
}

/// A run as text.
#[must_use]
pub fn summarize(kind: Kind, summary: &Summary) -> String {
    let all = summary.passed + summary.failed();
    #[allow(clippy::cast_precision_loss)]
    let share = 100.0 * summary.passed as f64 / all.max(1) as f64;
    let mut out = format!(
        "# {} on SQL Logic Test\n\n{} scripts, {all} records, {} matched ({share:.3} %), {} did not.\n",
        kind.name(),
        summary.files,
        summary.passed,
        summary.failed()
    );
    let mut groups: Vec<_> = summary.groups.iter().collect();
    groups.sort_by_key(|(_, group)| std::cmp::Reverse(group.count));
    for (kind, group) in groups {
        let [place, sql, expected, got] = &group.example;
        let _ = write!(
            out,
            "\n### {kind}\n\n{} records. The shortest, {place}:\n\n```sql\n{sql}\n```\n\nExpected:\n```\n{expected}\n```\nGot:\n```\n{got}\n```\n",
            group.count
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "\
hash-threshold 8

statement ok
CREATE TABLE t(a,
 b)

# a comment
skipif sqlite
statement ok
nonsense

onlyif sqlite # why
query IT rowsort label-1
SELECT a, b FROM t
----
1
x

statement error
nope

onlyif mysql
halt

halt

statement ok
never
";

    #[test]
    fn scripts_are_read() {
        let records = parse(SCRIPT).unwrap();
        let lines: Vec<_> = records.iter().map(|record| record.line).collect();
        assert_eq!(lines, [3, 13, 19]);
        assert_eq!(records[0].sql, "CREATE TABLE t(a,\n b)");
        assert_eq!(
            records[1].expected,
            Expected::Answer {
                types: "IT".into(),
                sort: Sort::Rows,
                lines: vec!["1".into(), "x".into()]
            }
        );
        assert_eq!(records[2].expected, Expected::Error);
    }

    #[test]
    fn what_is_not_understood_is_an_error() {
        for text in [
            "loop 5",
            "statement maybe\nSELECT 1",
            "query I sideways\nSELECT 1",
            "query I",
        ] {
            assert!(parse(text).unwrap_err().starts_with("line 1"), "{text}");
        }
    }

    #[test]
    fn values_print_as_they_were_recorded() {
        let text = |text: &str| Value::Text(text.into());
        for (value, of, expected) in [
            (Value::Null, 'I', "NULL"),
            (Value::Int(4_294_967_297), 'I', "1"),
            (Value::Real(2.9), 'I', "2"),
            (text("12abc"), 'I', "12"),
            (text("abc"), 'I', "0"),
            (Value::Int(2), 'R', "2.000"),
            (text(""), 'T', "(empty)"),
            (text("a\tb"), 'T', "a@b"),
            (Value::Int(5), 'T', "5"),
        ] {
            assert_eq!(print(&value, of).unwrap(), expected, "{value:?} as {of}");
        }
    }

    #[test]
    fn answers_are_compared_in_the_order_asked_for() {
        let rows = vec![vec![Value::Int(2)], vec![Value::Int(1)]];
        let expected = ["1".to_owned(), "2".to_owned()];
        assert_eq!(check(&rows, "I", Sort::Rows, &expected).unwrap(), None);
        assert!(check(&rows, "I", Sort::None, &expected).unwrap().is_some());
        // printf '1\n2\n' | md5sum
        let hash = ["2 values hashing to 6ddb4095eb719e2a9f0a3f95677d24e0".to_owned()];
        assert_eq!(check(&rows, "I", Sort::Values, &hash).unwrap(), None);
        assert!(check(&rows, "I", Sort::None, &hash).unwrap().is_some());
    }

    #[test]
    fn reals_are_written_as_sqlite_writes_them() {
        let sqlite = rusqlite::Connection::open_in_memory().unwrap();
        let mut value: f64 = 1.234_567_890_123_456_7;
        for _ in 0..40 {
            for value in [value, -value, value.floor()] {
                let theirs: String = sqlite
                    .query_row("SELECT printf('%.3f', ?1)", [value], |row| row.get(0))
                    .unwrap();
                assert_eq!(thousandths(value), theirs, "{value:?}");
            }
            value *= 7.3;
        }
        assert_eq!(thousandths(-(2f64.powi(64))), "-18446744073709550000.000");
    }

    #[test]
    fn a_record_may_hold_several_statements() {
        assert_eq!(statements("a;\nb;\n"), ["a;", "\nb;"]);
        assert_eq!(statements("a ';\n' b"), ["a ';\n' b"]);
        let trigger = "CREATE TEMP TRIGGER t BEGIN\nDELETE FROM x;\nEND";
        assert_eq!(statements(trigger), [trigger]);
    }
}
