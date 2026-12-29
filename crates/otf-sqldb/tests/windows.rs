//! Window functions through a connection. What SQLite answers is compared in
//! `referee/tests/results.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use otf_sqldb::{Connection, Database, MemoryStorage, Options, Value};

type Conn<'d> = Connection<'d, MemoryStorage>;

const TABLE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT, v INT);
    INSERT INTO t VALUES (1, 'a', 3), (2, 'b', 1), (3, 'a', 2), (4, 'b', 9), (5, 'a', 2);";

fn database() -> Database<MemoryStorage> {
    let db = Database::open(MemoryStorage::default(), Options::default()).unwrap();
    db.connect().execute_script(TABLE).unwrap();
    db
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(bytes) | Value::Blob(bytes) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn
        .query(sql, &[])
        .unwrap_or_else(|error| panic!("{error}: {sql}"));
    while let Some(row) = rows.next().unwrap_or_else(|error| panic!("{error}: {sql}")) {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

fn refused(conn: &mut Conn<'_>, sql: &str, why: &str) {
    let error = match conn.query(sql, &[]) {
        Err(error) => error.to_string(),
        Ok(mut rows) => loop {
            match rows.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("accepted: {sql}"),
                Err(error) => break error.to_string(),
            }
        },
    };
    assert!(error.contains(why), "{sql}: {error}");
}

#[test]
fn each_row_sees_its_window() {
    let db = database();
    let mut conn = db.connect();
    for (sql, expected) in [
        (
            "SELECT id, row_number() OVER w, rank() OVER w, dense_rank() OVER w FROM t \
             WINDOW w AS (PARTITION BY g ORDER BY v) ORDER BY id",
            "1 3 3 2 | 2 1 1 1 | 3 1 1 1 | 4 2 2 2 | 5 2 1 1",
        ),
        (
            "SELECT id, sum(v) OVER (ORDER BY id ROWS 1 PRECEDING), lag(v, 1, 'no') OVER (ORDER BY id), \
             lead(v) OVER (ORDER BY id) FROM t",
            "1 3 no 1 | 2 4 3 2 | 3 3 1 9 | 4 11 2 2 | 5 11 9 NULL",
        ),
        (
            "SELECT id, group_concat(id) OVER (ORDER BY v RANGE BETWEEN 1 PRECEDING AND CURRENT ROW \
             EXCLUDE CURRENT ROW) FROM t ORDER BY id",
            "1 3,5 | 2 NULL | 3 2,5 | 4 NULL | 5 2,3",
        ),
        (
            "SELECT g, sum(v), rank() OVER (ORDER BY sum(v)) FROM t GROUP BY g",
            "a 7 1 | b 10 2",
        ),
        ("SELECT count(*) OVER () FROM t WHERE 0", ""),
    ] {
        assert_eq!(rows(&mut conn, sql), expected, "{sql}");
    }
}

#[test]
fn a_statement_that_writes_can_use_them() {
    let db = database();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE n(id INTEGER PRIMARY KEY, n INT);
         INSERT INTO n SELECT id, row_number() OVER (PARTITION BY g ORDER BY v, id) FROM t;
         UPDATE t SET v = (SELECT total FROM (SELECT id, sum(v) OVER (PARTITION BY g) AS total
             FROM t) AS s WHERE s.id = t.id) WHERE id < 3;
         DELETE FROM t WHERE id IN (SELECT id FROM (SELECT id, row_number() OVER (ORDER BY id
             DESC) AS r FROM t) WHERE r = 1);
         CREATE VIEW best AS SELECT id, first_value(id) OVER (PARTITION BY g ORDER BY v DESC)
             AS first FROM t;",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT n FROM n"), "3 | 1 | 1 | 2 | 2");
    // Row 1 is changed before row 2 is looked at, but they share no partition.
    assert_eq!(
        rows(&mut conn, "SELECT id, v FROM t"),
        "1 7 | 2 10 | 3 2 | 4 9"
    );
    assert_eq!(
        rows(&mut conn, "SELECT * FROM best ORDER BY id"),
        "1 1 | 2 2 | 3 1 | 4 2"
    );
}

#[test]
fn a_wrong_window_is_an_error() {
    let db = database();
    let mut conn = db.connect();
    for (sql, why) in [
        (
            "SELECT sum(v) OVER (ROWS -1 PRECEDING) FROM t",
            "frame starting offset must be a non-negative integer",
        ),
        (
            "SELECT sum(v) OVER (ORDER BY v RANGE BETWEEN 0 PRECEDING AND 'x' FOLLOWING) FROM t",
            "frame ending offset must be a non-negative number",
        ),
        (
            "SELECT sum(v) OVER (ROWS id PRECEDING) FROM t WHERE 0",
            "no such column: id",
        ),
        (
            "SELECT sum(v) OVER (ROWS BETWEEN CURRENT ROW AND (SELECT 1) FOLLOWING) FROM t",
            "the distance of a frame must be constant",
        ),
        (
            "SELECT nth_value(v, 0) OVER () FROM t",
            "second argument to nth_value must be a positive integer",
        ),
        // SQLite looks at the place only if something is left of the frame.
        (
            "SELECT nth_value(v, 0) OVER (ROWS CURRENT ROW EXCLUDE CURRENT ROW) FROM t",
            "second argument to nth_value must be a positive integer",
        ),
        (
            "SELECT ntile(0) OVER () FROM t",
            "argument of ntile must be a positive integer",
        ),
        (
            "SELECT id FROM t WHERE row_number() OVER () = 1",
            "row_number",
        ),
        ("SELECT sum(sum(v) OVER ()) OVER () FROM t", "sum"),
        ("SELECT sum(v) OVER nosuch FROM t", "nosuch"),
        ("SELECT abs(v) OVER () FROM t", "abs"),
        ("SELECT row_number() FROM t", "row_number"),
    ] {
        refused(&mut conn, sql, why);
    }
}

/// SQLite 3.55.0 loses the first row of the first frame here.
#[test]
fn a_filter_does_not_move_the_frame() {
    let db = database();
    let sql = "SELECT group_concat(id) FILTER (WHERE id > 1) OVER (ORDER BY id \
               ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) FROM t";
    let expected = "2,3,4,5 | 3,4,5 | 4,5 | 5 | NULL";
    assert_eq!(rows(&mut db.connect(), sql), expected);
}

#[test]
fn json_stays_json() {
    let db = database();
    let sql = "SELECT json_array(json_group_array(id) OVER (ORDER BY id ROWS 1 PRECEDING)), \
               json_array(json_group_array(id) OVER (PARTITION BY g)) FROM t WHERE id < 3";
    assert_eq!(rows(&mut db.connect(), sql), "[[1]] [[1]] | [[1,2]] [[2]]");
}

/// SQLite takes the infinity out of the sum again, and has `NULL` from then on.
#[test]
fn an_infinity_leaves_the_frame() {
    let db = database();
    let sql = "SELECT sum(x) OVER (ORDER BY i ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) \
               FROM (SELECT 1 AS i, -9e999 AS x UNION ALL VALUES (2, 2.0), (3, 3.0))";
    assert_eq!(rows(&mut db.connect(), sql), "-inf | 5.0 | 3.0");
}
