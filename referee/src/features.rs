//! Which features of SQLite the others have, found by using each on a new database.

use std::fmt::Write as _;

use crate::engine::{Class, Kind, Outcome};
use crate::pool::Scratch;

/// Groups after `##`, features after `#`, and the statements that use each. The rows
/// and errors of SQLite are the measure.
pub const FEATURES: &str = include_str!("features.sql");

const START: &str = "<!-- features: written by `tsr compare` -->\n";
const END: &str = "<!-- /features -->\n";

/// How far an engine has a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Has {
    /// It gives the rows and errors of SQLite.
    Yes,
    /// It does only when asked to allow what it calls experimental.
    Flag,
    /// It refuses.
    No,
    /// It answers, but not as SQLite does.
    Differs,
    /// It panics, or reports a fault of its own.
    Fails,
}

/// A feature, and who has it.
#[derive(Debug)]
pub struct Feature {
    /// The group it is in.
    pub group: String,
    /// Its name.
    pub name: String,
    /// Whether SQLDB has it.
    pub sqldb: Has,
    /// Whether Turso has it.
    pub turso: Has,
    /// What went differently, of each engine.
    pub why: Vec<String>,
}

fn run(kind: Kind, statements: &[&str], scratch: &Scratch) -> Result<Vec<Outcome>, String> {
    scratch.clear().map_err(|error| error.to_string())?;
    let path = scratch.0.join("features.db");
    let mut engine = kind.open(&path).map_err(|failure| failure.message)?;
    Ok(statements.iter().map(|sql| engine.run(sql)).collect())
}

fn judge(statements: &[&str], ours: &[Outcome], theirs: &[Outcome]) -> (Has, String) {
    for ((sql, one), right) in statements.iter().zip(ours).zip(theirs) {
        let why = || format!("{sql}\n    gives {}, and SQLite {}", show(one), show(right));
        match (one, right) {
            (Ok(one), Ok(right)) if one == right => {}
            (Err(_), Err(_)) => {}
            (Err(failure), Ok(_)) => {
                let has = match failure.class {
                    Class::Broken | Class::Corrupt => Has::Fails,
                    _ if failure.message.contains("experimental") => Has::Flag,
                    _ => Has::No,
                };
                return (has, why());
            }
            (Ok(_), _) => return (Has::Differs, why()),
        }
    }
    (Has::Yes, String::new())
}

fn show(outcome: &Outcome) -> String {
    match outcome {
        Err(failure) => format!("the error {}", failure.message),
        Ok(rows) => {
            let row = |row: &Vec<_>| {
                row.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!(
                "({})",
                rows.iter().map(row).collect::<Vec<_>>().join("), (")
            )
        }
    }
}

/// Uses every feature on each engine. They are written as in [`FEATURES`].
///
/// # Errors
///
/// When a database cannot be opened, or SQLite itself has not got a feature.
pub fn compare(features: &str) -> Result<Vec<Feature>, String> {
    let scratch = Scratch::new().map_err(|error| error.to_string())?;
    let (mut group, mut found) = (String::new(), Vec::new());
    for part in features.split("\n\n") {
        let part = part.trim();
        if let Some(name) = part.strip_prefix("## ") {
            name.clone_into(&mut group);
            continue;
        }
        let (name, sql) = part.split_once('\n').ok_or("a feature without SQL")?;
        let name = name.strip_prefix("# ").ok_or("a feature without a name")?;
        let statements: Vec<_> = sql
            .split(";\n")
            .map(|sql| sql.trim_end_matches(';'))
            .collect();
        let right = run(Kind::Sqlite, &statements, &scratch)?;
        // What must fail says so.
        for (sql, outcome) in statements.iter().zip(&right) {
            let fails = sql.starts_with("/* fails */");
            if outcome.is_err() != fails {
                return Err(format!(
                    "{name}: SQLite does not do what is said: {sql}: {outcome:?}"
                ));
            }
        }
        let mut why = Vec::new();
        let mut has = |kind: Kind| -> Result<Has, String> {
            let (has, what) = judge(&statements, &run(kind, &statements, &scratch)?, &right);
            if has != Has::Yes {
                why.push(format!("{}: {what}", kind.name()));
            }
            Ok(has)
        };
        found.push(Feature {
            group: group.clone(),
            name: name.to_owned(),
            sqldb: has(Kind::Sqldb)?,
            turso: has(Kind::Turso)?,
            why,
        });
    }
    Ok(found)
}

/// Tables of them for a document, one for each group.
#[must_use]
pub fn table(features: &[Feature]) -> String {
    let word = |has| match has {
        Has::Yes => "✅",
        Has::Flag => "🧪 behind a flag",
        Has::No => "—",
        Has::Differs => "⚠️ another answer",
        Has::Fails => "❌ fails",
    };
    let count = |of: fn(&Feature) -> Has| features.iter().filter(|own| of(own) == Has::Yes).count();
    let mut text = format!(
        "Of {} features, SQLDB has {} and Turso {}.\n",
        features.len(),
        count(|own| own.sqldb),
        count(|own| own.turso),
    );
    let mut group = "";
    for own in features {
        if own.group != group {
            group = &own.group;
            let _ = write!(text, "\n| {group} | SQLDB | Turso |\n|---|---|---|\n");
        }
        let (ours, theirs) = (word(own.sqldb), word(own.turso));
        let _ = writeln!(text, "| {} | {ours} | {theirs} |", own.name);
    }
    text
}

/// Puts the tables into a document, between the marks for them.
///
/// # Errors
///
/// When it has no such marks.
pub fn put(document: &str, table: &str) -> Result<String, String> {
    let (before, rest) = document.split_once(START).ok_or("no place for the table")?;
    let (_, after) = rest.split_once(END).ok_or("no end of the table")?;
    Ok(format!("{before}{START}{table}{END}{after}"))
}
