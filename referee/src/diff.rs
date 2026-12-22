//! Differential testing: the same random statements for SQLite and for the
//! engine under test, compared one by one.
//!
//! SQLite runs twice, once with `reverse_unordered_selects`. Where the two
//! disagree, SQL leaves the answer open, and nothing is learned from it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::engine::{Class, Engine, Failure, Kind, Outcome, Rows, Sqlite, Value};
use crate::pool::{End, Scratch, escape, myself, unescape, watch};
use crate::{generate, shrink};

/// One difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// What kind of difference, the same for every case of one.
    pub kind: String,
    /// The statements that show it, the last being the one that differs.
    pub statements: Vec<String>,
    /// What SQLite gave.
    pub expected: String,
    /// What the engine gave.
    pub got: String,
}

/// What one case gave.
#[derive(Debug, Default)]
pub struct Report {
    /// The differences.
    pub findings: Vec<Finding>,
    /// What the engine said it does not support.
    pub unsupported: Vec<String>,
    /// Statements left out because SQL leaves their answer open.
    pub ambiguous: usize,
    /// Statements compared.
    pub compared: usize,
}

/// What a single pass over the statements ended with.
enum Pass {
    /// All the same.
    Same(usize),
    /// Statement `0` must be left out, and the pass done again.
    Ambiguous(usize),
    /// The same, because the engine does not support it.
    Unsupported(usize, String),
    /// A difference at this statement.
    Differs(usize, Finding),
}

fn sorted(rows: &Rows) -> Rows {
    let mut rows = rows.clone();
    rows.sort();
    rows
}

/// Whether the statement orders its whole answer: `ORDER BY` outside brackets.
fn ordered(sql: &str) -> bool {
    let mut depth = 0;
    let words = shrink::tokens(sql);
    words.iter().zip(words.iter().skip(1)).any(|(word, next)| {
        depth += i32::from(word == "(") - i32::from(word == ")");
        depth == 0 && word.eq_ignore_ascii_case("ORDER") && next.eq_ignore_ascii_case("BY")
    })
}

fn show(outcome: &Outcome) -> String {
    match outcome {
        Ok(rows) if rows.is_empty() => "no rows".into(),
        Ok(rows) => {
            let mut text = String::new();
            for row in rows.iter().take(10) {
                let values: Vec<_> = row.iter().map(ToString::to_string).collect();
                let _ = writeln!(text, "{}", values.join(" | "));
            }
            if rows.len() > 10 {
                let _ = writeln!(text, "… {} rows", rows.len());
            }
            text.trim_end().to_owned()
        }
        Err(Failure { class, message, .. }) => format!("{class:?} error: {message}"),
    }
}

/// An error message without the names and values in it.
pub(crate) fn outline(message: &str) -> String {
    let mut out = String::new();
    for word in message.split_whitespace().take(12) {
        let plain = word
            .chars()
            .all(|c| c.is_alphabetic() || "-:,'".contains(c));
        let quoted = word.starts_with(['"', '\'', '`']);
        out.push_str(if plain && !quoted { word } else { "…" });
        out.push(' ');
    }
    out.trim_end().to_owned()
}

/// Compares two outcomes. `None` when they are the same.
fn compare(sql: &str, exact: bool, expected: &Outcome, got: &Outcome) -> Option<String> {
    let verb: String = sql.split_whitespace().next().unwrap_or("").to_uppercase();
    match (expected, got) {
        (Ok(a), Ok(b)) if a == b => None,
        (Ok(a), Ok(b)) if sorted(a) == sorted(b) => {
            (exact && ordered(sql)).then(|| format!("{verb}: wrong order"))
        }
        (Ok(a), Ok(b)) if a.len() != b.len() => Some(format!("{verb}: wrong number of rows")),
        (Ok(_), Ok(_)) => Some(format!("{verb}: wrong values")),
        (_, Err(failure)) if failure.class == Class::Broken => {
            Some(format!("{verb}: broken: {}", outline(&failure.message)))
        }
        (Ok(_), Err(failure)) => Some(format!(
            "{verb}: valid SQL refused: {:?}: {}",
            failure.class,
            outline(&failure.message)
        )),
        (Err(failure), Ok(_)) => Some(format!("{verb}: missed an error: {:?}", failure.class)),
        (Err(a), Err(b)) => (a.class != b.class && b.class != Class::Unsupported)
            .then(|| format!("{verb}: {:?} error instead of {:?}", b.class, a.class)),
    }
}

/// A query for all the rows of each table.
fn dumps(engine: &mut Sqlite) -> Vec<String> {
    let tables = "SELECT 'SELECT * FROM \"' || replace(name, '\"', '\"\"') || '\"' \
        FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'";
    let rows = engine.run(tables).unwrap_or_default();
    let text = rows.iter().flatten().map(|value| match value {
        Value::Text(text) => String::from_utf8_lossy(text).into_owned(),
        _ => String::new(),
    });
    text.collect()
}

fn reads(sql: &str) -> bool {
    let first = sql.split_whitespace().next().unwrap_or_default();
    ["SELECT", "WITH"]
        .iter()
        .any(|word| first.eq_ignore_ascii_case(word))
}

/// Whether the two SQLites hold different rows. It happens without a mistake:
/// SQLite picks a random rowid once the largest is taken.
fn diverged(sqlite: &mut Sqlite, reversed: &mut Sqlite) -> bool {
    dumps(sqlite).iter().any(|sql| {
        let (a, b) = (sqlite.run(sql), reversed.run(sql));
        compare(sql, false, &a, &b).is_some()
    })
}

/// Runs the statements once, until something stops it.
fn pass(kind: Kind, statements: &[String], scratch: &Scratch) -> Result<Pass, String> {
    let fail = |failure: Failure| failure.message;
    scratch.clear().map_err(|error| error.to_string())?;
    let (theirs, ours) = (scratch.0.join("sqlite.db"), scratch.0.join("subject.db"));
    let mut sqlite = Sqlite::open(&theirs).map_err(fail)?;
    let mut reversed = Sqlite::open(Path::new(":memory:")).map_err(fail)?;
    let set = "PRAGMA reverse_unordered_selects = ON";
    reversed.run(set).map_err(fail)?;
    // Neither file has to survive this machine.
    sqlite.run("PRAGMA synchronous = OFF").map_err(fail)?;
    let mut subject = kind.open(&ours).map_err(fail)?;
    let keys = "PRAGMA foreign_keys = ON".to_owned();
    for (index, sql) in std::iter::once(&keys).chain(statements).enumerate() {
        let index = index.saturating_sub(1);
        let expected = sqlite.run(sql);
        let other = reversed.run(sql);
        let agree = match (&expected, &other) {
            (Ok(a), Ok(b)) => sorted(a) == sorted(b),
            (Err(a), Err(b)) => a.class == b.class && a.class != Class::Stopped,
            _ => false,
        };
        if !agree || (!reads(sql) && diverged(&mut sqlite, &mut reversed)) {
            return Ok(Pass::Ambiguous(index));
        }
        let exact = matches!((&expected, &other), (Ok(a), Ok(b)) if a == b);
        let got = subject.run(sql);
        if let (Ok(_), Err(failure)) = (&expected, &got)
            && failure.class == Class::Unsupported
        {
            return Ok(Pass::Unsupported(index, outline(&failure.message)));
        }
        if let Some(difference) = compare(sql, exact, &expected, &got) {
            let finding = Finding {
                kind: difference,
                statements: statements[..=index.min(statements.len() - 1)].to_vec(),
                expected: show(&expected),
                got: show(&got),
            };
            return Ok(Pass::Differs(index, finding));
        }
    }
    drop((sqlite, subject));
    Ok(match files(kind, &theirs, &ours) {
        None => Pass::Same(statements.len()),
        Some((what, expected, got)) => Pass::Differs(
            statements.len(),
            Finding {
                kind: format!("file: {what}"),
                statements: statements.to_vec(),
                expected,
                got,
            },
        ),
    })
}

/// Each engine wrote a file. Reads each with the other.
fn files(kind: Kind, theirs: &Path, ours: &Path) -> Option<(String, String, String)> {
    let trouble = |what: &str, failure: Failure| {
        let kind = format!("{what}: {}", outline(&failure.message));
        Some((kind, "a readable file".to_owned(), show(&Err(failure))))
    };
    let mut sqlite = match Sqlite::open(ours) {
        Ok(engine) => engine,
        Err(failure) => return trouble("SQLite cannot open it", failure),
    };
    let mut original = match Sqlite::open(theirs) {
        Ok(engine) => engine,
        Err(failure) => return trouble("SQLite cannot open its own", failure),
    };
    // SQLite's check also reports text in a column of numbers, which can be in
    // its own file too. Only a difference counts.
    let check = "PRAGMA integrity_check";
    let (own, check) = (original.run(check), sqlite.run(check));
    if show(&own) != show(&check) {
        return Some(("SQLite finds damage".into(), show(&own), show(&check)));
    }
    let mut subject = match kind.open(theirs) {
        Ok(engine) => engine,
        Err(failure) => return trouble("cannot open SQLite's", failure),
    };
    for sql in dumps(&mut original) {
        let expected = original.run(&sql);
        for (what, got) in [
            ("SQLite reads other rows", sqlite.run(&sql)),
            ("reads other rows from SQLite's", subject.run(&sql)),
        ] {
            if let Some(difference) = compare(&sql, false, &expected, &got) {
                return Some((
                    format!("{what}: {difference}"),
                    format!("{sql}\n{}", show(&expected)),
                    show(&got),
                ));
            }
        }
    }
    None
}

/// Runs a case, leaving out what cannot be compared.
///
/// # Errors
///
/// When the tool itself fails.
pub fn run(kind: Kind, mut statements: Vec<String>, scratch: &Scratch) -> Result<Report, String> {
    let mut report = Report::default();
    while !statements.is_empty() {
        match pass(kind, &statements, scratch)? {
            Pass::Same(count) => {
                report.compared += count;
                break;
            }
            Pass::Ambiguous(index) => {
                report.ambiguous += 1;
                statements.remove(index);
            }
            Pass::Unsupported(index, what) => {
                report.unsupported.push(what);
                statements.remove(index);
            }
            Pass::Differs(index, finding) => {
                report.findings.push(finding);
                // After a wrong change the two hold different data. A wrong
                // answer changes nothing, so the rest is still worth running.
                let reads = statements.get(index).is_some_and(|sql| reads(sql));
                if !reads || report.findings.len() >= 5 {
                    report.compared += index;
                    break;
                }
                statements.remove(index);
            }
        }
    }
    Ok(report)
}

/// Makes a finding small. It must keep its kind, and SQLite must still agree
/// with itself about it. Past the deadline it stays as large as it is.
#[must_use]
pub fn shrunk(kind: Kind, finding: &Finding, scratch: &Scratch, deadline: Instant) -> Finding {
    let mut best = finding.clone();
    let wanted = finding.kind.clone();
    let mut fails = |statements: &[String]| {
        if Instant::now() > deadline {
            return false;
        }
        match pass(kind, statements, scratch) {
            Ok(Pass::Differs(index, found))
                if found.kind == wanted && index + 1 >= statements.len() =>
            {
                best = found;
                true
            }
            _ => false,
        }
    };
    shrink::case(finding.statements.clone(), 1500, &mut fails);
    best
}

/// What the workers report, one line each.
const BEGIN: &str = "@begin ";
const DONE: &str = "@done ";
const FINDING: &str = "@finding ";
const UNSUPPORTED: &str = "@unsupported ";

/// Runs cases `first`, `first + step`, … below `end`, reporting on standard
/// output. This is the worker, in a process of its own.
///
/// # Errors
///
/// When the tool itself fails.
pub fn work(kind: Kind, first: u64, step: u64, end: u64, seconds: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let scratch = Scratch::new().map_err(|error| error.to_string())?;
    let mut shrinks = BTreeSet::new();
    let mut seed = first;
    while seed < end && Instant::now() < deadline {
        println!("{BEGIN}{seed}");
        let report = run(kind, generate::case(seed), &scratch)?;
        for finding in &report.findings {
            // Once for each kind: the other workers do the same.
            let small = if shrinks.insert(finding.kind.clone()) {
                shrunk(kind, finding, &scratch, deadline)
            } else {
                finding.clone()
            };
            println!("{FINDING}{}", encode(seed, &small));
        }
        for what in &report.unsupported {
            println!("{UNSUPPORTED}{}", escape(what));
        }
        println!("{DONE}{} {}", report.compared, report.ambiguous);
        seed += step;
    }
    Ok(())
}

fn encode(seed: u64, finding: &Finding) -> String {
    let statements = finding.statements.join("\0");
    let parts = [&finding.kind, &statements, &finding.expected, &finding.got];
    let parts: Vec<_> = parts.iter().map(|part| escape(part)).collect();
    format!("{seed}\t{}", parts.join("\t"))
}

fn decode(line: &str) -> Option<(u64, Finding)> {
    let mut parts = line.split('\t');
    let seed = parts.next()?.parse().ok()?;
    let mut next = || parts.next().map(unescape);
    let finding = Finding {
        kind: next()?,
        statements: next()?.split('\0').map(str::to_owned).collect(),
        expected: next()?,
        got: next()?,
    };
    Some((seed, finding))
}

/// One kind of difference, over all cases.
#[derive(Debug)]
pub struct Group {
    /// How many cases showed it.
    pub count: usize,
    /// The seed of the smallest.
    pub seed: u64,
    /// The smallest.
    pub smallest: Finding,
}

/// What a whole run gave.
#[derive(Debug, Default)]
pub struct Summary {
    /// Cases run.
    pub cases: usize,
    /// Statements compared.
    pub compared: usize,
    /// Statements left out because SQL leaves their answer open.
    pub ambiguous: usize,
    /// The differences, by kind.
    pub groups: BTreeMap<String, Group>,
    /// What is not supported, and how often.
    pub unsupported: BTreeMap<String, usize>,
}

impl Summary {
    fn add(&mut self, seed: u64, finding: Finding) {
        let size = |finding: &Finding| finding.statements.iter().map(String::len).sum::<usize>();
        match self.groups.get_mut(&finding.kind) {
            None => {
                let group = Group {
                    count: 1,
                    seed,
                    smallest: finding,
                };
                self.groups.insert(group.smallest.kind.clone(), group);
            }
            Some(group) => {
                group.count += 1;
                if size(&finding) < size(&group.smallest) {
                    group.seed = seed;
                    group.smallest = finding;
                }
            }
        }
    }
}

/// What to run.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// The engine.
    pub kind: Kind,
    /// The first case.
    pub first: u64,
    /// How many cases at most.
    pub cases: u64,
    /// How long at most.
    pub seconds: u64,
    /// How many processes.
    pub jobs: u64,
}

/// Silence that means a statement will never end.
const SILENCE: Duration = Duration::from_secs(20);

/// Runs many cases in several processes.
///
/// # Errors
///
/// When the tool itself fails.
pub fn many(plan: Plan) -> Result<Summary, String> {
    let summary = Mutex::new(Summary::default());
    let deadline = Instant::now() + Duration::from_secs(plan.seconds);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..plan.jobs)
            .map(|job| {
                let summary = &summary;
                scope.spawn(move || one_worker(plan, plan.first + job, deadline, summary))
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

fn one_worker(
    plan: Plan,
    mut seed: u64,
    deadline: Instant,
    summary: &Mutex<Summary>,
) -> Result<(), String> {
    let end = plan.first + plan.cases;
    while seed < end {
        let left = deadline.saturating_duration_since(Instant::now()).as_secs();
        if left == 0 {
            break;
        }
        let mut command = myself().map_err(|error| error.to_string())?;
        command.arg("diff-worker").arg(plan.kind.name());
        command.args([seed, plan.jobs, end, left].map(|number| number.to_string()));
        let mut bad = None;
        let ended = watch(&mut command, SILENCE, &mut |line| {
            let Ok(mut summary) = summary.lock() else {
                return;
            };
            if let Some(number) = line.strip_prefix(BEGIN) {
                seed = number.parse().unwrap_or(seed);
            } else if let Some(counts) = line.strip_prefix(DONE) {
                let mut counts = counts.split(' ').filter_map(|count| count.parse().ok());
                summary.cases += 1;
                summary.compared += counts.next().unwrap_or(0);
                summary.ambiguous += counts.next().unwrap_or(0);
            } else if let Some(what) = line.strip_prefix(UNSUPPORTED) {
                *summary.unsupported.entry(unescape(what)).or_default() += 1;
            } else if let Some(finding) = line.strip_prefix(FINDING) {
                match decode(finding) {
                    Some((seed, finding)) => summary.add(seed, finding),
                    None => bad = Some(line.to_owned()),
                }
            } else {
                bad = Some(line.to_owned());
            }
        })
        .map_err(|error| error.to_string())?;
        if let Some(line) = bad {
            return Err(format!("a worker said: {line}"));
        }
        let what = match ended {
            End::Finished => break,
            End::Silent => "process: never ends".to_owned(),
            // The referee's own mistakes are not findings.
            End::Died(how) if how.contains("referee:") => return Err(how),
            End::Died(how) => format!("process: ended by {}", outline(&how)),
        };
        let finding = dead(plan.kind, seed, what);
        if let Ok(mut summary) = summary.lock() {
            summary.cases += 1;
            summary.add(seed, finding);
        }
        seed += plan.jobs;
    }
    Ok(())
}

/// A case that ended the process or never ends, made small by running it again
/// in processes of its own.
fn dead(kind: Kind, seed: u64, what: String) -> Finding {
    let hangs = what.contains("never ends");
    let (silence, tries) = if hangs {
        (Duration::from_secs(2), 40)
    } else {
        (Duration::from_secs(10), 400)
    };
    let mut fails = |statements: &[String]| {
        let Ok(mut command) = myself() else {
            return false;
        };
        command
            .args(["diff-case", &kind.name()])
            .arg(escape(&statements.join("\0")));
        match watch(&mut command, silence, &mut |_| {}) {
            Ok(End::Died(how)) => !hangs && !how.contains("referee:"),
            Ok(End::Silent) => hangs,
            _ => false,
        }
    };
    let statements = generate::case(seed);
    let small = if fails(&statements) {
        shrink::case(statements, tries, &mut fails)
    } else {
        statements
    };
    Finding {
        kind: what,
        statements: small,
        expected: "an answer".into(),
        got: "none".into(),
    }
}

/// Runs one case, given on the command line, and prints what it gave.
///
/// # Errors
///
/// When the tool itself fails.
pub fn one(kind: Kind, statements: Vec<String>) -> Result<bool, String> {
    let scratch = Scratch::new().map_err(|error| error.to_string())?;
    let report = run(kind, statements, &scratch)?;
    for finding in &report.findings {
        let deadline = Instant::now() + Duration::from_secs(60);
        let small = shrunk(kind, finding, &scratch, deadline);
        println!("{}", describe(&small));
    }
    println!(
        "{} statements compared, {} differences",
        report.compared,
        report.findings.len()
    );
    Ok(report.findings.is_empty())
}

/// A finding as text.
#[must_use]
pub fn describe(finding: &Finding) -> String {
    format!(
        "### {}\n\n```sql\n{};\n```\n\nExpected:\n```\n{}\n```\nGot:\n```\n{}\n```\n",
        finding.kind,
        finding.statements.join(";\n"),
        finding.expected,
        finding.got
    )
}

/// A run as text.
#[must_use]
pub fn summarize(plan: Plan, summary: &Summary) -> String {
    let mut out = format!(
        "# {} compared with SQLite {}\n\n{} cases from seed {}, {} statements compared, {} left out as ambiguous, {} kinds of difference.\n\n",
        plan.kind.name(),
        rusqlite::version(),
        summary.cases,
        plan.first,
        summary.compared,
        summary.ambiguous,
        summary.groups.len()
    );
    let mut groups: Vec<_> = summary.groups.values().collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group.count));
    for group in groups {
        let _ = writeln!(
            out,
            "{}\nIn {} cases. Smallest: seed {}.\n",
            describe(&group.smallest),
            group.count,
            group.seed
        );
    }
    if !summary.unsupported.is_empty() {
        out.push_str("## Not supported, and says so\n\n");
        for (what, count) in &summary.unsupported {
            let _ = writeln!(out, "- {what} ({count})");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(rows: &[i64]) -> Outcome {
        Ok(rows.iter().map(|value| vec![Value::Int(*value)]).collect())
    }

    #[test]
    fn order_counts_only_where_sql_and_sqlite_settle_it() {
        let (a, b) = (ints(&[1, 2]), ints(&[2, 1]));
        assert_eq!(compare("SELECT a FROM t", true, &a, &b), None);
        assert!(compare("SELECT a FROM t ORDER BY 1", true, &a, &b).is_some());
        assert_eq!(compare("SELECT a FROM t ORDER BY 1", false, &a, &b), None);
        let inner = "SELECT sum(a) OVER (ORDER BY b) FROM t";
        assert_eq!(compare(inner, true, &a, &b), None);
    }

    #[test]
    fn ambiguous_queries_are_left_out() {
        let scratch = Scratch::new().unwrap();
        let statements = [
            "CREATE TABLE t(a)",
            "INSERT INTO t VALUES (1), (2)",
            "SELECT a FROM t LIMIT 1",
        ];
        let statements = statements.map(str::to_owned).to_vec();
        let report = run(Kind::Sqlite, statements, &scratch).unwrap();
        assert_eq!((report.ambiguous, report.findings.len()), (1, 0));
    }

    #[test]
    fn changes_that_store_random_values_are_left_out() {
        let scratch = Scratch::new().unwrap();
        let statements = [
            "CREATE TABLE t(a INTEGER PRIMARY KEY)",
            "INSERT INTO t VALUES (9223372036854775807)",
            "INSERT INTO t VALUES (NULL)",
            "SELECT count(*) FROM t WHERE a % 2",
        ];
        let statements = statements.map(str::to_owned).to_vec();
        let report = run(Kind::Sqlite, statements, &scratch).unwrap();
        assert_eq!((report.ambiguous, report.findings.len()), (1, 0));
    }

    #[test]
    fn findings_survive_the_pipe() {
        let finding = Finding {
            kind: "a\tb".into(),
            statements: vec!["SELECT 'x\ny'".into(), "SELECT 2".into()],
            expected: "1\\n".into(),
            got: String::new(),
        };
        assert_eq!(decode(&encode(5, &finding)), Some((5, finding)));
    }
}
