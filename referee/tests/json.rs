//! `json_each` and `json_tree` beside SQLite.
use sqldb_referee::json::walked;
use sqldb_referee::results::summarize;

mod common;
use common::directory;

#[test]
fn random_json_has_the_rows_that_sqlite_finds() {
    let directory = directory("json-random");
    let (mut answered, mut rows) = (0, 0);
    for seed in 0..40 {
        let found = walked(&directory, seed).unwrap();
        assert!(found.findings.is_empty(), "{}", summarize(&found));
        answered += found.answered;
        rows += found.rows;
    }
    // Most are JSON, and have something in them.
    assert!(answered > 5_000 && rows > 5_000, "{answered}, {rows}");
}
