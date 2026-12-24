//! Our check of a file's structure, compared with the verdict of SQLite's
//! `integrity_check` on whole and damaged files.

use std::io::{Seek, Write};
use std::path::Path;

use otf_sqldb::{Database, ErrorCode, ErrorKind, Options};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{MemoryStorage, Problem, Reader, Result, Role, Storage};
use rusqlite::{Connection, params_from_iter};
use sqldb_referee::integrity::check_reader;

mod common;
use common::{build, directory, value};

fn ours(database: &[u8], wal: &[u8]) -> Result<Vec<Problem>> {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database)?;
    storage.write(Role::Wal, 0, wal)?;
    Reader::open(storage)?.map_or(Ok(Vec::new()), |reader| reader.check(100))
}

/// Whether our `integrity_check`, which looks at the rows too, finds nothing.
fn is_ok(database: &[u8]) -> bool {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database).unwrap();
    let again = storage.another();
    let database = match Database::open(storage, Options::default()) {
        Ok(database) => database,
        Err(error) if error.code() == ErrorCode::ReadOnly => {
            let reader = Reader::open(again).unwrap().unwrap();
            return check_reader(&reader, 5).is_ok_and(|problems| problems.is_empty());
        }
        Err(_) => return false,
    };
    let mut connection = database.connect();
    match connection.query("PRAGMA integrity_check(5)", &[]) {
        Ok(mut rows) => rows.next().unwrap().unwrap().get::<&str>(0).unwrap() == "ok",
        Err(error) => {
            assert!(!matches!(error.kind, ErrorKind::Internal(_)), "{error}");
            false
        }
    }
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Sound,
    /// Pages, trees or the freelist are damaged.
    Structure(String),
    /// The structure is sound, but not what the rows say.
    Content(String),
    /// It could not get as far as checking.
    Refused(String),
}

fn verdict(path: &Path) -> Verdict {
    let connection = Connection::open(path).unwrap();
    let mut first = String::new();
    // Only the first problem, as the ones after it can be its results.
    let result = connection.query_row("PRAGMA integrity_check(1)", [], |row| {
        first = row.get(0)?;
        Ok(())
    });
    match result {
        Err(error) => Verdict::Refused(error.to_string()),
        Ok(()) if first == "ok" => Verdict::Sound,
        Ok(()) if first.starts_with("***") => Verdict::Structure(first),
        Ok(()) => Verdict::Content(first),
    }
}

/// A file with `auto_vacuum`, over several pages of the pointer map.
fn vacuumed(path: &Path, page_size: usize, rows: u32, mode: &str) -> Connection {
    let mut connection = Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "PRAGMA synchronous = OFF; PRAGMA page_size = {page_size}; PRAGMA auto_vacuum = {mode};
             CREATE TABLE t(a, b, c); CREATE INDEX ta ON t(a); CREATE TABLE gone(x);
             CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID; CREATE INDEX tb ON t(b DESC, c)"
        ))
        .unwrap();
    let mut rng = Rng::new(page_size as u64);
    let transaction = connection.transaction().unwrap();
    for row in 0..rows {
        let values: Vec<_> = (0..3).map(|_| value(&mut rng, page_size)).collect();
        transaction
            .execute("INSERT INTO t VALUES (?, ?, ?)", params_from_iter(values))
            .unwrap();
        transaction
            .execute(
                "INSERT INTO w VALUES (?, zeroblob(? * 9))",
                [row * 7 % rows, row],
            )
            .unwrap();
    }
    let change = "DELETE FROM t WHERE rowid % 3 = 0; DROP TABLE gone";
    transaction.execute_batch(change).unwrap();
    transaction.commit().unwrap();
    connection
}

fn sound(path: &Path) {
    assert_eq!(verdict(path), Verdict::Sound);
    let database = std::fs::read(path).unwrap();
    let wal = std::fs::read(path.with_extension("db-wal")).unwrap_or_default();
    assert_eq!(ours(&database, &wal).unwrap(), [], "{}", path.display());
}

#[test]
fn whole_files() {
    std::thread::scope(|scope| {
        for page_size in [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
            scope.spawn(move || whole(page_size));
        }
    });
}

fn whole(page_size: usize) {
    let folder = directory(&format!("check-{page_size}"));
    let rows = if page_size > 4096 { 100 } else { 300 };
    for (name, reserved, wal) in [("a", 0, false), ("b", 32, false), ("c", 0, true)] {
        let path = folder.join(name).with_extension("db");
        let _connection = build(&path, page_size, reserved, rows, wal);
        sound(&path);
    }
    for mode in ["FULL", "INCREMENTAL"] {
        let path = folder.join(mode).with_extension("db");
        let connection = vacuumed(&path, page_size, 200, mode);
        sound(&path);
        connection
            .execute_batch("PRAGMA incremental_vacuum(5)")
            .unwrap();
        sound(&path);
    }
}

/// Views, triggers and virtual tables have no tree.
#[test]
fn a_schema_with_everything() {
    let path = directory("check-schema").join("a.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA page_size = 512; BEGIN;
             CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE, b AS (a || 'x') STORED);
             CREATE VIEW v AS SELECT a FROM t;
             CREATE TRIGGER r AFTER INSERT ON t BEGIN DELETE FROM t WHERE a = 5; END;
             CREATE VIRTUAL TABLE f USING fts5(body);
             CREATE INDEX part ON t(b) WHERE a > 3; CREATE INDEX part2 ON t(lower(b));
             INSERT INTO t(a) SELECT value FROM generate_series(1, 300);
             INSERT INTO f SELECT 'some words ' || a FROM t; ANALYZE; COMMIT",
        )
        .or_else(|_| {
            // Without generate_series.
            connection.execute_batch(
                "INSERT INTO t(a) WITH n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 300)
                 SELECT x FROM n;
                 INSERT INTO f SELECT 'some words ' || a FROM t; ANALYZE; COMMIT",
            )
        })
        .unwrap();
    sound(&path);
}

/// Changes a file in one place, mostly where its structure is.
fn change(rng: &mut Rng, bytes: &mut [u8], page_size: usize) -> String {
    let pages = bytes.len() / page_size;
    let page = rng.index(pages) * page_size;
    match rng.index(20) {
        // Numbers of the file's header: its pages, freelist, roots, vacuum.
        0..=2 => {
            let at = [28, 32, 36, 52, 64][rng.index(5)] + 3 - rng.index(2);
            let by = 1 + rng.index(4) as u8;
            bytes[at] = bytes[at].wrapping_add(by);
            format!("header byte {at} + {by}")
        }
        // A page in the place of another.
        3 | 4 => {
            let to = (1 + rng.index(pages - 1)) * page_size;
            bytes.copy_within(page.max(page_size)..page.max(page_size) + page_size, to);
            format!("page at {page} copied to {to}")
        }
        _ => {
            let start = if page == 0 { 100 } else { 0 };
            let width = match rng.index(10) {
                0..=3 => 12,
                4..=7 => 60,
                _ => page_size - start,
            };
            let at = page + start + rng.index(width);
            let by = 1 + rng.index(255) as u8;
            bytes[at] = bytes[at].wrapping_add(by);
            format!("byte {at} + {by}")
        }
    }
}

/// Where SQLite finds the structure sound so must we, and where it does not
/// neither may we.
/// Several rounds at once.
fn agrees(path: &Path, page_size: usize, seed: u64) {
    let whole = &std::fs::read(path).unwrap()[..];
    std::thread::scope(|scope| {
        for round in 0..4 {
            let copy = path.with_file_name(format!("{round}.db"));
            scope.spawn(move || agrees_on(whole, &copy, page_size, seed * 100 + round));
        }
    });
}

fn agrees_on(whole: &[u8], path: &Path, page_size: usize, seed: u64) {
    let mut file = std::fs::File::create(path).unwrap();
    let mut rng = Rng::new(seed);
    let (mut good, mut bad, mut refused) = (0, 0, 0);
    for step in 0..700 {
        let mut bytes = whole.to_vec();
        let change = change(&mut rng, &mut bytes, page_size);
        // In place, as some file systems flush a file that was cut first.
        file.rewind().unwrap();
        file.write_all(&bytes).unwrap();
        let found = ours(&bytes, &[]);
        let clean = matches!(&found, Ok(problems) if problems.is_empty());
        let ok = is_ok(&bytes);
        let theirs = verdict(path);
        if !matches!(theirs, Verdict::Refused(_)) {
            let same = ok == (theirs == Verdict::Sound);
            assert!(
                same,
                "step {step}, {change}: ok is {ok}, SQLite: {theirs:?}"
            );
        }
        match theirs {
            Verdict::Sound => {
                assert!(clean, "step {step}, {change}: only we find {found:?}");
                good += 1;
            }
            Verdict::Structure(what) => {
                assert!(!clean, "step {step}, {change}: we do not find {what}");
                bad += 1;
            }
            Verdict::Content(what) => {
                // Damaged for both. SQLite's check of the structure accepts a
                // page from an index in a table, and misses the rows later.
                let other = "a page of the other kind of tree";
                let known = found.is_ok_and(|all| all.iter().all(|one| one.what == other));
                assert!(
                    known,
                    "step {step}, {change}: only we find it before {what}"
                );
                good += usize::from(clean);
            }
            Verdict::Refused(_) => refused += 1,
        }
    }
    assert!(good > 50 && bad > 150, "{good} {bad} {refused}");
}

#[test]
fn damaged_files() {
    let path = directory("check-damaged").join("a.db");
    drop(build(&path, 512, 0, 60, false));
    agrees(&path, 512, 1);
}

#[test]
fn damaged_files_with_a_pointer_map() {
    let path = directory("check-mapped").join("a.db");
    drop(vacuumed(&path, 512, 100, "INCREMENTAL"));
    // More than one page of the map.
    assert!(std::fs::metadata(&path).unwrap().len() > 210 * 512);
    agrees(&path, 512, 2);
}

#[test]
fn damaged_files_with_large_pages() {
    let path = directory("check-large").join("a.db");
    drop(build(&path, 4096, 0, 60, false));
    agrees(&path, 4096, 3);
}

/// SQLite takes the missing root of a view for its mark of a partial check, and
/// then skips the freelist and unused pages. We do not.
#[test]
fn a_view_does_not_make_the_check_partial() {
    let path = directory("check-view").join("a.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch("CREATE TABLE t(a); CREATE VIEW v AS SELECT 1; INSERT INTO t VALUES (zeroblob(20000)); DELETE FROM t")
        .unwrap();
    drop(connection);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[39] += 1;
    std::fs::write(&path, &bytes).unwrap();
    assert_eq!(verdict(&path), Verdict::Sound);
    let found = ours(&bytes, &[]).unwrap();
    assert!(
        found.len() == 1 && found[0].what.contains("free"),
        "{found:?}"
    );
}
