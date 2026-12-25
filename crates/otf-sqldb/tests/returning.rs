//! `RETURNING`: what was written, as a statement gives it back.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, MemoryStorage, Mode, Options, Policy, Value,
    params,
};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn database(options: Options) -> Db {
    Database::open(MemoryStorage::default(), options).unwrap()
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

/// The rows of a statement, as `a b | c d`.
fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

fn code(conn: &mut Conn<'_>, sql: &str) -> ErrorCode {
    conn.query(sql, &[]).map(|_| ()).unwrap_err().code()
}

const TABLE: &str =
    "CREATE TABLE t(id INTEGER PRIMARY KEY, a REAL, b TEXT DEFAULT 'none', c UNIQUE)";

#[test]
fn each_statement_gives_what_it_wrote() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    let insert = "INSERT INTO t(a, c) VALUES (1, 'x'), ('2', 'y') RETURNING *, rowid, typeof(a)";
    assert_eq!(
        rows(&mut conn, insert),
        "1 1.0 none x 1 real | 2 2.0 none y 2 real"
    );
    assert_eq!((conn.changes(), conn.last_insert_rowid()), (2, 2));
    let update = "UPDATE t SET id = id + 10, a = -a RETURNING id, t.a, oid, c";
    assert_eq!(rows(&mut conn, update), "11 -1.0 11 x | 12 -2.0 12 y");
    assert_eq!(
        rows(&mut conn, "UPDATE t SET a = 0 WHERE 0 RETURNING *"),
        ""
    );
    // The row as it was, also without a condition.
    assert_eq!(
        rows(&mut conn, "DELETE FROM t WHERE id = 11 RETURNING c, id"),
        "x 11"
    );
    assert_eq!(
        rows(&mut conn, "DELETE FROM t RETURNING *"),
        "12 -2.0 none y"
    );
    assert_eq!(conn.changes(), 1);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "0");
}

#[test]
fn names_and_parameters() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    let sql = "INSERT INTO t(a, c) VALUES (?1, ?2) RETURNING a + ?1 AS twice, C, ?3";
    let mut rows = conn.query(sql, &params![1.5, "x", "y"]).unwrap();
    let names: Vec<_> = rows.names().iter().map(|name| &**name).collect();
    assert_eq!(names, ["twice", "c", "?3"]);
    let row = rows.next().unwrap().unwrap();
    assert_eq!(row.get::<f64>(0).unwrap(), 3.0);
    assert_eq!(row.get::<&str>(2).unwrap(), "y");
    assert!(rows.next().unwrap().is_none());
    assert!(rows.next().unwrap().is_none());
}

#[test]
fn tables_without_row_numbers() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(
        "CREATE TABLE k(a, b REAL, c, PRIMARY KEY (c, a)) WITHOUT ROWID",
        &[],
    )
    .unwrap();
    let insert = "INSERT INTO k VALUES (1, 1, 1), (2, 2, 1) RETURNING c, b, a";
    assert_eq!(rows(&mut conn, insert), "1 1.0 1 | 1 2.0 2");
    let update = "UPDATE k SET a = a + 5, b = c RETURNING *";
    assert_eq!(rows(&mut conn, update), "6 1.0 1 | 7 1.0 1");
    assert_eq!(
        rows(&mut conn, "DELETE FROM k WHERE a = 7 RETURNING b, a"),
        "1.0 7"
    );
    assert_eq!(
        code(&mut conn, "DELETE FROM k RETURNING rowid"),
        ErrorCode::NoSuch
    );
}

#[test]
fn a_row_that_was_not_written_is_not_given() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    rows(&mut conn, "INSERT INTO t(c) VALUES (1), (2) RETURNING 1");
    let ignore = "INSERT OR IGNORE INTO t(c) VALUES (1), (3), (3) RETURNING id, c";
    assert_eq!(rows(&mut conn, ignore), "3 3");
    // One that was replaced is not shown either.
    let replace = "REPLACE INTO t(c) VALUES (1) RETURNING id, c, (SELECT count(*) FROM t)";
    assert_eq!(rows(&mut conn, replace), "4 1 3");
    assert_eq!(
        rows(&mut conn, "UPDATE OR IGNORE t SET c = 9 RETURNING id"),
        "2"
    );
}

/// A query that reads the table sees it as it is after each row.
#[test]
fn the_table_is_seen_as_it_is_then() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(TABLE).unwrap();
    conn.execute_script("CREATE VIEW n AS SELECT count(*) AS n FROM t")
        .unwrap();
    for (query, seen) in [
        ("(SELECT count(*) FROM t)", ["1 | 2 | 3", "2 | 1 | 0"]),
        ("(SELECT n FROM n)", ["1 | 2 | 3", "2 | 1 | 0"]),
        (
            "(SELECT x FROM (SELECT (SELECT n FROM n) AS x))",
            ["1 | 2 | 3", "2 | 1 | 0"],
        ),
        (
            "(WITH w AS (SELECT count(*) AS n FROM t) SELECT n FROM w)",
            ["1 | 2 | 3", "2 | 1 | 0"],
        ),
        (
            "(SELECT 7 UNION SELECT count(*) + 9 FROM t ORDER BY 1 DESC)",
            ["10 | 11 | 12", "11 | 10 | 9"],
        ),
        ("(3 IN (SELECT id FROM t))", ["0 | 0 | 1", "1 | 1 | 0"]),
        (
            "(3 IN (SELECT rowid FROM t AS other))",
            ["0 | 0 | 1", "1 | 1 | 0"],
        ),
        ("(1 IN n)", ["1 | 0 | 0", "0 | 1 | 0"]),
        (
            "EXISTS (SELECT 1 FROM t WHERE id = 3)",
            ["0 | 0 | 1", "1 | 1 | 0"],
        ),
    ] {
        let insert = format!("INSERT INTO t(c) VALUES (1), (2), (3) RETURNING {query}");
        assert_eq!(rows(&mut conn, &insert), seen[0], "{query}");
        let delete = format!("DELETE FROM t RETURNING {query}");
        assert_eq!(rows(&mut conn, &delete), seen[1], "{query}");
    }
    // Several rows of `VALUES` in a compound query, which are a query of their own.
    let values = "INSERT INTO t(c) VALUES (1), (2) RETURNING \
                  (SELECT max(x) FROM (SELECT 0 AS x UNION ALL VALUES ((SELECT count(*) + 9 FROM t)), (5)))";
    assert_eq!(rows(&mut conn, values), "10 | 11");
    // The table itself after `IN`.
    conn.execute_script("DELETE FROM t; CREATE TABLE s(a)")
        .unwrap();
    let listed = "INSERT INTO s VALUES (1), (2), (3) RETURNING 2 IN s";
    assert_eq!(rows(&mut conn, listed), "0 | 1 | 1");
    assert_eq!(
        rows(&mut conn, "DELETE FROM s RETURNING 2 IN s, rowid"),
        "1 1 | 0 2 | 0 3"
    );
    // What the statement itself reads is as it was before.
    conn.execute_script("INSERT INTO t(id, c) VALUES (1, 10), (2, 20)")
        .unwrap();
    let update = "UPDATE t SET c = c + (SELECT sum(c) FROM t) RETURNING c, (SELECT sum(c) FROM t)";
    assert_eq!(rows(&mut conn, update), "40 60 | 50 90");
}

/// Finding the rows does not depend on what is shown of them.
#[test]
fn reading_the_table_does_not_change_which_rows_are_written() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(TABLE).unwrap();
    conn.execute_script("INSERT INTO t(id, c) VALUES (1, 1), (2, 2), (3, 3)")
        .unwrap();
    let update = "UPDATE t SET c = c + 10 WHERE c > 0 RETURNING id, c, (SELECT max(c) FROM t)";
    assert_eq!(rows(&mut conn, update), "1 11 11 | 2 12 12 | 3 13 13");
    let from = "UPDATE t SET b = o.k FROM (SELECT id + 5 AS k, c FROM t) AS o WHERE o.c = t.c \
                RETURNING b, id";
    assert_eq!(rows(&mut conn, from), "6 1 | 7 2 | 8 3");
}

/// Nor what is written. The first row replaces the second one, which then is changed
/// as it has become.
#[test]
fn reading_the_table_does_not_change_what_is_written() {
    for shown in ["b", "b + 0 * (SELECT count(*) FROM r)"] {
        let db = database(Options::default());
        let mut conn = db.connect();
        conn.execute_script(
            "CREATE TABLE r(id INTEGER PRIMARY KEY, a, b);
             INSERT INTO r VALUES (1, 25, 1), (3, 10, 1);",
        )
        .unwrap();
        let update = format!("UPDATE OR REPLACE r SET b = -a, id = 3 RETURNING {shown}");
        assert_eq!(rows(&mut conn, &update), "-25 | -25", "{shown}");
        assert_eq!(rows(&mut conn, "SELECT * FROM r"), "3 25 -25");
    }
}

#[test]
fn foreign_keys_act_before_a_row_is_shown() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(p REFERENCES p ON DELETE CASCADE, q REFERENCES p);
         INSERT INTO p VALUES (1), (2);
         INSERT INTO c VALUES (1, NULL), (1, NULL), (2, NULL);",
    )
    .unwrap();
    let delete = "DELETE FROM p WHERE id = 1 RETURNING id, (SELECT count(*) FROM c)";
    assert_eq!(rows(&mut conn, delete), "1 1");
    conn.execute_script(
        "CREATE TABLE u(id INTEGER PRIMARY KEY, up REFERENCES u ON UPDATE CASCADE);
         INSERT INTO u VALUES (1, NULL), (5, 1);",
    )
    .unwrap();
    let update = "UPDATE u SET id = 2 WHERE id = 1 RETURNING id, (SELECT max(up) FROM u)";
    assert_eq!(rows(&mut conn, update), "2 2");
    // A broken key is an error before any row is given.
    let insert = "INSERT INTO c(q) VALUES (2), (3) RETURNING q";
    assert_eq!(code(&mut conn, insert), ErrorCode::ForeignKeyViolation);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "1");
}

/// All is written and committed when the first row is there.
#[test]
fn nothing_depends_on_reading_the_rows() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    let rows_left = conn
        .query("INSERT INTO t(c) VALUES (1), (2) RETURNING id", &[])
        .unwrap();
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "2");
    drop(rows_left);

    let mut tx = conn.begin(Mode::Write).unwrap();
    let mut given = tx.query("DELETE FROM t RETURNING id", &[]).unwrap();
    assert!(given.next().unwrap().is_some());
    drop(given);
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "2");
    drop(tx);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "2");
    // It begins to write as other statements do.
    conn.execute_script("BEGIN").unwrap();
    assert_eq!(
        rows(&mut conn, "DELETE FROM t WHERE id = 1 RETURNING c"),
        "1"
    );
    conn.execute_script("COMMIT").unwrap();
    assert_eq!(rows(&mut conn, "SELECT id FROM t"), "2");
}

#[test]
fn a_failed_statement_leaves_nothing() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    conn.execute("INSERT INTO t(c) VALUES (5)", &[]).unwrap();
    let insert = "INSERT INTO t(c) VALUES (6), (5) RETURNING id";
    assert_eq!(code(&mut conn, insert), ErrorCode::UniqueViolation);
    // Also when only what is shown is wrong.
    let shown = "UPDATE t SET c = 7 RETURNING abs(-9223372036854775807 - id)";
    assert!(conn.query(shown, &[]).is_err());
    assert_eq!(rows(&mut conn, "SELECT id, c FROM t"), "1 5");
    let named = "INSERT INTO t(c) VALUES (6) RETURNING nosuch";
    assert_eq!(code(&mut conn, named), ErrorCode::NoSuch);
}

#[test]
fn how_it_is_asked() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    // `execute` would lose the rows.
    let sql = "INSERT INTO t(c) VALUES (1) RETURNING id";
    let error = conn.execute(sql, &[]).unwrap_err().to_string();
    assert!(error.contains("query()"), "{error}");
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "0");
    // A script has nowhere to give them.
    conn.execute_script(
        "INSERT INTO t(c) VALUES (1) RETURNING id; DELETE FROM t WHERE 0 RETURNING 1",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "1");
}

#[test]
fn the_rows_count_as_memory() {
    let mut options = Options::default();
    options.running.memory = 200_000;
    let db = database(options);
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    let insert = |shown: &str| {
        format!(
            "WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i + 1 FROM n LIMIT 1000) \
             INSERT INTO t(c) SELECT i FROM n RETURNING {shown}"
        )
    };
    let large = insert("hex(zeroblob(1000))");
    assert_eq!(code(&mut conn, &large), ErrorCode::LimitExceeded);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "0");
    assert!(rows(&mut conn, &insert("1")).starts_with("1 | 1"));
}

/// Lets nobody read the column `b`.
struct NoReading;

impl Policy for NoReading {
    fn allows(&self, access: &Access<'_>) -> bool {
        !matches!(access.action, Action::ReadColumn { column: "b", .. })
    }
}

#[test]
fn a_policy_is_asked_about_what_is_shown() {
    let mut options = Options::default();
    options.policy = Arc::new(NoReading);
    let db = database(options);
    let mut conn = db.connect();
    conn.execute(TABLE, &[]).unwrap();
    for shown in ["b", "*", "(SELECT max(b) FROM t)"] {
        let insert = format!("INSERT INTO t(b) VALUES ('x') RETURNING {shown}");
        assert_eq!(code(&mut conn, &insert), ErrorCode::Denied, "{shown}");
    }
    assert_eq!(
        rows(&mut conn, "INSERT INTO t(b) VALUES ('x') RETURNING id"),
        "1"
    );
}

/// What `RETURNING` shows is one row and no group. So an aggregate of its columns is one
/// of the query it stands in, and counts that query's rows.
#[test]
fn an_aggregate_of_the_row_is_of_the_query_it_stands_in() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p(a, b); CREATE TABLE g(a, f); INSERT INTO g VALUES (1, 1), (2, 2), (3, NULL)",
    )
    .unwrap();
    let insert =
        "INSERT INTO p VALUES (1, 7), (2, NULL), (3, 9) RETURNING (SELECT count(b) FROM g)";
    assert_eq!(rows(&mut conn, insert), "3 | 0 | 3");
    for (what, expected) in [
        (
            "(SELECT max(b) FROM g), (SELECT sum(b) FROM g)",
            "7 21 | NULL NULL | 9 27",
        ),
        (
            "(SELECT count(b) FROM g WHERE 0), (SELECT count(b))",
            "0 1 | 0 0 | 0 1",
        ),
        ("(SELECT count(DISTINCT b) FROM g)", "1 | 0 | 1"),
        ("(SELECT (SELECT count(b)) FROM g)", "1 | 0 | 1"),
        ("(SELECT (SELECT count(b) FROM g) FROM g)", "3 | 0 | 3"),
        ("(SELECT count(b + f) FROM g)", "2 | 0 | 2"),
    ] {
        let sql = format!("UPDATE p SET a = a RETURNING {what}");
        assert_eq!(rows(&mut conn, &sql), expected, "{what}");
    }
    for what in [
        "count(b)",
        "(SELECT f FROM g WHERE count(b) > 0)",
        "(SELECT f FROM g ORDER BY count(b))",
    ] {
        let sql = format!("UPDATE p SET a = a RETURNING {what}");
        assert_eq!(code(&mut conn, &sql), ErrorCode::Invalid, "{what}");
    }
}
