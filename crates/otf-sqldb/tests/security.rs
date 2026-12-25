//! What went wrong in SQLite, by the list in RESEARCH §1.1. Each must be an ordinary
//! error here, or an ordinary answer, with no panic and no overflow of the stack.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, MemoryStorage, Options, Policy, Role, Storage,
    Value,
};

fn database(options: Options) -> Database<MemoryStorage> {
    Database::open(MemoryStorage::default(), options).unwrap()
}

/// Runs it on a stack far smaller than any program gives, so that depth would show.
fn on_a_small_stack(work: impl FnOnce() + Send + 'static) {
    let thread = std::thread::Builder::new().stack_size(512 << 10);
    thread.spawn(work).unwrap().join().unwrap();
}

/// What the first value of the answer is, or why there is none.
fn ask(conn: &mut Connection<'_, MemoryStorage>, sql: &str) -> Result<Value, ErrorCode> {
    let mut rows = conn.query(sql, &[]).map_err(|error| error.code())?;
    let row = rows.next().map_err(|error| error.code())?;
    Ok(row.map_or(Value::Null, |row| row.get(0).unwrap()))
}

/// CVE-2026-119371.
#[test]
fn tens_of_thousands_of_chained_ctes() {
    on_a_small_stack(|| {
        let chain = |length: usize| {
            let more: String = (1..length)
                .map(|i| format!(", c{i} AS (SELECT x FROM c{})", i - 1))
                .collect();
            format!(
                "WITH c0 AS (SELECT 7 AS x){more} SELECT x FROM c{}",
                length - 1
            )
        };
        let db = database(Options::default());
        let mut conn = db.connect();
        assert_eq!(ask(&mut conn, &chain(400)), Ok(Value::Integer(7)));
        assert_eq!(
            ask(&mut conn, &chain(50_000)),
            Err(ErrorCode::LimitExceeded)
        );
        // Views are the same in another form, and each is a statement of its own.
        conn.execute("CREATE VIEW v0 AS SELECT 7 AS x", &[])
            .unwrap();
        let mut last = None;
        for i in 1..3000 {
            let view = format!("CREATE VIEW v{i} AS SELECT x FROM v{}", i - 1);
            last = conn.execute(&view, &[]).err().map(|error| error.code());
            if last.is_some() {
                break;
            }
        }
        let read = last.map_or_else(|| ask(&mut conn, "SELECT x FROM v2999"), Err);
        assert_eq!(read, Err(ErrorCode::LimitExceeded));
    });
}

/// CVE-2026-119376, and CVE-2026-119591 for what is freed again.
#[test]
fn deep_expressions() {
    on_a_small_stack(|| {
        let db = database(Options::default());
        let mut conn = db.connect();
        let many = 175_000;
        for (deep, good) in [
            (
                format!("SELECT 'a'{}", " COLLATE NOCASE".repeat(many)),
                format!("SELECT 'a'{}", " COLLATE NOCASE".repeat(900)),
            ),
            (
                format!("SELECT {}1", "- ".repeat(many)),
                format!("SELECT {}1", "- ".repeat(900)),
            ),
            (
                format!("SELECT {}1", "NOT ".repeat(many)),
                format!("SELECT {}1", "NOT ".repeat(900)),
            ),
            (
                format!("SELECT 1{}", "+1".repeat(many)),
                format!("SELECT 1{}", "+1".repeat(900)),
            ),
            (
                format!("SELECT {}1{}", "(".repeat(many), ")".repeat(many)),
                format!("SELECT {}1{}", "(".repeat(300), ")".repeat(300)),
            ),
            (
                format!("SELECT {}1{}", "(SELECT ".repeat(many), ")".repeat(many)),
                format!("SELECT {}1{}", "(SELECT ".repeat(200), ")".repeat(200)),
            ),
        ] {
            let start: String = deep.chars().take(24).collect();
            assert_eq!(
                ask(&mut conn, &deep),
                Err(ErrorCode::LimitExceeded),
                "{start}"
            );
            assert!(ask(&mut conn, &good).is_ok(), "{start}");
        }
    });
}

/// CVE-2026-119375. The WAL is sound in itself, and of a database with other pages.
#[test]
fn a_wal_with_smaller_pages() {
    let with_pages = |size: u32| {
        let mut options = Options::default();
        options.storage.page_size = size;
        let storage = MemoryStorage::default();
        let db = Database::open(storage.another(), options).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE t(a)", &[]).unwrap();
        // As a crash leaves it, with everything still in the WAL.
        let files = [Role::Database, Role::Wal].map(|role| {
            let size = storage.size(role).unwrap().unwrap();
            let mut bytes = vec![0; usize::try_from(size).unwrap()];
            storage.read(role, 0, &mut bytes).unwrap();
            bytes
        });
        assert!(files[1].len() > 512);
        files
    };
    let (small, large) = (with_pages(512), with_pages(4096));
    for (database, wal, sound) in [
        (&large[0], &large[1], true),
        (&large[0], &small[1], false),
        (&small[0], &large[1], false),
    ] {
        let storage = MemoryStorage::default();
        storage.write(Role::Database, 0, database).unwrap();
        storage.write(Role::Wal, 0, wal).unwrap();
        let opened = Database::open(storage, Options::default());
        let code = opened.err().map(|error| error.code());
        assert_eq!(code, (!sound).then_some(ErrorCode::Corrupt));
    }
}

#[derive(Debug)]
struct Hides(&'static str);

impl Policy for Hides {
    fn allows(&self, access: &Access<'_>) -> bool {
        !matches!(access.action, Action::ReadColumn { table, column }
            if table == self.0 && column == "k")
    }
}

/// CVE-2026-119377: every table of a `USING` column is asked about.
#[test]
fn a_column_of_using_that_is_hidden() {
    for hidden in ["a", "b", "c"] {
        let mut options = Options::default();
        options.policy = Arc::new(Hides(hidden));
        let db = database(options);
        let mut conn = db.connect();
        conn.execute_script("CREATE TABLE a(k, x); CREATE TABLE b(k, y); CREATE TABLE c(k, z)")
            .unwrap();
        for sql in [
            "SELECT 1 FROM a JOIN b USING (k) JOIN c USING (k)",
            "SELECT k FROM a FULL JOIN b USING (k) FULL JOIN c USING (k)",
            "SELECT x FROM a NATURAL JOIN b NATURAL JOIN c",
        ] {
            assert_eq!(
                ask(&mut conn, sql),
                Err(ErrorCode::Denied),
                "{hidden}: {sql}"
            );
        }
    }
}

/// CVE-2025-3277: the sizes of all arguments and separators together are too much.
#[test]
fn a_very_long_concat_ws() {
    let db = database(Options::default());
    let mut conn = db.connect();
    let columns = vec!["s.x"; 900].join(", ");
    let sql = format!(
        "SELECT length(concat_ws(s.x, {columns}))
        FROM (SELECT CAST(zeroblob(5000000) AS TEXT) AS x) AS s"
    );
    assert_eq!(ask(&mut conn, &sql), Err(ErrorCode::LimitExceeded));
    let fits = "SELECT length(concat_ws(', ', 'a', NULL, 'b'))";
    assert_eq!(ask(&mut conn, fits), Ok(Value::Integer(4)));
}

/// CVE-2025-7709, CVE-2026-119373, -119374 and -119378 are in extensions that are not
/// here yet. A file can still say that it has such tables.
#[test]
fn tables_of_extensions() {
    let db = database(Options::default());
    let mut conn = db.connect();
    for module in ["fts5(a)", "rtree(id, a, b)"] {
        let sql = format!("CREATE VIRTUAL TABLE v USING {module}");
        let error = conn.execute(&sql, &[]).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Unsupported, "{error}");
    }
}
