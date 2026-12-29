//! Generated columns: tables that have them, and what is written to those. What is
//! expected is what SQLite 3.55.0 does, unless a comment says otherwise.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use otf_sqldb::{Connection, Database, MemoryStorage, Options, Value};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn database(script: &str) -> Db {
    let db = Database::open(MemoryStorage::default(), Options::default()).unwrap();
    run(&mut db.connect(), script);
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
    // The statement is wrong, and not the file.
    assert!(!error.contains("damaged"), "{sql}: {error}");
}

fn is_sound(conn: &mut Conn<'_>) {
    assert_eq!(rows(conn, "PRAGMA integrity_check"), "'ok'");
}

#[test]
fn they_are_calculated_in_the_order_that_they_need() {
    let db = database(
        "CREATE TABLE t(d AS (c || '!') STORED, c TEXT AS (b * 2), a REAL, b INT AS (a) STORED);
         CREATE INDEX i ON t(c); CREATE INDEX j ON t(d) WHERE b > 3;
         INSERT INTO t VALUES ('1'), (4), (NULL);",
    );
    let mut conn = db.connect();
    let all = "SELECT * FROM t";
    assert_eq!(
        rows(&mut conn, all),
        "'2!' '2' 1.0 1 | '8!' '8' 4.0 4 | NULL NULL NULL NULL"
    );
    run(
        &mut conn,
        "UPDATE t SET a = a + 1; DELETE FROM t WHERE c = '4'",
    );
    assert_eq!(
        rows(&mut conn, all),
        "'10!' '10' 5.0 5 | NULL NULL NULL NULL"
    );
    assert_eq!(rows(&mut conn, "SELECT a FROM t WHERE c = '10'"), "5.0");
    is_sound(&mut conn);
}

#[test]
fn a_row_number_can_be_part_of_them() {
    let db = database(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a AS (id + 1) STORED UNIQUE, b AS (a * 2));
         INSERT INTO t DEFAULT VALUES; INSERT INTO t VALUES (NULL), (7);
         UPDATE t SET id = id + 10 WHERE a = 3;",
    );
    let mut conn = db.connect();
    let all = "SELECT * FROM t";
    assert_eq!(rows(&mut conn, all), "1 2 4 | 7 8 16 | 12 13 26");
    is_sound(&mut conn);
}

#[test]
fn constraints_look_at_what_was_calculated() {
    let db = database(
        "CREATE TABLE t(a, b AS (a + 1) UNIQUE, c AS (a) CHECK (c < 5), d AS (a) NOT NULL);
         INSERT INTO t VALUES (1);
         CREATE TABLE s(a ANY, b INT AS (a) STORED, c TEXT AS (a)) STRICT;
         CREATE TABLE r(a NOT NULL ON CONFLICT REPLACE DEFAULT 5, b AS (a + 1) STORED NOT NULL);
         INSERT INTO r VALUES (NULL);",
    );
    let mut conn = db.connect();
    for (sql, why) in [
        ("INSERT INTO t VALUES (1)", "UNIQUE constraint failed: t.b"),
        ("INSERT INTO t VALUES (9)", "CHECK constraint failed: c < 5"),
        ("UPDATE t SET a = 9", "CHECK constraint failed: c < 5"),
        (
            "INSERT OR REPLACE INTO t VALUES (NULL)",
            "NOT NULL constraint failed: t.d",
        ),
        ("INSERT INTO s VALUES ('x')", "s.b"),
        // The one that is not stored comes first.
        ("INSERT INTO s VALUES (x'00')", "s.c"),
        ("INSERT INTO t VALUES (1, 2)", "1 columns but 2 values"),
        ("INSERT INTO t(b) VALUES (1)", "generated column \"b\""),
        ("UPDATE t SET b = 1", "generated column \"b\""),
    ] {
        refused(&mut conn, sql, why);
    }
    run(&mut conn, "INSERT OR IGNORE INTO t VALUES (NULL), (1), (2)");
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1 | 2");
    assert_eq!(rows(&mut conn, "SELECT * FROM r"), "5 6");
    is_sound(&mut conn);
}

#[test]
fn upserts_triggers_and_returning_see_them() {
    let db = database(
        "CREATE TABLE t(a, b AS (a + 1) UNIQUE, c AS (a * 2) STORED);
         CREATE TABLE log(what);
         CREATE TRIGGER i BEFORE INSERT ON t BEGIN
           INSERT INTO log VALUES ('+' || new.b || ',' || new.c); END;
         CREATE TRIGGER u BEFORE UPDATE ON t BEGIN
           INSERT INTO log VALUES (old.c || '>' || new.c); END;
         CREATE TRIGGER v AFTER UPDATE OF b ON t BEGIN INSERT INTO log VALUES ('no'); END;
         CREATE TRIGGER d AFTER DELETE ON t BEGIN INSERT INTO log VALUES ('-' || old.b); END;
         INSERT INTO t VALUES (1);",
    );
    let mut conn = db.connect();
    let sql = "INSERT INTO t VALUES (1) ON CONFLICT(b) DO UPDATE SET a = excluded.c + b \
               RETURNING a, b, c";
    assert_eq!(rows(&mut conn, sql), "4 5 8");
    assert_eq!(rows(&mut conn, "DELETE FROM t RETURNING *"), "4 5 8");
    let found = rows(&mut conn, "SELECT * FROM log");
    assert_eq!(found, "'+2,2' | '+2,2' | '2>8' | '-5'");
}

#[test]
fn a_trigger_can_change_what_they_are_made_of() {
    let db = database(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, n, b AS (a || n) STORED);
         CREATE INDEX i ON t(b);
         CREATE TRIGGER u BEFORE UPDATE OF n ON t BEGIN
           UPDATE t SET a = 'z' WHERE id = new.id; END;
         INSERT INTO t VALUES (1, 'a', 1); UPDATE t SET n = 2;",
    );
    let mut conn = db.connect();
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 'z' 2 'z2'");
    is_sound(&mut conn);
}

#[test]
fn tables_without_row_numbers_have_them_too() {
    let db = database(
        "CREATE TABLE t(v AS (k || a), k, a, s AS (a + 1) STORED, PRIMARY KEY (k)) WITHOUT ROWID;
         CREATE UNIQUE INDEX i ON t(v);
         INSERT INTO t VALUES ('x', 1), ('y', 2); UPDATE t SET k = 'z' WHERE s = 2;",
    );
    let mut conn = db.connect();
    let all = "SELECT * FROM t";
    assert_eq!(rows(&mut conn, all), "'y2' 'y' 2 3 | 'z1' 'z' 1 2");
    is_sound(&mut conn);
}

#[test]
fn a_foreign_key_can_be_calculated_but_not_changed() {
    let db = database(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE p(x UNIQUE); INSERT INTO p VALUES (1), (2), (3);
         CREATE TABLE c(a, b AS (a) REFERENCES p(x) ON DELETE CASCADE);
         INSERT INTO c VALUES (1);",
    );
    let mut conn = db.connect();
    run(&mut conn, "PRAGMA foreign_keys = ON");
    refused(&mut conn, "INSERT INTO c VALUES (9)", "FOREIGN KEY");
    refused(&mut conn, "UPDATE c SET a = 9", "FOREIGN KEY");
    run(&mut conn, "DELETE FROM p WHERE x = 1");
    assert_eq!(rows(&mut conn, "SELECT * FROM c"), "");
    run(
        &mut conn,
        "CREATE TABLE d(a, b AS (a) REFERENCES p(x) ON DELETE SET NULL ON UPDATE CASCADE)",
    );
    // SQLite refuses these too, but also where no row refers to the key.
    run(
        &mut conn,
        "INSERT INTO d VALUES (3); DELETE FROM p WHERE x = 2",
    );
    let why = "a foreign key cannot change the generated column d.b";
    refused(&mut conn, "DELETE FROM p", why);
    refused(&mut conn, "UPDATE p SET x = 7", why);
    assert_eq!(rows(&mut conn, "SELECT p.x, d.b FROM p, d"), "3 3");
}

#[test]
fn a_row_that_stays_as_it_is_breaks_no_key() {
    // SQLite 3.55.0 fails here, see `RESEARCH.md` §1.11.
    let db = database(
        "CREATE TABLE c(id INTEGER PRIMARY KEY, a, g AS (a), p INT REFERENCES c(id));
         CREATE INDEX i ON c(p, g);
         INSERT INTO c(id, a, p) VALUES (1, 2, 1), (2, 3, 1);",
    );
    let mut conn = db.connect();
    run(
        &mut conn,
        "PRAGMA foreign_keys = ON; UPDATE c SET id = 1 WHERE id = 1",
    );
    refused(&mut conn, "UPDATE c SET id = 3 WHERE id = 1", "FOREIGN KEY");
}

#[test]
fn a_calculated_parent_key_goes_with_its_row() {
    let db = database(
        "CREATE TABLE p(a, x AS (a * 2) STORED UNIQUE);
         CREATE TABLE c(y REFERENCES p(x) ON UPDATE CASCADE);
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (2);",
    );
    let mut conn = db.connect();
    run(&mut conn, "PRAGMA foreign_keys = ON; UPDATE p SET a = 5");
    assert_eq!(rows(&mut conn, "SELECT * FROM c"), "10");
    refused(&mut conn, "DELETE FROM p", "FOREIGN KEY");
}

#[test]
fn a_table_refuses_what_cannot_be_calculated() {
    let db = database("");
    let mut conn = db.connect();
    for (columns, why) in [
        ("a, b AS (b)", "generated column loop on \"b\""),
        ("a, b AS (c), c AS (b)", "generated column loop"),
        ("a AS (1)", "at least one non-generated column"),
        ("a, b AS (nosuch)", "no such column: nosuch"),
        ("a, b AS (random())", "non-deterministic"),
        ("a, b AS ((SELECT 1))", "subqueries prohibited"),
        ("a, b AS (a) DEFAULT 1", "DEFAULT"),
        ("a, b AS (a) PRIMARY KEY", "PRIMARY KEY"),
    ] {
        refused(&mut conn, &format!("CREATE TABLE t({columns})"), why);
    }
    assert_eq!(rows(&mut conn, "SELECT name FROM sqlite_schema"), "");
}

#[test]
fn they_can_be_added_to_a_table() {
    let db = database(
        "CREATE TABLE p(x UNIQUE);
         CREATE TABLE e(a); ALTER TABLE e ADD b AS (a + 1) STORED; INSERT INTO e VALUES (1);
         CREATE TABLE t(a); INSERT INTO t VALUES (1), (NULL);
         ALTER TABLE t ADD b AS (a + 1); ALTER TABLE t ADD COLUMN c TEXT AS (b) VIRTUAL;
         CREATE TABLE s(a ANY) STRICT; INSERT INTO s VALUES ('x');",
    );
    let mut conn = db.connect();
    run(&mut conn, "PRAGMA foreign_keys = ON");
    assert_eq!(rows(&mut conn, "SELECT * FROM e"), "1 2");
    assert_eq!(
        rows(&mut conn, "SELECT * FROM t"),
        "1 2 '2' | NULL NULL NULL"
    );
    for (sql, why) in [
        (
            "ALTER TABLE t ADD d AS (a) STORED",
            "STORED generated column",
        ),
        (
            "ALTER TABLE t ADD d AS (a) NOT NULL",
            "NOT NULL constraint failed: t.d",
        ),
        (
            "ALTER TABLE t ADD d AS (a) CHECK (d > 1)",
            "do not meet the CHECK",
        ),
        (
            "ALTER TABLE t ADD d AS (d)",
            "generated column loop on \"d\"",
        ),
        ("ALTER TABLE t ADD d AS (nosuch)", "no such column: nosuch"),
        (
            "ALTER TABLE s ADD d INT AS (a)",
            "a value of d is no integer",
        ),
        // SQLite adds it, and leaves rows without a parent.
        (
            "ALTER TABLE t ADD d AS (a) REFERENCES p(x)",
            "generated REFERENCES column",
        ),
    ] {
        refused(&mut conn, sql, why);
    }
    run(&mut conn, "ALTER TABLE s ADD d TEXT AS (a) NOT NULL");
    run(
        &mut conn,
        "ALTER TABLE t DROP c; ALTER TABLE t RENAME a TO z",
    );
    run(&mut conn, "INSERT INTO t VALUES (5)");
    assert_eq!(
        rows(&mut conn, "SELECT z, b FROM t"),
        "1 2 | NULL NULL | 5 6"
    );
    is_sound(&mut conn);
}

#[test]
fn a_parent_key_can_be_calculated_from_a_calculated_one() {
    let db = database(
        "CREATE TABLE p(a, g1 AS (a + 1), g2 AS (g1 * 2) STORED UNIQUE);
         CREATE TABLE c(k REFERENCES p(g2) ON UPDATE CASCADE, z REFERENCES p(g2));
         INSERT INTO p(a) VALUES (1), (5);
         INSERT INTO c VALUES (4, NULL), (NULL, 12);",
    );
    let mut conn = db.connect();
    run(
        &mut conn,
        "PRAGMA foreign_keys = ON; UPDATE p SET a = 2 WHERE a = 1",
    );
    refused(&mut conn, "UPDATE p SET a = 6 WHERE a = 5", "FOREIGN KEY");
    refused(&mut conn, "INSERT INTO c VALUES (4, NULL)", "FOREIGN KEY");
    run(&mut conn, "INSERT INTO c VALUES (6, NULL)");
    run(&mut conn, "DELETE FROM c WHERE k = 6");
    refused(&mut conn, "DELETE FROM p WHERE a = 5", "FOREIGN KEY");
}

#[test]
fn an_added_column_can_be_null_and_refer_to_nothing_while_keys_are_off() {
    let db = database(
        "CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE s(a INT, b TEXT) STRICT;
         INSERT INTO s VALUES (7, 'x'), (NULL, NULL);",
    );
    let mut conn = db.connect();
    run(&mut conn, "ALTER TABLE s ADD COLUMN c TEXT AS (b)");
    refused(
        &mut conn,
        "ALTER TABLE s ADD COLUMN d INT AS (b)",
        "a value of d",
    );
    run(&mut conn, "PRAGMA foreign_keys = ON");
    refused(
        &mut conn,
        "ALTER TABLE s ADD COLUMN e INT AS (a) REFERENCES p(id)",
        "",
    );
    run(
        &mut conn,
        "PRAGMA foreign_keys = OFF; ALTER TABLE s ADD COLUMN e INT AS (a) REFERENCES p(id)",
    );
}
