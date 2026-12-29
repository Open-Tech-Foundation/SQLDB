//! Writing to views, which their `INSTEAD OF` triggers do. What is expected is what
//! SQLite 3.55.0 does, unless a comment says otherwise.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use otf_sqldb::{Connection, Database, MemoryStorage, Options, Value};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

const VIEW: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT);
    INSERT INTO t VALUES (1, 'x', 1), (2, 'y', 2), (3, 'z', 3);
    CREATE TABLE log(what);
    CREATE VIEW v AS SELECT id, a, b, b * 2 AS c FROM t;";

const TRIGGERS: &str = "CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN
      INSERT INTO log VALUES (quote(new.id) || typeof(new.a) || quote(new.b) || quote(new.c));
      INSERT INTO t(a, b) VALUES (new.a, new.b); END;
    CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN
      INSERT INTO log VALUES (old.id || ':' || old.c || '>' || new.b || ',' || new.c);
      UPDATE t SET a = new.a, b = new.b WHERE id = old.id; END;
    CREATE TRIGGER vo INSTEAD OF UPDATE OF C ON v BEGIN INSERT INTO log VALUES ('of c'); END;
    CREATE TRIGGER vd INSTEAD OF DELETE ON v WHEN old.id <> 3 BEGIN
      INSERT INTO log VALUES ('-' || old.id); DELETE FROM t WHERE id = old.id; END;";

fn database(scripts: &[&str]) -> Db {
    let db = Database::open(MemoryStorage::default(), Options::default()).unwrap();
    for script in scripts {
        run(&mut db.connect(), script);
    }
    db
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(bytes) => format!("'{}'", String::from_utf8_lossy(bytes)),
        Value::Blob(bytes) => format!("{bytes:02x?}"),
    }
}

fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn
        .query(sql, &[])
        .unwrap_or_else(|error| panic!("{error}: {sql}"));
    while let Some(row) = rows.next().unwrap() {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

fn run(conn: &mut Conn<'_>, sql: &str) {
    if let Err(error) = conn.execute_script(sql) {
        panic!("{error}: {sql}");
    }
}

fn refused(conn: &mut Conn<'_>, sql: &str, why: &str) {
    let error = conn.execute_script(sql).unwrap_err().to_string();
    assert!(error.contains(why), "{sql}: {error}");
}

#[test]
fn an_insert_gives_its_rows_to_the_trigger() {
    let db = database(&[VIEW, TRIGGERS]);
    let mut conn = db.connect();
    // Nothing counts as changed but what the trigger does.
    assert_eq!(
        conn.execute("INSERT INTO v(b, a) VALUES ('7', 5)", &[])
            .unwrap(),
        0
    );
    run(&mut conn, "INSERT INTO v DEFAULT VALUES");
    let sql = "INSERT INTO v VALUES (9, 5, '7', 1), (1, 'q', 3, 4) RETURNING *, id + 1";
    assert_eq!(rows(&mut conn, sql), "9 5 '7' 1 10 | 1 'q' 3 4 2");
    run(&mut conn, "INSERT INTO v(a) SELECT a FROM v WHERE id < 3");
    assert_eq!(
        rows(&mut conn, "SELECT what FROM log"),
        "'NULLinteger'7'NULL' | 'NULLnullNULLNULL' | '9integer'7'1' | '1text34' | \
         'NULLtextNULLNULL' | 'NULLtextNULLNULL'"
    );
    assert_eq!(
        rows(&mut conn, "SELECT * FROM t WHERE id > 3"),
        "4 '5' 7 | 5 NULL NULL | 6 '5' 7 | 7 'q' 3 | 8 'x' NULL | 9 'y' NULL"
    );
}

#[test]
fn an_update_gives_the_old_row_and_the_new_one() {
    let db = database(&[VIEW, TRIGGERS]);
    let mut conn = db.connect();
    let sql = "UPDATE v SET b = b + 10 WHERE c > 2 RETURNING *";
    assert_eq!(rows(&mut conn, sql), "2 'y' 12 4 | 3 'z' 13 6");
    run(
        &mut conn,
        "UPDATE v AS w SET (c, a) = (0, 'n') WHERE w.id = 1",
    );
    assert_eq!(
        rows(&mut conn, "SELECT what FROM log"),
        "'2:4>12,4' | '3:6>13,6' | 'of c' | '1:2>1,0'"
    );
    assert_eq!(
        rows(&mut conn, "SELECT * FROM t"),
        "1 'n' 1 | 2 'y' 12 | 3 'z' 13"
    );
}

#[test]
fn an_update_can_take_values_from_elsewhere() {
    let db = database(&[VIEW, TRIGGERS]);
    let mut conn = db.connect();
    // Each row that fits counts, as a view has nothing to tell its rows apart.
    run(
        &mut conn,
        "UPDATE v SET b = s.x
         FROM (SELECT 1 AS k, 50 AS x UNION ALL SELECT 1, 60 UNION ALL SELECT 2, 70) AS s
         WHERE s.k = v.id",
    );
    let sql = "SELECT what FROM log ORDER BY what";
    assert_eq!(rows(&mut conn, sql), "'1:2>50,2' | '1:2>60,2' | '2:4>70,4'");
    assert_eq!(rows(&mut conn, "SELECT b FROM t WHERE id > 1"), "70 | 3");
}

#[test]
fn a_delete_gives_the_row_that_was() {
    let db = database(&[VIEW, TRIGGERS]);
    let mut conn = db.connect();
    // Those that the trigger passes over are shown too.
    let sql = "DELETE FROM v WHERE b > 1 RETURNING id, c";
    assert_eq!(rows(&mut conn, sql), "2 4 | 3 6");
    assert_eq!(rows(&mut conn, "SELECT id FROM t"), "1 | 3");
    run(&mut conn, "DELETE FROM v");
    assert_eq!(rows(&mut conn, "SELECT id FROM t"), "3");
}

#[test]
fn all_rows_are_found_before_the_first_trigger_runs() {
    let db = database(&[
        VIEW,
        "CREATE TRIGGER d INSTEAD OF DELETE ON v BEGIN
           DELETE FROM t; INSERT INTO log VALUES (old.id); END;
         CREATE TRIGGER u INSTEAD OF UPDATE ON v BEGIN
           UPDATE t SET b = new.b; INSERT INTO log VALUES (new.b); END;",
    ]);
    let mut conn = db.connect();
    run(
        &mut conn,
        "UPDATE v SET b = b + (SELECT max(b) FROM t WHERE t.id <= v.id)",
    );
    run(&mut conn, "DELETE FROM v");
    assert_eq!(
        rows(&mut conn, "SELECT * FROM log"),
        "2 | 4 | 6 | 1 | 2 | 3"
    );
}

#[test]
fn a_view_of_groups_and_a_view_of_views() {
    let db = database(&[
        VIEW,
        TRIGGERS,
        "INSERT INTO t VALUES (4, 'x', 9);
         CREATE VIEW w AS SELECT a, count(*) AS n FROM v GROUP BY a;
         CREATE TRIGGER wd INSTEAD OF DELETE ON w BEGIN DELETE FROM v WHERE a = old.a; END;",
    ]);
    let mut conn = db.connect();
    run(&mut conn, "DELETE FROM w WHERE n = 2");
    assert_eq!(rows(&mut conn, "SELECT id FROM t"), "2 | 3");
}

#[test]
fn a_trigger_can_let_a_row_alone_or_stop_all() {
    let db = database(&[
        VIEW,
        "CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN
           SELECT RAISE(IGNORE) WHERE new.a = 'no';
           SELECT RAISE(ABORT, 'never') WHERE new.a = 'stop';
           INSERT INTO t(a) VALUES (new.a); END;",
    ]);
    let mut conn = db.connect();
    let sql = "INSERT INTO v(a) VALUES ('yes'), ('no'), ('so') RETURNING a";
    assert_eq!(rows(&mut conn, sql), "'yes' | 'so'");
    refused(
        &mut conn,
        "INSERT INTO v(a) VALUES ('w'), ('stop')",
        "never",
    );
    let sql = "SELECT a FROM t WHERE id > 3";
    assert_eq!(rows(&mut conn, sql), "'yes' | 'so'");
}

#[test]
fn a_column_for_reals_shows_whole_numbers_as_reals() {
    let db = database(&["CREATE TABLE t(a REAL, b TEXT);
         INSERT INTO t VALUES (1, 'x');
         CREATE TABLE log(what);
         CREATE VIEW v AS SELECT a, b FROM t;
         CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN INSERT INTO log VALUES (new.a); END;
         CREATE TRIGGER u INSTEAD OF UPDATE ON v BEGIN
           INSERT INTO log VALUES (old.a), (new.a); END;"]);
    let mut conn = db.connect();
    let sql = "INSERT INTO v VALUES (2, 3), ('4', 5) RETURNING a, b";
    assert_eq!(rows(&mut conn, sql), "2.0 3 | '4' 5");
    assert_eq!(
        rows(&mut conn, "UPDATE v SET a = 7, b = 8 RETURNING *"),
        "7.0 '8'"
    );
    let sql = "SELECT * FROM log";
    assert_eq!(rows(&mut conn, sql), "2.0 | '4' | 1.0 | 7.0");
}

#[test]
fn an_update_gives_values_their_types() {
    let db = database(&[
        VIEW,
        "CREATE TRIGGER u INSTEAD OF UPDATE ON v BEGIN
           INSERT INTO log VALUES (quote(new.a) || quote(new.b) || quote(new.c)); END;",
    ]);
    let mut conn = db.connect();
    let sql = "UPDATE v SET a = 5, b = '6', c = '7' WHERE id = 1 RETURNING *";
    assert_eq!(rows(&mut conn, sql), "1 '5' 6 '7'");
    assert_eq!(rows(&mut conn, "SELECT * FROM log"), "''5'6'7''");
}

#[test]
fn a_subquery_sees_the_view_after_each_row() {
    let db = database(&[VIEW, TRIGGERS]);
    let mut conn = db.connect();
    let sql = "DELETE FROM v WHERE id < 3 RETURNING (SELECT count(*) FROM v)";
    assert_eq!(rows(&mut conn, sql), "2 | 1");
}

#[test]
fn a_row_of_a_trigger_compares_as_it_is() {
    let db = database(&[
        VIEW,
        "CREATE TRIGGER i INSTEAD OF INSERT ON v WHEN new.b = '7' BEGIN
           INSERT INTO log VALUES (new.a); END;",
    ]);
    let mut conn = db.connect();
    run(
        &mut conn,
        "INSERT INTO v(a, b) VALUES ('number', 7), ('text', '7')",
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM log"), "'text'");
    // One that is there is found before its kind is looked at.
    run(
        &mut conn,
        "CREATE TRIGGER IF NOT EXISTS i BEFORE INSERT ON v BEGIN SELECT 1; END",
    );
}

#[test]
fn what_is_refused() {
    let db = database(&[VIEW, "CREATE VIEW bad AS SELECT nosuch FROM t;"]);
    let mut conn = db.connect();
    for (sql, why) in [
        ("INSERT INTO v(a) VALUES (1)", "because it is a view"),
        (
            "CREATE TRIGGER x INSTEAD OF DELETE ON t BEGIN SELECT 1; END",
            "on table: t",
        ),
        (
            "CREATE TRIGGER x BEFORE DELETE ON v BEGIN SELECT 1; END",
            "BEFORE trigger on view",
        ),
        (
            "CREATE TRIGGER x DELETE ON v BEGIN SELECT 1; END",
            "trigger on view",
        ),
        // SQLite takes these, and never runs them.
        (
            "CREATE TRIGGER x INSTEAD OF UPDATE OF z ON v BEGIN SELECT 1; END",
            "no such column: z",
        ),
        (
            "CREATE TRIGGER x INSTEAD OF UPDATE OF a ON bad BEGIN SELECT 1; END",
            "no such column: nosuch",
        ),
    ] {
        refused(&mut conn, sql, why);
    }
    run(&mut conn, TRIGGERS);
    for (sql, why) in [
        (
            "INSERT INTO v(a) VALUES (1) ON CONFLICT DO NOTHING",
            "UPSERT a view",
        ),
        ("INSERT INTO v(z) VALUES (1)", "no column named z"),
        ("INSERT INTO v(a, b) VALUES (1)", "1 values for 2 columns"),
        ("UPDATE v SET z = 1", "no such column: z"),
        ("DELETE FROM v WHERE z = 1", "no such column: z"),
    ] {
        refused(&mut conn, sql, why);
    }
    run(&mut conn, "DROP VIEW v");
    let sql = "SELECT count(*) FROM sqlite_schema WHERE type = 'trigger'";
    assert_eq!(rows(&mut conn, sql), "0");
}

#[test]
fn a_view_that_writes_to_itself_ends_with_an_error() {
    let db = database(&[
        VIEW,
        "CREATE TRIGGER i INSTEAD OF INSERT ON v BEGIN INSERT INTO v(a) VALUES (new.a); END;",
    ]);
    let mut conn = db.connect();
    // Without this, a trigger does not set itself off.
    run(&mut conn, "INSERT INTO v(a) VALUES (1)");
    run(&mut conn, "PRAGMA recursive_triggers = ON");
    refused(&mut conn, "INSERT INTO v(a) VALUES (1)", "trigger");
}
