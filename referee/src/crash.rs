//! Power cuts at every write of a real workload.
//!
//! The engine runs unmodified, in a process of its own under `strace`, over its
//! real file code. `otf-sqldb-sim` then gives back the files as each power cut
//! could have left them, and both SQLite and the engine must find in them every
//! acknowledged commit, whole, and nothing else but the one under way.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use otf_sqldb_sim::trace::{self, Trace};
use otf_sqldb_sim::{Cut, Failed, Files, Rng, power_cuts};

use crate::diff::outline;
use crate::engine::{Engine, Failure, Kind, Sqlite, Value};
use crate::ours;
use crate::pool::{Scratch, myself};

/// The transactions of a workload. The first makes the tables.
#[must_use]
pub fn workload(seed: u64, commits: u64) -> Vec<Vec<String>> {
    let mut rng = Rng::new(seed);
    let mut transactions = vec![vec![
        "CREATE TABLE kv(id INTEGER PRIMARY KEY, name TEXT UNIQUE, data TEXT)".to_owned(),
        "CREATE TABLE done(number INTEGER PRIMARY KEY)".to_owned(),
        "CREATE INDEX by_data ON kv(data)".to_owned(),
    ]];
    let mut next = 0;
    for number in 1..commits {
        let mut statements = Vec::new();
        for _ in 0..1 + rng.index(4) {
            statements.push(match rng.below(6) {
                0 => format!("DELETE FROM kv WHERE id % 7 = {}", rng.below(7)),
                1 => format!(
                    "UPDATE kv SET data = data || 'x{number}' WHERE id % 5 = {}",
                    rng.below(5)
                ),
                // Some fit in a cell, some need overflow pages.
                kind => {
                    next += 1;
                    let length = if kind == 2 { 9000 } else { 300 };
                    let data = format!("{next:04}").repeat(rng.index(length) / 4);
                    format!("INSERT INTO kv VALUES ({next}, 'name {next}', '{data}')")
                }
            });
        }
        statements.push(format!("INSERT INTO done VALUES ({number})"));
        transactions.push(statements);
    }
    transactions
}

/// Everything in the database, or that the tables are not there yet.
fn contents(engine: &mut dyn Engine) -> Result<String, Failure> {
    let tables = engine.run("SELECT count(*) FROM sqlite_schema WHERE type = 'table'")?;
    if tables == [[Value::Int(0)]] {
        return Ok("no tables".into());
    }
    let mut text = String::new();
    for sql in [
        "SELECT * FROM kv ORDER BY id",
        "SELECT * FROM done ORDER BY number",
    ] {
        for row in engine.run(sql)? {
            for value in row {
                let _ = write!(text, "{value}|");
            }
            text.push('\n');
        }
    }
    Ok(text)
}

fn run(engine: &mut dyn Engine, sql: &str) -> Result<(), String> {
    let outcome = engine.run(sql);
    outcome
        .map(|_| ())
        .map_err(|failure| format!("{}: {sql:.60}", failure.message))
}

/// Does the workload, writing `ack <n>` after commit `n`. This is the worker
/// that `strace` watches.
///
/// # Errors
///
/// When a statement fails.
pub fn work(kind: Kind, path: &Path, seed: u64, commits: u64) -> Result<(), String> {
    let mut out = std::io::stdout();
    let mut number = 0;
    // In one write, so that the trace has it on one line.
    let mut acknowledge = || {
        number += 1;
        let ack = format!("ack {number}\n");
        out.write_all(ack.as_bytes()).map_err(|e| e.to_string())?;
        out.flush().map_err(|error| error.to_string())
    };
    if kind == Kind::Sqldb {
        return ours::work(path, seed, &workload(seed, commits), acknowledge);
    }
    let mut engine = kind.open(path).map_err(|failure| failure.message)?;
    run(&mut *engine, "PRAGMA journal_mode = WAL")?;
    run(&mut *engine, "PRAGMA synchronous = FULL")?;
    let mut rng = Rng::new(seed ^ 1);
    for transaction in workload(seed, commits) {
        run(&mut *engine, "BEGIN IMMEDIATE")?;
        for sql in transaction {
            run(&mut *engine, &sql)?;
        }
        run(&mut *engine, "COMMIT")?;
        acknowledge()?;
        // Checkpoints are where a WAL engine can lose data.
        let mode = ["PASSIVE", "FULL", "RESTART", "TRUNCATE"][rng.index(4)];
        if rng.percent(25) {
            run(&mut *engine, &format!("PRAGMA wal_checkpoint({mode})"))?;
        }
    }
    Ok(())
}

/// What to run.
#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// The engine.
    pub kind: Kind,
    /// The seed of the workload.
    pub seed: u64,
    /// How many transactions.
    pub commits: u64,
    /// How many random losses at each cut, besides the fixed ones.
    pub random: u64,
    /// How many threads.
    pub jobs: usize,
}

/// What a run gave.
#[derive(Debug, Default)]
pub struct Summary {
    /// Operations recorded.
    pub operations: usize,
    /// Power cuts tried.
    pub cuts: usize,
    /// The files the engine wrote.
    pub names: Vec<String>,
    /// The cuts it did not survive, by kind: how many, and the first.
    pub groups: BTreeMap<String, (usize, Failed)>,
}

/// Records the workload and cuts the power everywhere in it.
///
/// # Errors
///
/// When the tool itself fails.
pub fn simulate(plan: Plan) -> Result<Summary, String> {
    let text = |error: std::io::Error| error.to_string();
    let scratch = Scratch::new().map_err(text)?;
    let live = Scratch::new().map_err(text)?;
    let database = live.0.join("a.db");
    let program = PathBuf::from(myself().map_err(text)?.get_program());
    let name = plan.kind.name();
    let (seed, commits) = (plan.seed.to_string(), plan.commits.to_string());
    let path = database.to_str().ok_or("the path is not UTF-8")?;
    let arguments = ["crash-worker", &name, path, &seed, &commits];
    // The `-shm` file is rebuilt from the WAL after a restart.
    let trace = trace::record(&program, &arguments, &live.0, &scratch.0, &["-shm"])?;

    // What the database holds after each commit.
    let mut sqlite = Sqlite::open(Path::new(":memory:")).map_err(|failure| failure.message)?;
    let mut states = vec!["no tables".to_owned()];
    for transaction in workload(plan.seed, plan.commits) {
        for sql in transaction {
            run(&mut sqlite, &sql)?;
        }
        states.push(contents(&mut sqlite).map_err(|failure| failure.message)?);
    }

    let rooms: Vec<Scratch> = (0..plan.jobs.max(1))
        .map(|_| Scratch::new().map_err(text))
        .collect::<Result<_, _>>()?;
    let check =
        |thread: usize, cut: &Cut| survives(plan.kind, &trace, &states, &rooms[thread], cut);
    let (cuts, failed) = power_cuts(&trace.log, plan.random, plan.jobs, &check)?;
    if cuts == 0 {
        return Err("the workload wrote nothing".into());
    }
    let mut summary = Summary {
        operations: trace.log.ops.len(),
        cuts,
        names: trace.names.values().cloned().collect(),
        groups: BTreeMap::new(),
    };
    for cut in failed {
        let group = summary.groups.entry(outline(&cut.why));
        group.or_insert((0, cut)).0 += 1;
    }
    Ok(summary)
}

fn restore(files: &Files, trace: &Trace, room: &Scratch) -> std::io::Result<()> {
    room.clear()?;
    for (file, bytes) in files {
        if let Some(name) = trace.names.get(file) {
            std::fs::write(room.0.join(name), bytes)?;
        }
    }
    Ok(())
}

/// Opens what a power cut left, with SQLite and with the engine itself.
fn survives(
    kind: Kind,
    trace: &Trace,
    states: &[String],
    room: &Scratch,
    cut: &Cut,
) -> Result<(), String> {
    let mark = usize::try_from(cut.mark).unwrap_or(usize::MAX);
    let mut readers = vec![("SQLite", Kind::Sqlite)];
    if kind == Kind::Turso {
        readers.push(("Turso", kind));
    }
    if kind == Kind::Sqldb {
        readers.push(("SQLDB", kind));
    }
    for (name, reader) in readers {
        restore(&cut.files, trace, room).map_err(|error| error.to_string())?;
        let path = room.0.join("a.db");
        let says = |failure: Failure| format!("{name} cannot read it: {}", failure.message);
        let found = if reader == Kind::Sqldb {
            ours::contents(&path).map_err(|why| format!("{name} cannot read it: {why}"))?
        } else {
            let mut engine = reader.open(&path).map_err(says)?;
            let found = contents(&mut *engine).map_err(says)?;
            let check = engine.run("PRAGMA integrity_check").map_err(says)?;
            if check != [[Value::Text(b"ok".into())]] {
                let first = check.first().and_then(|row| row.first());
                let first = first.map(ToString::to_string).unwrap_or_default();
                return Err(format!("{name} finds damage: {first}"));
            }
            found
        };
        match states.iter().position(|state| *state == found) {
            None => return Err(format!("{name} reads a state that never was")),
            Some(state) if state < mark => {
                return Err(format!(
                    "{name} finds acknowledged commits lost: {} of {mark}",
                    mark - state
                ));
            }
            Some(state) if state > mark + 1 => {
                return Err(format!("{name} finds commits that never happened"));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// A run as text.
#[must_use]
pub fn summarize(plan: Plan, summary: &Summary) -> String {
    let mut out = format!(
        "# {} and power cuts\n\n{} commits (seed {}), {} operations on {}, {} power cuts, {} not survived.\n",
        plan.kind.name(),
        plan.commits,
        plan.seed,
        summary.operations,
        summary.names.join(", "),
        summary.cuts,
        summary
            .groups
            .values()
            .map(|(count, _)| count)
            .sum::<usize>()
    );
    for (kind, (count, first)) in &summary.groups {
        let _ = write!(
            out,
            "\n### {kind}\n\n{count} cuts. The first, after operation {}, {:?}: {}\n",
            first.at, first.loss, first.why
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workload_is_valid_and_every_commit_changes_something() {
        let mut sqlite = Sqlite::open(Path::new(":memory:")).unwrap();
        let mut states = std::collections::BTreeSet::new();
        for transaction in workload(1, 60) {
            for sql in transaction {
                run(&mut sqlite, &sql).unwrap();
            }
            states.insert(contents(&mut sqlite).unwrap());
        }
        assert_eq!(states.len(), 60);
        assert_eq!(workload(1, 60), workload(1, 60));
    }
}
