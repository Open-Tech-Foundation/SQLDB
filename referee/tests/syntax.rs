//! Our parser reads what SQLite reads, and as SQLite does.

use sqldb_referee::syntax::{STATEMENTS, compare, connection, round};

#[test]
fn every_kind_of_statement() {
    let connection = connection();
    for sql in STATEMENTS.lines() {
        assert_eq!(compare(&connection, sql), None, "{sql}");
        // Nor does it matter what follows, or how it is spaced.
        for sql in [format!("{sql}\n;"), format!(";; {sql}\n; SELECT 1")] {
            assert_eq!(compare(&connection, &sql), None, "{sql}");
        }
    }
}

/// Which words can be names depends on where they stand.
#[test]
fn every_keyword_in_every_place() {
    let connection = connection();
    let mut words: Vec<&str> = include_str!("../../crates/otf-sqldb-syntax/src/token.rs")
        .lines()
        .filter_map(|line| line.strip_prefix("    ")?.split('"').nth(1))
        .filter(|word| {
            word.len() > 1
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
        })
        .collect();
    words.dedup();
    assert!(words.len() >= 147);
    words.extend(["plain", "\"quoted\"", "'string'", "5", "(", "*"]);
    let mut findings = Vec::new();
    for word in words {
        for place in [
            "SELECT _",
            "SELECT _ FROM t",
            "SELECT _.a FROM t",
            "SELECT a._ FROM t",
            "SELECT _.* FROM t",
            "SELECT _(1)",
            "SELECT _()",
            "SELECT 1 _",
            "SELECT 1 _ FROM t",
            "SELECT 1 AS _",
            "SELECT 1 _ 2",
            "SELECT 1 _ (2)",
            "SELECT (1) _ (2)",
            "SELECT count(*) _ x FROM t",
            "SELECT count(*) _ (x) FROM t",
            "SELECT a COLLATE _ FROM t",
            "SELECT a NOT _ FROM t",
            "SELECT a IS _ FROM t",
            "SELECT a IN _ FROM t",
            "SELECT CAST(a AS _) FROM t",
            "SELECT CAST(a AS int _) FROM t",
            "SELECT * FROM _",
            "SELECT * FROM t _",
            "SELECT * FROM t AS _",
            "SELECT * FROM t _ u",
            "SELECT * FROM t _ JOIN u",
            "SELECT * FROM t LEFT _ JOIN u",
            "SELECT * FROM t LEFT _ u",
            "SELECT * FROM t JOIN u USING (_)",
            "SELECT * FROM t INDEXED BY _",
            "SELECT * FROM t _ 1",
            "SELECT * FROM t ORDER BY a _",
            "SELECT * FROM t ORDER BY a _ b",
            "SELECT * FROM t WINDOW _ AS ()",
            "SELECT * FROM t GROUP BY a _ 1",
            "SELECT sum(a) OVER _ FROM t",
            "SELECT sum(a) OVER (_) FROM t",
            "SELECT sum(a) OVER (_ BY a) FROM t",
            "SELECT sum(a) OVER (ROWS _ PRECEDING) FROM t",
            "SELECT sum(a) OVER (ORDER BY a _ CURRENT ROW) FROM t",
            "WITH _ AS (SELECT 1) SELECT 1",
            "WITH _ x AS (SELECT 1) SELECT 1",
            "WITH x(_) AS (SELECT 1) SELECT 1",
            "WITH x AS _ (SELECT 1) SELECT 1",
            "INSERT INTO _ VALUES (1)",
            "INSERT INTO t(_) VALUES (1)",
            "INSERT INTO t _ VALUES (1)",
            "INSERT OR _ INTO t VALUES (1, 2, 3)",
            "INSERT INTO t AS _ VALUES (1, 2, 3)",
            "INSERT INTO t VALUES (1, 2, 3) ON CONFLICT DO _",
            "UPDATE t SET _ = 1",
            "UPDATE _ SET a = 1",
            "UPDATE t _ SET a = 1",
            "DELETE FROM _",
            "DELETE FROM t _",
            "CREATE TABLE _ (a)",
            "CREATE TABLE n (_)",
            "CREATE TABLE n (_ int)",
            "CREATE TABLE n (a _)",
            "CREATE TABLE n (a _ 1)",
            "CREATE TABLE n (a _ (1))",
            "CREATE TABLE n (a int _)",
            "CREATE TABLE n (a int _ AS (1))",
            "CREATE TABLE n (a DEFAULT _)",
            "CREATE TABLE n (a DEFAULT _ NOT NULL)",
            "CREATE TABLE n (a DEFAULT 1 _)",
            "CREATE TABLE n (a CONSTRAINT _)",
            "CREATE TABLE n (a AS (1) _)",
            "CREATE TABLE n (a) _",
            "CREATE TABLE n (a, _ (a))",
            "CREATE TABLE n (a REFERENCES _)",
            "CREATE TABLE n (a REFERENCES t ON _ CASCADE)",
            "CREATE TABLE n (a REFERENCES t ON DELETE _)",
            "CREATE TABLE n (a REFERENCES t ON DELETE SET _)",
            "CREATE TABLE n (a REFERENCES t MATCH _)",
            "CREATE TABLE n (a UNIQUE ON CONFLICT _)",
            "CREATE VIRTUAL TABLE n USING _",
            "CREATE VIRTUAL TABLE n USING fts5(_)",
            "CREATE _ n",
            "CREATE _ TABLE n (a)",
            "CREATE INDEX _ ON t (a)",
            "CREATE TRIGGER n _ INSERT ON t BEGIN SELECT 1; END",
            "CREATE TRIGGER n _ ON t BEGIN SELECT 1; END",
            "CREATE TRIGGER n INSERT ON t _ BEGIN SELECT 1; END",
            "CREATE TRIGGER n INSERT ON t BEGIN SELECT 1; _",
            "CREATE TRIGGER n INSERT ON t BEGIN _ 1; END",
            "DROP _ t",
            "DROP TABLE _",
            "DROP TABLE IF _ t",
            "ALTER TABLE t _",
            "ALTER TABLE t _ a",
            "ALTER TABLE t RENAME _ TO z",
            "ALTER TABLE t RENAME TO _",
            "ALTER TABLE t ADD _",
            "ALTER TABLE t ADD _ z",
            "ALTER TABLE t DROP _",
            "BEGIN _",
            "COMMIT _",
            "ROLLBACK _",
            "ROLLBACK TO _",
            "SAVEPOINT _",
            "RELEASE _",
            "PRAGMA _",
            "PRAGMA user_version = _",
            "PRAGMA user_version(_)",
            "REINDEX _",
            "ANALYZE _",
            "VACUUM _",
            "EXPLAIN _",
            "EXPLAIN _ PLAN SELECT 1",
            "_",
            "_ 1",
            "_ t",
        ] {
            let sql = place.replace('_', word);
            findings.extend(compare(&connection, &sql).map(|what| format!("{sql}: {what}")));
        }
    }
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn broken_statements_and_what_operators_bind() {
    for seed in 0..40 {
        let (count, findings) = round(seed);
        assert!(count > 600);
        assert_eq!(findings, [], "seed {seed}");
    }
}
