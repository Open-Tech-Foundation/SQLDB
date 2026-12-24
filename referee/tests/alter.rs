//! `ALTER TABLE` on files with what only SQLite makes so far, beside SQLite's own.

use otf_sqldb::{Database, Options};
use otf_sqldb_os::FileStorage;
use rusqlite::Connection;
use rusqlite::config::DbConfig;

mod common;
use common::{directory, select};

/// What SQLite makes, and what is altered then in both.
const CASES: &[(&str, &str)] = &[
    // Columns that are calculated, and take no place in a row if they are virtual.
    (
        "CREATE TABLE t(a, b AS (a || 'b'), c DEFAULT 5, d AS (c + 1) STORED, e);
         INSERT INTO t(a, c, e) VALUES (1, 2, 3), (4, 5, 6);",
        "ALTER TABLE t DROP COLUMN e; ALTER TABLE t ADD f DEFAULT 'f';
         ALTER TABLE t DROP COLUMN b;
         ALTER TABLE t RENAME c TO \"or\"; ALTER TABLE t DROP COLUMN a;",
    ),
    (
        "CREATE TABLE t(a, b AS (1), c, d AS (c + 1) STORED);
         INSERT INTO t(a, c) VALUES (1, 2), (4, 5);",
        "ALTER TABLE t DROP COLUMN d; ALTER TABLE t DROP COLUMN a;",
    ),
    (
        "CREATE TABLE t(v AS (z * 2), k, z, x, w AS (x), PRIMARY KEY (x, k)) WITHOUT ROWID;
         INSERT INTO t(k, z, x) VALUES (1, 2, 3), (4, 5, 6), (4, 9, 0);",
        "ALTER TABLE t ADD y DEFAULT 7; ALTER TABLE t DROP COLUMN v; ALTER TABLE t DROP COLUMN z;
         ALTER TABLE t DROP COLUMN w; ALTER TABLE t RENAME x TO xx;",
    ),
    // Rows that are older than several columns.
    (
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (2);
         ALTER TABLE t ADD b INT DEFAULT '3'; ALTER TABLE t ADD c TEXT DEFAULT 12345678901234567890;
         INSERT INTO t VALUES (4, 5, 6);",
        "ALTER TABLE t DROP COLUMN a; ALTER TABLE t DROP COLUMN b;",
    ),
    // Strings in double quotes, in each kind of text.
    (
        "CREATE TABLE t(a, b CHECK (b <> \"it's\"), c DEFAULT \"x\");
         CREATE INDEX i ON t(b) WHERE b <> \"no\"\"thing\";
         CREATE VIEW v AS SELECT a, \"str\" AS s FROM t;
         INSERT INTO t(a, b) VALUES (1, 2);",
        "ALTER TABLE t RENAME a TO str; ALTER TABLE t DROP COLUMN c;",
    ),
    (
        "CREATE TABLE t(a, b CHECK (b <> \"it's\"), c); INSERT INTO t VALUES (1, 2, 3);",
        "ALTER TABLE t DROP COLUMN c;",
    ),
    // Names in every kind of quotes.
    (
        "CREATE TABLE [t t](`a`, \"b\", [c], 'd', CHECK ([a] > 0));
         CREATE VIEW v AS SELECT `t t`.\"a\", \"t t\".[b], c, `d` FROM 'main'.\"t t\";
         INSERT INTO [t t] VALUES (1, 2, 3, 4);",
        "ALTER TABLE \"t t\" RENAME a TO x; ALTER TABLE \"t t\" RENAME [d] TO \"y\"\"y\";
         ALTER TABLE [t t] RENAME TO t; ALTER TABLE t ADD CHECK (c = 3);",
    ),
    // A trigger instead of a write to a view, and a window.
    (
        "CREATE TABLE t(a, b);
         CREATE VIEW v AS SELECT a, sum(b) OVER (PARTITION BY a ORDER BY b) AS s FROM t;
         CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN INSERT INTO t(a, b) VALUES (new.a, new.s); END;
         CREATE TRIGGER o AFTER INSERT ON t BEGIN
           INSERT INTO t(a, b) VALUES (new.a, new.b) ON CONFLICT DO NOTHING;
           UPDATE t SET b = excluded.b FROM (SELECT 1 AS b) AS excluded WHERE t.b = new.b; END;",
        "ALTER TABLE t RENAME b TO bb; ALTER TABLE t RENAME TO u;",
    ),
];

#[test]
fn what_sqlite_made_is_altered_the_same_way() {
    let directory = directory("alter");
    for (number, (made, altered)) in CASES.iter().enumerate() {
        let paths = ["theirs", "ours"].map(|name| directory.join(format!("{name}-{number}.db")));
        for path in &paths {
            for end in ["", "-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(format!("{}{end}", path.display()));
            }
            let connection = Connection::open(path).unwrap();
            for config in [
                DbConfig::SQLITE_DBCONFIG_DQS_DDL,
                DbConfig::SQLITE_DBCONFIG_DQS_DML,
            ] {
                connection.set_db_config(config, true).unwrap();
            }
            connection.execute_batch(made).unwrap();
        }
        let theirs = Connection::open(&paths[0]).unwrap();
        theirs.execute_batch(altered).unwrap();
        let storage = FileStorage::open(&paths[1]).unwrap();
        let db = Database::open(storage, Options::default()).unwrap();
        for sql in altered.split(';').filter(|sql| !sql.trim().is_empty()) {
            let done = db.connect().execute_script(sql);
            done.unwrap_or_else(|error| panic!("case {number}: {error}: {sql}"));
        }
        db.close().unwrap();
        let ours = Connection::open(&paths[1]).unwrap();
        let schema = "SELECT type, name, tbl_name,
                replace(replace(sql, ' ', ''), char(10), '') FROM sqlite_schema";
        assert_eq!(select(&ours, schema), select(&theirs, schema), "{number}");
        let mut tables = theirs
            .prepare("SELECT name FROM sqlite_schema WHERE type IN ('table', 'view')")
            .unwrap();
        let tables = tables.query_map([], |row| row.get::<_, String>(0)).unwrap();
        for table in tables.map(Result::unwrap) {
            let rows = format!("SELECT * FROM \"{table}\"");
            assert_eq!(select(&ours, &rows), select(&theirs, &rows), "{number}");
        }
        let check = ours.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0));
        assert_eq!(check.unwrap(), "ok", "{number}");
    }
}
