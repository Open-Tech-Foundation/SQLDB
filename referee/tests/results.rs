//! The results of queries, as we and as SQLite give them.

use sqldb_referee::results::{joined, round, summarize, these};

mod common;
use common::directory;

/// Queries that a mistake once got wrong, or easily would.
const QUERIES: &str = include_str!("scripts/results.sql");
/// The same for several tables, and queries in queries.
const JOINS: &str = include_str!("scripts/joins.sql");

#[test]
fn chosen_queries_give_the_same() {
    let summary = these(&directory("results-chosen"), QUERIES).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    // Or nothing was compared.
    assert!(summary.answered > 85, "{}", summarize(&summary));
    assert_eq!(summary.unsupported, 0);
}

#[test]
fn random_queries_give_the_same() {
    let directory = directory("results-random");
    let (mut rows, mut searched) = (0, 0);
    for seed in 1_000_000..1_000_050 {
        let summary = round(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        rows += summary.rows;
        searched += summary.searched;
    }
    assert!(rows > 10_000, "{rows}");
    assert!(searched > 1000, "{searched}");
}

#[test]
fn chosen_joins_give_the_same() {
    let summary = these(&directory("results-joins"), JOINS).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    assert_eq!(summary.answered, summary.queries);
    assert!(summary.answered > 60, "{}", summarize(&summary));
}

#[test]
fn random_joins_give_the_same() {
    let directory = directory("results-joined");
    let (mut rows, mut searched) = (0, 0);
    for seed in 1_000_000..1_000_030 {
        let summary = joined(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        assert_eq!(summary.unsupported, 0, "seed {seed}");
        rows += summary.rows;
        searched += summary.searched;
    }
    assert!(rows > 3000, "{rows}");
    assert!(searched > 500, "{searched}");
}
