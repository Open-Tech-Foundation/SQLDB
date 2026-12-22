//! Real files, shared with SQLite in another program: each must keep the other
//! out. And a program of ours that is killed while it commits.
//!
//! SQLite never opens a file here that this program has open: on POSIX systems
//! that would drop our lock (SPEC §5.4). This file's own program is run again to
//! play the other one.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use otf_sqldb_os::FileStorage;
use otf_sqldb_storage::{Database, Error, Options};
use rusqlite::Connection;
use rusqlite::types::Value as Sql;

mod common;
use common::{TREES, build, directory, key, record, roots, scan, select};

fn open(path: &Path) -> Result<Database<FileStorage>, Error> {
    Database::open(FileStorage::open(path)?, Options::default())
}

/// Commits rows with these numbers to the table `w`, saying each when it is done.
fn commit(
    database: &Database<FileStorage>,
    numbers: std::ops::Range<i64>,
    mut done: impl FnMut(i64),
) {
    let root = roots(&database.read()).unwrap()["w"];
    for number in numbers {
        let mut transaction = database.write(Duration::ZERO).unwrap();
        let row = [number.into(), "ours".to_owned().into(), 1.into()];
        transaction
            .put_entry(root, &key(&row[..2], false), &record(&row))
            .unwrap();
        transaction.commit().unwrap();
        done(number);
    }
}

/// The other program. It does what each line of its input says, and answers.
#[test]
fn the_other_program() {
    let Some(path) = std::env::var_os("REFEREE_LOCK") else {
        return;
    };
    let path = Path::new(&path);
    let mut connection = None;
    let mut ours = None;
    for line in std::io::stdin().lines() {
        let line = line.unwrap();
        let answer = match line.as_str() {
            "ours" => match open(path) {
                Ok(database) => {
                    ours = Some(database);
                    "ok".to_owned()
                }
                Err(error) => error.to_string(),
            },
            "commit" => {
                commit(ours.as_ref().unwrap(), 1_000_000..2_000_000, |number| {
                    println!("> {number}");
                });
                "ok".to_owned()
            }
            sql => {
                // Kept once it is open, and tried again if it could not be.
                let opened = match connection.take() {
                    Some(connection) => Ok(connection),
                    None => Connection::open(path),
                };
                match opened {
                    Ok(opened) => {
                        opened.busy_timeout(Duration::ZERO).unwrap();
                        let done = opened.execute_batch(sql);
                        connection = Some(opened);
                        done.map_or_else(|error| error.to_string(), |()| "ok".to_owned())
                    }
                    Err(error) => format!("{NOT_OPENED}{error}"),
                }
            }
        };
        println!("> {answer}");
    }
}

struct Other {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Other {
    fn start(path: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["the_other_program", "--exact", "--nocapture"])
            .env("REFEREE_LOCK", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }

    /// The next answer, or `None` when it has ended.
    fn answer(&mut self) -> Option<String> {
        let mut line = String::new();
        while self.output.read_line(&mut line).unwrap() > 0 {
            // The test runner says things too, without ending its line.
            if let Some((_, answer)) = line.trim_end().split_once("> ") {
                return Some(answer.to_owned());
            }
            line.clear();
        }
        None
    }

    fn ask(&mut self, what: &str) -> String {
        writeln!(self.input, "{what}").unwrap();
        self.answer().unwrap()
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const READ: &str = "SELECT count(*) FROM t";
const WRITE: &str = "INSERT INTO w VALUES (5000000, 'theirs', 1)";

const NOT_OPENED: &str = "cannot open: ";

fn is_refused(answer: &str) -> bool {
    // On opening a file, SQLite reads its header before it takes a lock. On
    // Windows a lock also keeps others from reading, so it gets no further.
    let unread = cfg!(windows) && answer.starts_with(&format!("{NOT_OPENED}disk I/O error"));
    unread || answer.contains("locked") || answer.contains("locking protocol")
}

#[test]
fn sqlite_is_kept_out_while_we_have_the_file() {
    for wal in [false, true] {
        let path = directory(&format!("lock-ours-{wal}")).join("a.db");
        drop(build(&path, 4096, 0, 50, wal));
        // One that had it open before, without using it now.
        let mut before = Other::start(&path);
        if !wal {
            assert_eq!(before.ask(READ), "ok");
        }
        let database = open(&path).unwrap();
        let mut after = Other::start(&path);
        for committed in [false, true] {
            for other in [&mut before, &mut after] {
                for sql in [
                    READ,
                    WRITE,
                    "PRAGMA wal_checkpoint",
                    "PRAGMA journal_mode = DELETE; BEGIN IMMEDIATE",
                ] {
                    if !wal && sql.contains("checkpoint") {
                        // A connection that is not in WAL mode has none to
                        // checkpoint. It says so without looking at the file.
                        continue;
                    }
                    let answer = other.ask(sql);
                    assert!(is_refused(&answer), "{wal} {committed} {sql}: {answer}");
                }
            }
            if !committed {
                commit(&database, 1_000_000..1_000_010, |_| ());
            }
        }
        assert!(database.close().unwrap());
        for other in [&mut before, &mut after] {
            assert_eq!(other.ask(READ), "ok");
        }
        assert_eq!(after.ask(WRITE), "ok");
        drop((before, after));
        let connection = Connection::open(&path).unwrap();
        let count = "SELECT count(*) FROM w WHERE j IN ('ours', 'theirs')";
        assert_eq!(select(&connection, count), [[11.into()]]);
        let check = select(&connection, "PRAGMA integrity_check");
        assert_eq!(check, [["ok".to_owned().into()]]);
    }
}

#[test]
fn we_are_kept_out_while_sqlite_has_the_file() {
    let path = directory("lock-theirs").join("a.db");
    drop(build(&path, 4096, 0, 50, false));
    let mut sqlite = Other::start(&path);
    let busy = || matches!(open(&path), Err(Error::Busy));
    // In a journal mode it has the file only during a transaction.
    for sql in [
        "BEGIN; SELECT * FROM t",
        "BEGIN IMMEDIATE",
        "BEGIN EXCLUSIVE",
    ] {
        assert_eq!(sqlite.ask(sql), "ok");
        assert!(busy(), "{sql}");
        assert_eq!(sqlite.ask("COMMIT"), "ok");
        assert!(!busy(), "{sql}");
    }
    // In WAL mode, for as long as it is open.
    assert_eq!(sqlite.ask("PRAGMA journal_mode = WAL"), "ok");
    assert_eq!(sqlite.ask(WRITE), "ok");
    assert!(busy());
    // Killed, it leaves its WAL and -shm.
    drop(sqlite);
    assert!(path.with_extension("db-wal").exists());
    let database = open(&path).unwrap();
    let reader = database.read();
    let root = roots(&reader).unwrap()["w"];
    let rows = scan(&mut reader.index(root), true, 3).unwrap();
    assert!(rows.iter().any(|row| row[0] == 5_000_000.into()));
}

#[test]
fn what_a_killed_program_committed_is_there() {
    for round in 0..6 {
        let path = directory(&format!("lock-killed-{round}")).join("a.db");
        drop(build(&path, 1024, 0, 50, round % 2 == 0));
        let mut other = Other::start(&path);
        assert_eq!(other.ask("ours"), "ok");
        assert!(matches!(open(&path), Err(Error::Busy)));
        writeln!(other.input, "commit").unwrap();
        let mut last = 0;
        for _ in 0..20 + round * 13 {
            last = other.answer().unwrap().parse::<i64>().unwrap();
        }
        other.child.kill().unwrap();
        other.child.wait().unwrap();
        // It said these before it died.
        while let Some(answer) = other.answer() {
            last = answer.parse().unwrap_or(last);
        }

        let database = open(&path).unwrap();
        let reader = database.read();
        let root = roots(&reader).unwrap()["w"];
        let rows = scan(&mut reader.index(root), true, 3).unwrap();
        drop(reader);
        commit(&database, 3_000_000..3_000_003, |_| ());
        assert!(database.close().unwrap());
        let connection = Connection::open(&path).unwrap();
        let mut theirs = select(&connection, TREES[1].1);
        theirs.retain(|row| !matches!(row[0], Sql::Integer(3_000_000..3_000_003)));
        assert_eq!(theirs, rows, "{round}");
        let expected: Vec<_> = (1_000_000..=last).collect();
        let found: Vec<_> = rows
            .iter()
            .filter_map(|row| match row[0] {
                Sql::Integer(number @ 1_000_000..2_000_000) => Some(number),
                _ => None,
            })
            .collect();
        // Perhaps one more, that it had no time to say.
        assert!(found.len() - expected.len() <= 1, "{round}");
        assert_eq!(found[..expected.len()], expected, "{round}");
        let check = select(&connection, "PRAGMA integrity_check");
        assert_eq!(check, [["ok".to_owned().into()]]);
    }
}
