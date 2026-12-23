//! The results of queries, as we and as SQLite give them.

use sqldb_referee::results::{round, summarize, these};

mod common;
use common::directory;

/// Queries that a mistake once got wrong, or easily would.
const QUERIES: &str = include_str!("scripts/results.sql");

#[test]
fn chosen_queries_give_the_same() {
    let summary = these(&directory("results-chosen"), QUERIES).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    // Or nothing was compared.
    assert!(summary.answered > 42, "{}", summarize(&summary));
    assert_eq!(summary.unsupported, 0);
}

#[test]
fn random_queries_give_the_same() {
    let directory = directory("results-random");
    let mut rows = 0;
    for seed in 1_000_000..1_000_050 {
        let summary = round(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        rows += summary.rows;
    }
    assert!(rows > 20_000, "{rows}");
}
