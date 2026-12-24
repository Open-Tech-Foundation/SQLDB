//! Statements that write, as we and as SQLite run them.

use otf_sqldb::{Database, Mode, Options, params};
use otf_sqldb_os::FileStorage;
use sqldb_referee::writes::{round, summarize, these};

mod common;
use common::directory;

/// Statements that a mistake once got wrong, or easily would.
const WRITES: &str = include_str!("scripts/writes.sql");

#[test]
fn chosen_statements_do_the_same() {
    let summary = these(&directory("writes-chosen"), WRITES).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    assert_eq!(summary.unsupported, 0);
    // Or a comparison ended early.
    assert_eq!(summary.set_aside, 0);
    assert!(summary.ran > 90, "{}", summarize(&summary));
    assert!(summary.refused > 30, "{}", summarize(&summary));
}

#[test]
fn random_statements_do_the_same() {
    let directory = directory("writes-random");
    let (mut changed, mut refused) = (0, 0);
    for seed in 1_000_000..1_000_300 {
        let summary = round(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        assert_eq!(summary.unsupported, 0, "seed {seed}");
        changed += summary.changed;
        refused += summary.refused;
    }
    assert!(changed > 3000, "{changed}");
    assert!(refused > 1000, "{refused}");
}

/// One file, changed in turns.
#[test]
fn a_file_goes_back_and_forth() {
    let path = directory("writes-file").join("shared.db");
    for name in ["shared.db", "shared.db-wal", "shared.db-shm"] {
        let _ = std::fs::remove_file(path.with_file_name(name));
    }
    let theirs = || rusqlite::Connection::open(&path).unwrap();
    let ours = || Database::open(FileStorage::open(&path).unwrap(), Options::default()).unwrap();

    let db = ours();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE person (name TEXT PRIMARY KEY, age INT);
         CREATE INDEX by_age ON person (age);",
    )
    .unwrap();
    let mut tx = conn.begin(Mode::Write).unwrap();
    for (name, age) in [("Ada", 36), ("Grace", 85)] {
        let sql = "INSERT INTO person VALUES (?1, ?2)";
        tx.execute(sql, &params![name, age]).unwrap();
    }
    tx.commit().unwrap();
    // Dropped and not closed, so it is all in the WAL.
    drop(db);

    let sqlite = theirs();
    let null = sqlite.execute("INSERT INTO person VALUES (NULL, 1)", []);
    let null = null.unwrap_err().to_string();
    assert_eq!(null, "NOT NULL constraint failed: person.name");
    let changed = sqlite.execute("UPDATE person SET age = 37 WHERE name = 'Ada'", []);
    assert_eq!(changed.unwrap(), 1);
    sqlite
        .execute_batch(
            "CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, what);
             CREATE TRIGGER leaves AFTER DELETE ON person BEGIN
                 INSERT INTO log (what) VALUES (old.name || ' left'); END",
        )
        .unwrap();
    drop(sqlite);

    let db = ours();
    let mut conn = db.connect();
    let sql = "SELECT name FROM person INDEXED BY by_age WHERE age < ?1";
    let mut rows = conn.query(sql, &params![40]).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().get::<&str>(0).unwrap(), "Ada");
    assert!(rows.next().unwrap().is_none());
    drop(rows);
    conn.execute_script(
        "INSERT INTO log (what) VALUES ('seen'); DROP INDEX by_age;
         INSERT INTO person VALUES ('Eve', 1); DELETE FROM person WHERE name = 'Eve';
         CREATE TRIGGER comes AFTER INSERT ON person BEGIN
             INSERT INTO log (what) VALUES (new.name || ' came'); END",
    )
    .unwrap();
    assert!(db.close().unwrap());

    let sqlite = theirs();
    let one = |sql: &str| sqlite.query_row(sql, [], |row| row.get::<_, String>(0));
    assert_eq!(one("PRAGMA integrity_check").unwrap(), "ok");
    let changed = sqlite.execute("INSERT INTO person VALUES ('Joan', 3)", []);
    assert_eq!(changed.unwrap(), 1);
    let all = "SELECT group_concat(name || age) FROM person";
    assert_eq!(one(all).unwrap(), "Ada37,Grace85,Joan3");
    let log = "SELECT group_concat(id || what) FROM log";
    assert_eq!(one(log).unwrap(), "1seen,2Eve left,3Joan came");
}
