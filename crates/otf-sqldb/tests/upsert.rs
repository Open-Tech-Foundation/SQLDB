//! `ON CONFLICT … DO`: what happens in place of an insert.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, MemoryStorage, Options, Policy, Value,
};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn database(options: Options) -> Db {
    Database::open(MemoryStorage::default(), options).unwrap()
}

fn run(conn: &mut Conn<'_>, sql: &str) {
    conn.execute_script(sql).unwrap();
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Blob(bytes) => format!("{bytes:02x?}"),
    }
}

fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

fn code(conn: &mut Conn<'_>, sql: &str) -> ErrorCode {
    conn.execute(sql, &[]).map(|_| ()).unwrap_err().code()
}

const STATE: &str = "CREATE TABLE s(key TEXT PRIMARY KEY, value, n INT DEFAULT 1) WITHOUT ROWID;";

#[test]
fn a_row_is_inserted_or_changed() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(&mut conn, STATE);
    let put = "INSERT INTO s(key, value) VALUES (?, ?) \
               ON CONFLICT(key) DO UPDATE SET value = excluded.value, n = n + 1";
    for (key, value) in [("a", 1), ("b", 2), ("a", 3), ("a", 4)] {
        let changed = conn
            .execute(put, &[Value::from(key), Value::from(value)])
            .unwrap();
        assert_eq!(changed, 1);
    }
    assert_eq!(rows(&mut conn, "SELECT * FROM s"), "a 4 3 | b 2 1");
}

#[test]
fn the_first_clause_that_fits_decides() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, b UNIQUE, n);
         INSERT INTO t VALUES (1, 1, 1, ''), (2, 2, 2, ''), (3, 3, 3, '');",
    );
    // Every one of the three rows is in the way of this one.
    let insert = |on: &str| format!("INSERT INTO t VALUES (1, 2, 3, 'new') {on}");
    for (on, want) in [
        (
            "ON CONFLICT(b) DO UPDATE SET n = 'b' ON CONFLICT(a) DO UPDATE SET n = 'a'",
            "3 b",
        ),
        (
            "ON CONFLICT(a) DO UPDATE SET n = 'a' ON CONFLICT(id) DO UPDATE SET n = 'i'",
            "2 a",
        ),
        (
            "ON CONFLICT(id) DO UPDATE SET n = 'i' ON CONFLICT(a) DO UPDATE SET n = 'a'",
            "1 i",
        ),
        (
            "ON CONFLICT(a) DO NOTHING ON CONFLICT DO UPDATE SET n = 'x'",
            "",
        ),
        ("ON CONFLICT DO UPDATE SET n = 'x'", "1 x"),
        (
            "ON CONFLICT(a) DO UPDATE SET n = 'one' ON CONFLICT(a) DO UPDATE SET n = 'two'",
            "2 one",
        ),
    ] {
        run(&mut conn, "UPDATE t SET n = ''");
        run(&mut conn, &insert(on));
        assert_eq!(
            rows(&mut conn, "SELECT id, n FROM t WHERE n <> ''"),
            want,
            "{on}"
        );
    }
    // One that is not named still fails.
    let other = "INSERT INTO t VALUES (9, 2, 9, 0) ON CONFLICT(b) DO NOTHING";
    assert_eq!(code(&mut conn, other), ErrorCode::UniqueViolation);
}

#[test]
fn the_condition_can_leave_the_row() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(&mut conn, STATE);
    run(&mut conn, "INSERT INTO s VALUES ('a', 5, 1)");
    let put = |value: &str| {
        format!(
            "INSERT INTO s VALUES ('a', {value}, 1) ON CONFLICT(key) \
             DO UPDATE SET value = excluded.value WHERE excluded.value > s.value"
        )
    };
    assert_eq!(conn.execute(&put("4"), &[]).unwrap(), 0);
    assert_eq!(conn.execute(&put("NULL"), &[]).unwrap(), 0);
    assert_eq!(conn.execute(&put("6"), &[]).unwrap(), 1);
    assert_eq!(rows(&mut conn, "SELECT value FROM s"), "6");
}

#[test]
fn a_failed_update_leaves_nothing_behind() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a UNIQUE, b UNIQUE ON CONFLICT REPLACE);
         INSERT INTO t VALUES (1, 1), (2, 2);",
    );
    // The update never replaces, whatever the table or the statement says.
    for or in ["", " OR REPLACE", " OR IGNORE", " OR FAIL"] {
        let sql =
            format!("INSERT{or} INTO t VALUES (7, 7), (1, 9) ON CONFLICT(a) DO UPDATE SET b = 2");
        assert_eq!(code(&mut conn, &sql), ErrorCode::UniqueViolation, "{or}");
        assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 1 | 2 2", "{or}");
    }
}

#[test]
fn a_query_sees_what_the_rows_before_changed() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a UNIQUE, n); INSERT INTO t VALUES (1, 0)",
    );
    run(
        &mut conn,
        "INSERT INTO t VALUES (1, 0), (1, 0), (1, 0) \
         ON CONFLICT DO UPDATE SET n = (SELECT max(n) FROM t) + 1",
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 3");
}

#[test]
fn returning_shows_the_row_as_changed() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(&mut conn, STATE);
    let put = "INSERT INTO s(key, value) VALUES ('a', 1), ('a', 2), ('b', 3) \
               ON CONFLICT DO UPDATE SET value = value + excluded.value RETURNING key, value";
    assert_eq!(rows(&mut conn, put), "a 1 | a 3 | b 3");
    let skip = "INSERT INTO s(key) VALUES ('a') ON CONFLICT DO NOTHING RETURNING key";
    assert_eq!(rows(&mut conn, skip), "");
}

#[test]
fn foreign_keys_follow_an_upsert() {
    let mut options = Options::default();
    options.foreign_keys = true;
    let db = database(options);
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE p(id INTEGER PRIMARY KEY, a UNIQUE);
         CREATE TABLE c(a REFERENCES p(a) ON UPDATE CASCADE);
         CREATE TABLE d(k UNIQUE, a REFERENCES p(a));
         INSERT INTO p VALUES (1, 'x'); INSERT INTO c VALUES ('x');
         INSERT INTO p VALUES (1, 'y') ON CONFLICT(id) DO UPDATE SET a = excluded.a;
         INSERT INTO d VALUES (1, 'y');",
    );
    assert_eq!(rows(&mut conn, "SELECT a FROM c"), "y");
    let orphan = "INSERT INTO d VALUES (1, 'y') ON CONFLICT(k) DO UPDATE SET a = 'none'";
    assert_eq!(code(&mut conn, orphan), ErrorCode::ForeignKeyViolation);
}

#[test]
fn only_the_triggers_of_the_update_that_runs_are_set_off() {
    let db = database(Options::default());
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a UNIQUE, b UNIQUE, n, m); CREATE TABLE log(x);
         CREATE TRIGGER bi BEFORE INSERT ON t BEGIN INSERT INTO log VALUES ('bi'); END;
         CREATE TRIGGER ai AFTER INSERT ON t BEGIN INSERT INTO log VALUES ('ai'); END;
         CREATE TRIGGER un AFTER UPDATE OF n ON t BEGIN INSERT INTO log VALUES ('n'); END;
         CREATE TRIGGER um AFTER UPDATE OF m ON t BEGIN INSERT INTO log VALUES ('m'); END;
         INSERT INTO t VALUES (1, 1, 0, 0); DELETE FROM log;",
    );
    let on = "ON CONFLICT(a) DO UPDATE SET n = 1 ON CONFLICT(b) DO UPDATE SET m = 1";
    run(
        &mut conn,
        &format!("INSERT INTO t VALUES (1, 2, 0, 0) {on}"),
    );
    assert_eq!(rows(&mut conn, "SELECT x FROM log"), "bi | n");
    run(&mut conn, "DELETE FROM log");
    run(
        &mut conn,
        &format!("INSERT INTO t VALUES (2, 1, 0, 0) {on}"),
    );
    assert_eq!(rows(&mut conn, "SELECT x FROM log"), "bi | m");
}

/// Lets nobody change the column `n`.
struct NoChange;

impl Policy for NoChange {
    fn allows(&self, access: &Access<'_>) -> bool {
        !matches!(access.action, Action::Update { column: "n", .. })
    }
}

#[test]
fn a_policy_is_asked_about_the_update() {
    let mut options = Options::default();
    options.policy = Arc::new(NoChange);
    let db = database(options);
    let mut conn = db.connect();
    run(&mut conn, STATE);
    let put =
        |set: &str| format!("INSERT INTO s(key) VALUES ('a') ON CONFLICT DO UPDATE SET {set}");
    assert_eq!(code(&mut conn, &put("n = 1")), ErrorCode::Denied);
    run(&mut conn, &put("value = 1"));
}

#[test]
fn what_its_triggers_add_is_not_inserted_too() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    // On many pages, so that what is added could be read later.
    run(
        conn,
        "CREATE TABLE t(a PRIMARY KEY, n DEFAULT 0);
         CREATE TABLE source(a);
         INSERT INTO t(a) WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
             SELECT i FROM n;
         INSERT INTO source SELECT a FROM t;
         CREATE TRIGGER more AFTER UPDATE ON t BEGIN
             INSERT INTO source VALUES (new.a + 10000);
         END;
         INSERT INTO t(a) SELECT a FROM source WHERE 1
             ON CONFLICT(a) DO UPDATE SET n = n + 1;",
    );
    assert_eq!(rows(conn, "SELECT count(*), sum(n) FROM t"), "3000 3000");
    assert_eq!(rows(conn, "SELECT count(*) FROM source"), "6000");
}

#[test]
fn a_clause_for_all_goes_before_the_replacement_of_a_key() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    run(
        conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY ON CONFLICT REPLACE, a UNIQUE, n);
         INSERT INTO t VALUES (1, 'a', 0), (2, 'b', 0);
         INSERT INTO t VALUES (1, 'b', 9) ON CONFLICT DO UPDATE SET n = excluded.n;",
    );
    assert_eq!(rows(conn, "SELECT * FROM t"), "1 a 9 | 2 b 0");
}

#[test]
fn a_conflict_that_a_replaced_row_brings_is_an_error() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    run(
        conn,
        "PRAGMA recursive_triggers = ON;
         CREATE TABLE t(a UNIQUE, b UNIQUE, n);
         INSERT INTO t VALUES (1, 1, 0);
         CREATE TRIGGER again AFTER DELETE ON t BEGIN INSERT INTO t VALUES (5, 100, 0); END;",
    );
    let sql = "INSERT OR REPLACE INTO t VALUES (5, 1, 9) ON CONFLICT(a) DO UPDATE SET n = 1";
    assert_eq!(code(conn, sql), ErrorCode::UniqueViolation);
    assert_eq!(rows(conn, "SELECT * FROM t"), "1 1 0");
}
