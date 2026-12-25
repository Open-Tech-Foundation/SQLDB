//! `ALTER TABLE`: what it writes into the schema, what else changes with it, and what it
//! refuses. What is expected is what SQLite 3.55.0 does, unless a comment says otherwise.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::sync::{Arc, Mutex};

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, Interrupt, MemoryStorage, Options, Role,
    Storage, Value,
};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn database() -> Db {
    Database::open(MemoryStorage::default(), Options::default()).unwrap()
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

fn run(conn: &mut Conn<'_>, sql: &str) {
    if let Err(error) = conn.execute_script(sql) {
        panic!("{error}: {sql}");
    }
}

fn sql_of(conn: &mut Conn<'_>, name: &str) -> String {
    let sql = format!("SELECT sql FROM sqlite_schema WHERE name = '{name}'");
    rows(conn, &sql)
}

/// Whether nothing is wrong with the file.
fn is_sound(conn: &mut Conn<'_>) {
    assert_eq!(rows(conn, "PRAGMA integrity_check"), "ok");
}

/// Checks that a statement fails, and that it changed nothing.
fn refused(conn: &mut Conn<'_>, sql: &str, why: &str) {
    let all = "SELECT type, name, tbl_name, rootpage, sql FROM sqlite_schema";
    let before = rows(conn, all);
    let error = conn.execute_script(sql).unwrap_err().to_string();
    assert!(error.contains(why), "{sql}: {error}");
    assert_eq!(rows(conn, all), before, "{sql}");
    is_sound(conn);
}

/// What one statement makes of the text of the table `t`.
fn becomes(table: &str, alter: &str) -> String {
    let db = database();
    let mut conn = db.connect();
    run(&mut conn, table);
    run(&mut conn, alter);
    is_sound(&mut conn);
    // Another connection reads what was stored.
    rows(
        &mut db.connect(),
        "SELECT sql FROM sqlite_schema WHERE type = 'table'",
    )
}

#[test]
fn a_new_name_is_written_wherever_the_table_is_named() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b UNIQUE, CHECK (t.b <> 't'));
         CREATE INDEX i ON T(b) WHERE t.b > 1;
         CREATE VIEW v AS SELECT t.a, t.* FROM t, t AS u WHERE main.t.b = u.b; -- t
         CREATE VIEW w AS SELECT t.a FROM v AS t;
         CREATE TABLE c(t REFERENCES t(a), FOREIGN KEY (t) REFERENCES \"T\"(b));
         CREATE TRIGGER r AFTER INSERT ON t BEGIN
           UPDATE t SET b = 't' || new.b WHERE t.a = new.a; -- t
         END;
         INSERT INTO t(b) VALUES (5);
         ALTER TABLE t RENAME TO [new t];
         INSERT INTO \"new t\"(b) VALUES (6);",
    );
    let named = |conn: &mut Conn<'_>, name: &str| sql_of(conn, name);
    assert_eq!(
        named(&mut conn, "new t"),
        "CREATE TABLE \"new t\"(a INTEGER PRIMARY KEY AUTOINCREMENT, b UNIQUE, CHECK (\"new t\".b <> 't'))"
    );
    assert_eq!(
        named(&mut conn, "i"),
        "CREATE INDEX i ON \"new t\"(b) WHERE \"new t\".b > 1"
    );
    assert_eq!(
        named(&mut conn, "v"),
        "CREATE VIEW v AS SELECT \"new t\".a, \"new t\".* FROM \"new t\", \"new t\" AS u WHERE main.\"new t\".b = u.b"
    );
    // Here `t` is another name for the view.
    assert_eq!(
        named(&mut conn, "w"),
        "CREATE VIEW w AS SELECT t.a FROM v AS t"
    );
    assert_eq!(
        named(&mut conn, "c"),
        "CREATE TABLE c(t REFERENCES \"new t\"(a), FOREIGN KEY (t) REFERENCES \"new t\"(b))"
    );
    assert!(named(&mut conn, "r").contains("AFTER INSERT ON \"new t\" BEGIN"));
    assert!(named(&mut conn, "r").contains("'t' || new.b WHERE \"new t\".a = new.a; -- t"));
    assert_eq!(rows(&mut conn, "SELECT * FROM \"new t\""), "1 t5 | 2 t6");
    assert_eq!(rows(&mut conn, "SELECT * FROM sqlite_sequence"), "new t 2");
    assert_eq!(
        rows(
            &mut conn,
            "SELECT name FROM sqlite_schema WHERE tbl_name = 'new t' ORDER BY name"
        ),
        "i | new t | r | sqlite_autoindex_new t_1"
    );
    is_sound(&mut conn);
}

#[test]
fn a_new_name_of_a_column_is_written_wherever_it_is_meant() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a, b CHECK (b > 0), UNIQUE (b, a));
         CREATE TABLE u(b, k REFERENCES t(b), FOREIGN KEY (b, k) REFERENCES t(b, a));
         CREATE INDEX i ON t(b + 1, [b]);
         CREATE VIEW v AS SELECT t.b, u.b AS c, 'b' AS d FROM t JOIN u ON t.b = u.b ORDER BY t.b;
         CREATE VIEW w AS SELECT b FROM v;
         CREATE TRIGGER r AFTER UPDATE OF b ON t WHEN old.b < new.b BEGIN
           INSERT INTO u(b) SELECT b FROM t WHERE b = new.b;
           UPDATE t SET b = b + 1 WHERE 0;
         END;",
    );
    // The view gives its column another name then, which another view needs.
    refused(
        &mut conn,
        "ALTER TABLE t RENAME b TO x",
        "the view w would not work after this: no such column: b",
    );
    run(&mut conn, "DROP VIEW w; ALTER TABLE t RENAME b TO x;");
    for (name, sql) in [
        ("t", "CREATE TABLE t(a, x CHECK (x > 0), UNIQUE (x, a))"),
        (
            "u",
            "CREATE TABLE u(b, k REFERENCES t(x), FOREIGN KEY (b, k) REFERENCES t(x, a))",
        ),
        ("i", "CREATE INDEX i ON t(x + 1, \"x\")"),
        (
            "v",
            "CREATE VIEW v AS SELECT t.x, u.b AS c, 'b' AS d FROM t JOIN u ON t.x = u.b ORDER BY t.x",
        ),
    ] {
        assert_eq!(sql_of(&mut conn, name), sql);
    }
    let trigger = sql_of(&mut conn, "r");
    assert!(trigger.contains("UPDATE OF x ON t WHEN old.x < new.x"));
    assert!(trigger.contains("INSERT INTO u(b) SELECT x FROM t WHERE x = new.x"));
    assert!(trigger.contains("SET x = x + 1"));
    // In quotes where it was given so, with a space where two would touch.
    assert_eq!(
        becomes(
            "CREATE TABLE t(a, CHECK (a IS'x'))",
            "ALTER TABLE t RENAME a TO \"or\""
        ),
        "CREATE TABLE t(\"or\", CHECK (\"or\" IS'x'))"
    );
    is_sound(&mut conn);
}

#[test]
fn a_name_that_would_mean_something_else_is_refused() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a, b); CREATE TABLE u(b, c);
         CREATE VIEW j AS SELECT a FROM t JOIN u USING (b);
         CREATE VIEW s AS SELECT a, (SELECT a FROM u) AS x FROM t;",
    );
    refused(&mut conn, "ALTER TABLE t RENAME b TO x", "joined by it");
    refused(&mut conn, "ALTER TABLE u RENAME b TO x", "joined by it");
    // `a` in the subquery would be that of `u`. SQLite takes it.
    run(&mut conn, "DROP VIEW j;");
    refused(
        &mut conn,
        "ALTER TABLE u RENAME c TO a",
        "would change what a name stands for in the view s",
    );
    run(&mut conn, "CREATE VIEW o AS SELECT nosuch FROM t;");
    refused(
        &mut conn,
        "ALTER TABLE t RENAME b TO x",
        "the view o does not work as it is: no such column: nosuch",
    );
    refused(
        &mut conn,
        "ALTER TABLE t RENAME TO x",
        "the view o does not",
    );
    refused(&mut conn, "ALTER TABLE t DROP b", "the view o does not");
    // Nothing is renamed by this.
    run(&mut conn, "ALTER TABLE t ADD nosuch");
    run(&mut conn, "ALTER TABLE t RENAME b TO x");
}

#[test]
fn names_that_cannot_be_given_or_found() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c UNIQUE); CREATE INDEX i ON t(b);
         CREATE VIEW v AS SELECT 1 AS x; CREATE TABLE one(a)",
    );
    for (sql, why) in [
        ("ALTER TABLE t RENAME TO v", "already another table"),
        ("ALTER TABLE t RENAME TO i", "already another table"),
        ("ALTER TABLE t RENAME TO T", "already another table"),
        ("ALTER TABLE t RENAME TO sqlite_t", "reserved"),
        ("ALTER TABLE nosuch RENAME TO x", "no such table: nosuch"),
        ("ALTER TABLE v RENAME TO x", "view v may not be altered"),
        ("ALTER TABLE sqlite_schema ADD x", "may not be altered"),
        ("ALTER TABLE t RENAME x TO y", "no such column: x"),
        ("ALTER TABLE t RENAME b TO A", "duplicate column name: A"),
        ("ALTER TABLE t RENAME b TO rowid", "rowid alias"),
        ("ALTER TABLE t ADD b", "duplicate column name: b"),
        ("ALTER TABLE t ADD oid", "rowid alias"),
        ("ALTER TABLE t ADD x PRIMARY KEY", "PRIMARY KEY"),
        ("ALTER TABLE t ADD x UNIQUE", "UNIQUE"),
        ("ALTER TABLE t ADD x AS (b)", "adding a generated column"),
        ("ALTER TABLE t ADD x CHECK (y > 1)", "no such column: y"),
        (
            "ALTER TABLE t ADD x CHECK (x <> \"y\")",
            "no such column: y",
        ),
        ("ALTER TABLE t ADD CHECK (\"y\" > 1)", "no such column: y"),
        ("ALTER TABLE t DROP x", "no such column: x"),
        ("ALTER TABLE t DROP a", "PRIMARY KEY column"),
        ("ALTER TABLE t DROP c", "UNIQUE column"),
        ("ALTER TABLE t DROP b", "as it is used in the index i"),
        ("ALTER TABLE one DROP a", "the only one"),
        ("ALTER TABLE t DROP CONSTRAINT x", "no such constraint: x"),
        ("ALTER TABLE t ALTER x DROP NOT NULL", "no such column: x"),
        ("ALTER TABLE t ALTER x SET NOT NULL", "no such column: x"),
    ] {
        refused(&mut conn, sql, why);
    }
}

#[test]
fn a_dropped_column_leaves_the_rest_of_the_text() {
    const TABLE: &str = "CREATE TABLE t(a /* one */, b INT DEFAULT 1 CHECK (b > 0), -- two\n c)";
    assert_eq!(
        becomes(TABLE, "ALTER TABLE t DROP b"),
        "CREATE TABLE t(a /* one */, c)"
    );
    assert_eq!(
        becomes(TABLE, "ALTER TABLE t DROP COLUMN c"),
        "CREATE TABLE t(a /* one */, b INT DEFAULT 1 CHECK (b > 0))"
    );
    assert_eq!(
        becomes(
            "CREATE TABLE t(a, b, CHECK (a > 1)) STRICT, WITHOUT ROWID"
                .replace("a, b,", "k INT PRIMARY KEY, a INT, b INT,")
                .as_str(),
            "ALTER TABLE t DROP b"
        ),
        "CREATE TABLE t(k INT PRIMARY KEY, a INT, CHECK (a > 1)) STRICT, WITHOUT ROWID"
    );
}

#[test]
fn what_stands_around_a_change_stays() {
    // The comment is about the column before it.
    assert_eq!(
        becomes("CREATE TABLE t(a /* one */ , b)", "ALTER TABLE t DROP b"),
        "CREATE TABLE t(a /* one */ )"
    );
    // Both go, and they share the space between them.
    let sql = becomes(
        "CREATE TABLE t(a NOT NULL NOT NULL ON CONFLICT FAIL DEFAULT 1)",
        "ALTER TABLE t ALTER a DROP NOT NULL",
    );
    assert_eq!(sql.replace("  ", " "), "CREATE TABLE t(a DEFAULT 1)");
    // Without a space it would be one name with a quote in it.
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT a\"x\" FROM t;
         ALTER TABLE t RENAME a TO \"or\";",
    );
    assert_eq!(
        sql_of(&mut conn, "v"),
        "CREATE VIEW v AS SELECT \"or\" \"x\" FROM t"
    );
}

#[test]
fn values_of_a_dropped_column_leave_every_row() {
    // More than are written at once, and long ones that take pages of their own.
    const FILL: &str =
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3500)
         INSERT INTO t SELECT x % 5, x, printf('%.*c', x % 1500, 'x'), -x FROM n";
    for table in [
        "CREATE TABLE t(g, id INTEGER PRIMARY KEY, long, z)",
        "CREATE TABLE t(g, id, long, z, PRIMARY KEY (g DESC, id)) WITHOUT ROWID",
        "CREATE TABLE t(g, id, long, z, PRIMARY KEY (id)) WITHOUT ROWID",
    ] {
        let db = database();
        let mut conn = db.connect();
        run(&mut conn, table);
        run(&mut conn, FILL);
        run(
            &mut conn,
            "CREATE INDEX tz ON t(z);
             ALTER TABLE t ADD late DEFAULT 'l';
             INSERT INTO t VALUES (1, -1, 'y', 1, 'own');
             ALTER TABLE t DROP long;",
        );
        assert_eq!(
            rows(
                &mut conn,
                "SELECT count(*), sum(g), sum(id), sum(id + z), min(late) || ',' || max(late) FROM t"
            ),
            "3501 7001 6126749 0 l,own",
            "{table}"
        );
        is_sound(&mut conn);
        run(&mut conn, "ALTER TABLE t DROP late;");
        assert_eq!(rows(&mut conn, "SELECT * FROM t WHERE id = 7"), "2 7 -7");
        is_sound(&mut conn);
    }
}

#[test]
fn the_last_value_of_a_row_can_go() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);
         ALTER TABLE t ADD b DEFAULT 5; ALTER TABLE t DROP a;",
    );
    // Rows older than the column would hold nothing at all, and that is no row.
    assert_eq!(rows(&mut conn, "SELECT rowid, b FROM t"), "1 5 | 2 5");
    run(
        &mut conn,
        "UPDATE t SET b = 6 WHERE rowid = 2; ALTER TABLE t ADD c;",
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "5 NULL | 6 NULL");
    is_sound(&mut conn);
}

#[test]
fn a_new_column_must_suit_the_rows_that_there_are() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE e(a); CREATE TABLE t(a); CREATE TABLE s(a INT) STRICT;",
    );
    for sql in [
        "ADD b NOT NULL",
        "ADD c DEFAULT (1 + 1)",
        "ADD d DEFAULT CURRENT_TIMESTAMP",
        "ADD f DEFAULT 5 REFERENCES t(a)",
        "ADD g DEFAULT 5 CHECK (g > 5)",
    ] {
        run(&mut conn, &format!("ALTER TABLE e {sql}"));
    }
    run(
        &mut conn,
        "INSERT INTO t VALUES (1); INSERT INTO s VALUES (1);",
    );
    for (sql, why) in [
        ("ALTER TABLE t ADD b NOT NULL", "NOT NULL"),
        ("ALTER TABLE t ADD b NOT NULL DEFAULT NULL", "NOT NULL"),
        ("ALTER TABLE t ADD b DEFAULT (1 + 1)", "calculated"),
        ("ALTER TABLE t ADD b DEFAULT CURRENT_DATE", "calculated"),
        (
            "ALTER TABLE t ADD b DEFAULT 5 REFERENCES t(a)",
            "REFERENCES",
        ),
        ("ALTER TABLE t ADD b DEFAULT 5 CHECK (b > a + 4)", "CHECK"),
        ("ALTER TABLE s ADD b INT DEFAULT 'x'", "is no integer"),
    ] {
        refused(&mut conn, sql, why);
    }
    run(
        &mut conn,
        "ALTER TABLE t ADD b INT DEFAULT ' 7 ' NOT NULL CHECK (b > a);
         ALTER TABLE t ADD c REFERENCES t(a) CHECK (c > 5);
         ALTER TABLE t ADD d DEFAULT -5;
         PRAGMA foreign_keys = OFF;
         ALTER TABLE t ADD e DEFAULT 5 REFERENCES t(a);
         ALTER TABLE s ADD b TEXT DEFAULT 5;",
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 7 NULL -5 5");
    assert_eq!(rows(&mut conn, "SELECT *, typeof(b) FROM s"), "1 5 text");
    // Where it is put.
    assert_eq!(
        becomes(
            "CREATE TABLE t(a -- one\n, CHECK (a > 1)) STRICT"
                .replace("a --", "a INT --")
                .as_str(),
            "ALTER TABLE t ADD COLUMN \"b\"  INT /* two */ DEFAULT 1 ;"
        ),
        "CREATE TABLE t(a INT -- one\n, \"b\"  INT /* two */ DEFAULT 1, CHECK (a > 1)) STRICT"
    );
}

#[test]
fn not_null_comes_and_goes() {
    const TABLE: &str = "CREATE TABLE t(a INT NOT NULL ON CONFLICT FAIL DEFAULT 1, b)";
    assert_eq!(
        becomes(TABLE, "ALTER TABLE t ALTER COLUMN a DROP NOT NULL"),
        "CREATE TABLE t(a INT DEFAULT 1, b)"
    );
    assert_eq!(becomes(TABLE, "ALTER TABLE t ALTER b DROP NOT NULL"), TABLE);
    assert_eq!(
        becomes(TABLE, "ALTER TABLE t ALTER a SET NOT NULL"),
        "CREATE TABLE t(a INT DEFAULT 1 NOT NULL, b)"
    );
    assert_eq!(
        becomes(
            TABLE,
            "ALTER TABLE t ALTER b SET NOT NULL ON CONFLICT REPLACE"
        ),
        "CREATE TABLE t(a INT NOT NULL ON CONFLICT FAIL DEFAULT 1, b NOT NULL ON CONFLICT REPLACE)"
    );
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 1), (NULL, 2);
         CREATE TABLE k(a INT PRIMARY KEY, b);",
    );
    let error = conn.execute_script("ALTER TABLE t ALTER a SET NOT NULL");
    let error = error.unwrap_err();
    assert_eq!(error.code(), ErrorCode::NotNullViolation);
    assert_eq!(error.to_string(), "NOT NULL constraint failed: t.a");
    run(
        &mut conn,
        "UPDATE t SET a = 2; ALTER TABLE t ALTER a SET NOT NULL;",
    );
    assert!(
        conn.execute_script("INSERT INTO t VALUES (NULL, 1)")
            .is_err()
    );
    // A primary key is never `NULL` in what we write (D21). SQLite takes it.
    refused(
        &mut conn,
        "ALTER TABLE k ALTER a DROP NOT NULL",
        "cannot be NULL",
    );
    run(
        &mut conn,
        "CREATE TABLE n(a CONSTRAINT x NOT NULL, b, PRIMARY KEY (b, a))",
    );
    refused(
        &mut conn,
        "ALTER TABLE n DROP CONSTRAINT x",
        "cannot be NULL",
    );
}

#[test]
fn constraints_come_and_go_by_name() {
    const TABLE: &str = "CREATE TABLE t(a CONSTRAINT x NOT NULL CONSTRAINT y CHECK (a > 1), \
        b CONSTRAINT z DEFAULT 5 CONSTRAINT f REFERENCES t(a) NOT DEFERRABLE INITIALLY DEFERRED, \
        CONSTRAINT p UNIQUE (a), CONSTRAINT q CHECK (b > 1) CONSTRAINT r CHECK (b < 9))";
    for (name, from, to) in [
        ("X", " CONSTRAINT x NOT NULL", ""),
        ("y", " CONSTRAINT y CHECK (a > 1)", ""),
        ("z", " CONSTRAINT z DEFAULT", " DEFAULT"),
        (
            "f",
            " CONSTRAINT f REFERENCES t(a) NOT DEFERRABLE INITIALLY DEFERRED",
            "",
        ),
        ("q", " CONSTRAINT q CHECK (b > 1)", ""),
        ("r", " CONSTRAINT r CHECK (b < 9)", ""),
    ] {
        let alter = format!("ALTER TABLE t DROP CONSTRAINT {name}");
        assert_eq!(becomes(TABLE, &alter), TABLE.replace(from, to), "{name}");
    }
    let db = database();
    let mut conn = db.connect();
    run(&mut conn, TABLE);
    refused(
        &mut conn,
        "ALTER TABLE t DROP CONSTRAINT p",
        "may not be dropped",
    );
    refused(
        &mut conn,
        "ALTER TABLE t ADD CONSTRAINT P CHECK (a > 0)",
        "constraint P already exists",
    );
    run(
        &mut conn,
        "PRAGMA foreign_keys = OFF; INSERT INTO t VALUES (5, 5);
         ALTER TABLE t ADD CONSTRAINT n CHECK (a = b); ALTER TABLE t ADD CHECK (a < 6);",
    );
    let error = conn.execute_script("ALTER TABLE t ADD CONSTRAINT m CHECK (a <> 5)");
    let error = error.unwrap_err();
    assert_eq!(error.code(), ErrorCode::CheckViolation);
    assert_eq!(error.to_string(), "CHECK constraint failed: m");
    assert!(conn.execute_script("INSERT INTO t VALUES (6, 6)").is_err());
    let sql = sql_of(&mut conn, "t");
    assert!(
        sql.ends_with("(b < 9), CONSTRAINT \"n\" CHECK(a = b), CHECK(a < 6))"),
        "{sql}"
    );
}

#[test]
fn strings_in_double_quotes_become_plain_ones() {
    // Only an existing schema can have them, so one is made from a sound file.
    let storage = MemoryStorage::new();
    let db = Database::open(storage.another(), Options::default()).unwrap();
    run(
        &mut db.connect(),
        "CREATE TABLE t(a, b, c, CHECK (b <> 'xy'), CHECK (c <> 'pq'))",
    );
    db.close().unwrap();
    let size = storage.size(Role::Database).unwrap().unwrap();
    let mut bytes = vec![0; usize::try_from(size).unwrap()];
    storage.read(Role::Database, 0, &mut bytes).unwrap();
    for (from, to) in [(b"'xy'", b"\"x'\""), (b"'pq'", b"\"pq\"")] {
        let at = bytes.windows(4).position(|text| text == from).unwrap();
        storage.write(Role::Database, at as u64, to).unwrap();
    }
    let db = Database::open(storage, Options::default()).unwrap();
    let mut conn = db.connect();
    assert_eq!(
        sql_of(&mut conn, "t"),
        "CREATE TABLE t(a, b, c, CHECK (b <> \"x'\"), CHECK (c <> \"pq\"))"
    );
    // Or `"pq"` would be the column then.
    run(&mut conn, "ALTER TABLE t RENAME a TO pq;");
    assert_eq!(
        sql_of(&mut conn, "t"),
        "CREATE TABLE t(pq, b, c, CHECK (b <> 'x'''), CHECK (c <> 'pq'))"
    );
    run(&mut conn, "INSERT INTO t VALUES (1, 1, 1);");
}

#[test]
fn keys_that_wait_are_settled_first() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE p(id INTEGER PRIMARY KEY, x); CREATE TABLE other(a);
         CREATE TABLE c(p REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         BEGIN; INSERT INTO c VALUES (1);",
    );
    let why = "a foreign key of it or to it is yet to be checked";
    refused(&mut conn, "ALTER TABLE p RENAME id TO n", why);
    refused(&mut conn, "ALTER TABLE C RENAME TO d", why);
    run(&mut conn, "ALTER TABLE other RENAME TO another;");
    // Going back to the savepoint would take the parent away again.
    run(&mut conn, "SAVEPOINT s; INSERT INTO p(id) VALUES (1);");
    refused(&mut conn, "ALTER TABLE p RENAME id TO n", why);
    run(
        &mut conn,
        "RELEASE s; ALTER TABLE p RENAME id TO n; COMMIT;",
    );
    assert_eq!(rows(&mut conn, "PRAGMA foreign_key_check"), "");
    assert_eq!(
        sql_of(&mut conn, "p"),
        "CREATE TABLE p(n INTEGER PRIMARY KEY, x)"
    );
    let error = conn.execute_script("DELETE FROM p").unwrap_err();
    assert_eq!(error.code(), ErrorCode::ForeignKeyViolation);
    // What was mended is not looked for under the old name.
    run(
        &mut conn,
        "BEGIN; INSERT INTO c VALUES (2); INSERT INTO p(n) VALUES (2);
         ALTER TABLE c RENAME TO d; ALTER TABLE p RENAME TO q; COMMIT;",
    );
    assert_eq!(rows(&mut conn, "SELECT p FROM d"), "1 | 2");
    // Nor in a table that has that name since.
    run(
        &mut conn,
        "BEGIN; INSERT INTO d VALUES (3); INSERT INTO q(n) VALUES (3);
         ALTER TABLE q RENAME TO r; ALTER TABLE d RENAME TO e;
         CREATE TABLE q(n INTEGER PRIMARY KEY, x);
         CREATE TABLE d(p REFERENCES q DEFERRABLE INITIALLY DEFERRED);
         COMMIT;",
    );
    assert_eq!(rows(&mut conn, "PRAGMA foreign_key_check"), "");
}

#[test]
fn it_is_undone_with_its_transaction() {
    let db = database();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2);
         BEGIN; ALTER TABLE t RENAME a TO x; SAVEPOINT s;
         ALTER TABLE t DROP b; ALTER TABLE t RENAME TO u;",
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM u"), "1");
    // Others see nothing of it.
    assert_eq!(rows(&mut db.connect(), "SELECT a, b FROM t"), "1 2");
    run(&mut conn, "ROLLBACK TO s;");
    assert_eq!(rows(&mut conn, "SELECT x, b FROM t"), "1 2");
    run(&mut conn, "ROLLBACK;");
    assert_eq!(rows(&mut conn, "SELECT a, b FROM t"), "1 2");
    is_sound(&mut conn);
}

#[test]
fn the_host_is_asked_and_can_stop_it() {
    let mut options = Options::default();
    options.policy = Arc::new(
        |access: &Access<'_>| !matches!(access.action, Action::ChangeSchema(name) if name == "kept"),
    );
    let db = Database::open(MemoryStorage::default(), options);
    let db = db.unwrap();
    let mut conn = db.connect();
    run(&mut conn, "CREATE TABLE t(a, b)");
    assert!(conn.execute_script("CREATE TABLE kept(a)").is_err());
    run(&mut conn, "ALTER TABLE t RENAME b TO c");
    let error = conn.execute_script("ALTER TABLE kept RENAME TO x");
    assert_eq!(error.unwrap_err().code(), ErrorCode::Denied);

    const FILL: &str = "CREATE TABLE t(a, b);
        WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3000)
        INSERT INTO t SELECT x, x FROM n;";
    let storage = MemoryStorage::new();
    let db = Database::open(storage.another(), Options::default()).unwrap();
    run(&mut db.connect(), FILL);
    db.close().unwrap();
    let mut options = Options::default();
    options.running.steps = Some(2000);
    let db = Database::open(storage, options).unwrap();
    let mut conn = db.connect();
    let error = conn.execute_script("ALTER TABLE t DROP b").unwrap_err();
    assert_eq!(error.code(), ErrorCode::LimitExceeded);
    assert_eq!(rows(&mut conn, "SELECT b FROM t WHERE rowid = 9"), "9");
}

#[test]
fn it_can_be_interrupted() {
    let handle: Arc<Mutex<Option<Interrupt>>> = Arc::default();
    let mut options = Options::default();
    let own = Arc::clone(&handle);
    // The host is asked before anything is done.
    options.policy = Arc::new(move |_: &Access<'_>| {
        if let Some(handle) = &*own.lock().unwrap() {
            handle.interrupt();
        }
        true
    });
    let db = Database::open(MemoryStorage::default(), options).unwrap();
    let mut conn = db.connect();
    run(
        &mut conn,
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2);",
    );
    for sql in [
        "ALTER TABLE t RENAME b TO c",
        "ALTER TABLE t RENAME TO c",
        "ALTER TABLE t DROP b",
    ] {
        *handle.lock().unwrap() = Some(conn.interrupt_handle());
        let error = conn.execute_script(sql).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Interrupted, "{sql}");
        *handle.lock().unwrap() = None;
        assert_eq!(rows(&mut conn, "SELECT a, b FROM t"), "1 2");
    }
}

#[test]
fn a_trigger_that_writes_to_no_column_is_no_hindrance() {
    let db = database();
    let mut conn = db.connect();
    // Its row has a value for a column that is not there, until the last change.
    run(
        &mut conn,
        "CREATE TABLE p(a, b, c, d); CREATE TABLE l(x); CREATE VIEW v AS SELECT b AS y FROM p;
        CREATE TRIGGER r BEFORE INSERT ON l BEGIN
        INSERT INTO p(a, b, \"g g\") VALUES (2, new.x, '1'); UPDATE p SET b = 3, \"g g\" = 4; END;",
    );
    let fails = |conn: &mut Conn<'_>| {
        let error = conn.execute("INSERT INTO l VALUES (5)", &[]).unwrap_err();
        assert!(error.to_string().contains("g g"), "{error}");
    };
    fails(&mut conn);
    run(
        &mut conn,
        "ALTER TABLE p RENAME COLUMN c TO e; ALTER TABLE p DROP COLUMN d;
        ALTER TABLE p RENAME TO q; ALTER TABLE q ADD COLUMN f",
    );
    fails(&mut conn);
    // Dropping what it does write to is still refused.
    refused(&mut conn, "ALTER TABLE q DROP COLUMN a", "the trigger r");
    run(&mut conn, "ALTER TABLE q RENAME COLUMN a TO \"g g\"");
    let sql = sql_of(&mut conn, "r");
    assert!(sql.contains("INTO \"q\"(\"g g\", b, \"g g\")"), "{sql}");
    run(&mut conn, "INSERT INTO l VALUES (5)");
    assert_eq!(rows(&mut conn, "SELECT * FROM q"), "4 3 NULL NULL");
    is_sound(&mut conn);
}

/// A column of a view has its name from the table, so it can go with a change.
#[test]
fn a_trigger_keeps_the_column_of_a_view_that_it_writes_to() {
    let db = database();
    let mut conn = db.connect();
    run(&mut conn, "CREATE TABLE p(a, b); CREATE TABLE l(x)");
    run(&mut conn, "CREATE VIEW v AS SELECT * FROM p");
    run(
        &mut conn,
        "CREATE TRIGGER r AFTER INSERT ON l BEGIN INSERT INTO v(a) VALUES (1); END",
    );
    refused(
        &mut conn,
        "ALTER TABLE p RENAME COLUMN a TO z",
        "the trigger r",
    );
    run(&mut conn, "ALTER TABLE p RENAME COLUMN b TO z");
}
