//! How fast SQLDB's storage is beside SQLite, on real files.
//!
//! The two take turns, and each figure is the middle of several runs, so that
//! other programs disturb both alike. SQLDB has no SQL yet: SQLite also runs a
//! prepared statement for each row, which SQLDB will have to do as well.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_os::FileStorage;
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Database, Options};
use rusqlite::Connection;

const PATIENCE: Duration = Duration::from_secs(60);

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn clear(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

fn sqlite(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.busy_timeout(PATIENCE)?;
    connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL")?;
    Ok(connection)
}

fn ours(path: &Path) -> Result<(Database<FileStorage>, PageNumber), String> {
    let storage = FileStorage::open(path).map_err(text)?;
    let database = Database::open(storage, Options::default()).map_err(text)?;
    let mut transaction = database.write(PATIENCE).map_err(text)?;
    let root = transaction.create_table().map_err(text)?;
    transaction.commit().map_err(text)?;
    Ok((database, root))
}

/// Runs `one` in every thread until the time is up. Gives how often per second.
fn during(
    clients: u64,
    length: Duration,
    client: &(impl Fn() -> Result<(), String> + Sync),
) -> Result<f64, String> {
    let start = Instant::now();
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..clients)
            .map(|_| {
                scope.spawn(|| {
                    let mut count = 0_u32;
                    while start.elapsed() < length {
                        client()?;
                        count += 1;
                    }
                    Ok::<_, String>(count)
                })
            })
            .collect();
        let mut total = 0;
        for thread in threads {
            total += thread.join().map_err(|_| "a client died")??;
        }
        Ok(f64::from(total) / start.elapsed().as_secs_f64())
    })
}

/// One row per commit, each commit synced.
fn commits(path: &Path, clients: u64, length: Duration, of_ours: bool) -> Result<f64, String> {
    clear(path);
    let next = AtomicU64::new(1);
    if of_ours {
        let (database, root) = ours(path)?;
        let record = write_record(&[Value::Null, Value::Integer(1)]);
        return during(clients, length, &|| {
            let id = next.fetch_add(1, Ordering::Relaxed).cast_signed();
            let mut transaction = database.write(PATIENCE).map_err(text)?;
            transaction.put_row(root, id, &record).map_err(text)?;
            transaction.commit().map_err(text)
        });
    }
    let connection = sqlite(path).map_err(text)?;
    connection
        .execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, x)")
        .map_err(text)?;
    thread_local! {
        static OWN: std::cell::RefCell<Option<Connection>> = const { std::cell::RefCell::new(None) };
    }
    during(clients, length, &|| {
        let id = next.fetch_add(1, Ordering::Relaxed).cast_signed();
        OWN.with_borrow_mut(|own| {
            let connection = match own {
                Some(connection) => connection,
                None => own.insert(sqlite(path).map_err(text)?),
            };
            let mut statement = connection
                .prepare_cached("INSERT INTO t VALUES (?, 1)")
                .map_err(text)?;
            statement.execute([id]).map(|_| ()).map_err(text)
        })
    })
}

/// Rows of about 110 bytes in one transaction. Gives rows per second.
fn bulk(path: &Path, rows: u32, shuffled: bool, of_ours: bool) -> Result<f64, String> {
    clear(path);
    let mut ids: Vec<i64> = (1..=i64::from(rows)).collect();
    if shuffled {
        let mut rng = Rng::new(1);
        for at in (1..ids.len()).rev() {
            ids.swap(at, rng.index(at + 1));
        }
    }
    let data = "x".repeat(100);
    let start;
    if of_ours {
        let (database, root) = ours(path)?;
        start = Instant::now();
        let mut transaction = database.write(PATIENCE).map_err(text)?;
        for id in ids {
            let record = write_record(&[Value::Null, Value::Text(data.as_bytes())]);
            transaction.put_row(root, id, &record).map_err(text)?;
        }
        transaction.commit().map_err(text)?;
    } else {
        let mut connection = sqlite(path).map_err(text)?;
        connection
            .execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, x)")
            .map_err(text)?;
        start = Instant::now();
        let transaction = connection.transaction().map_err(text)?;
        let mut statement = transaction
            .prepare("INSERT INTO t VALUES (?, ?)")
            .map_err(text)?;
        for id in ids {
            statement.execute((id, &data)).map_err(text)?;
        }
        drop(statement);
        transaction.commit().map_err(text)?;
    }
    Ok(f64::from(rows) / start.elapsed().as_secs_f64())
}

/// The middle, the least and the most of an odd number of runs.
fn middle(mut runs: Vec<f64>) -> [f64; 3] {
    runs.sort_by(f64::total_cmp);
    let at = |index: usize| runs.get(index).copied().unwrap_or(0.0);
    [at(runs.len() / 2), at(0), at(runs.len().saturating_sub(1))]
}

/// Measures everything, with databases in this directory. Gives a table.
///
/// # Errors
///
/// When either engine fails.
pub fn measure(folder: &Path, rounds: u64, length: Duration, rows: u32) -> Result<String, String> {
    type Run<'a> = Box<dyn Fn(bool) -> Result<f64, String> + 'a>;
    std::fs::create_dir_all(folder).map_err(text)?;
    let path = folder.join("speed.db");
    let path = &path;
    let mut cases: Vec<(String, Run<'_>)> = Vec::new();
    for clients in [1, 8, 32] {
        let run = move |of_ours| commits(path, clients, length, of_ours);
        cases.push((format!("Commits, {clients} clients"), Box::new(run)));
    }
    for (name, shuffled) in [("in order", false), ("in random order", true)] {
        let run = move |of_ours| bulk(path, rows, shuffled, of_ours);
        cases.push((format!("Rows in one commit, {name}"), Box::new(run)));
    }
    let load = || std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let mut out = format!("Load before: {}\n\n", load().trim());
    out += "| Per second | SQLite | SQLDB | Ratio |\n|---|---:|---:|---:|\n";
    for (name, run) in cases {
        let (mut theirs, mut mine) = (Vec::new(), Vec::new());
        for _ in 0..rounds {
            theirs.push(run(false)?);
            mine.push(run(true)?);
        }
        let ([a, a0, a1], [b, b0, b1]) = (middle(theirs), middle(mine));
        let _ = writeln!(
            out,
            "| {name} | {a:.0} ({a0:.0}–{a1:.0}) | {b:.0} ({b0:.0}–{b1:.0}) | {:.1} |",
            b / a
        );
    }
    clear(path);
    let _ = write!(out, "\nLoad after: {}", load().trim());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_measures_both() {
        let scratch = crate::pool::Scratch::new().unwrap();
        let table = measure(&scratch.0, 1, Duration::from_millis(30), 200).unwrap();
        assert_eq!(table.matches("| Commits").count(), 3, "{table}");
        assert!(!table.contains("| 0 ("), "{table}");
        assert_eq!(middle(vec![3.0, 1.0, 2.0]), [2.0, 1.0, 3.0]);
    }
}
