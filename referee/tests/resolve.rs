//! Names in queries, as we and as SQLite read them.

use sqldb_referee::resolve::{Judge, round, summarize, these};

mod common;
use common::directory;

/// Queries that a mistake in the resolver once got wrong, or easily would.
const QUERIES: &str = include_str!("scripts/resolve.sql");

#[test]
fn chosen_queries_mean_the_same() {
    let summary = these(&directory("resolve-chosen"), QUERIES).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    // Or nothing was compared.
    assert!(summary.accepted > 60, "{}", summarize(&summary));
}

#[test]
fn random_queries_mean_the_same() {
    let judge = Judge::new(&directory("resolve-random")).unwrap();
    let mut accepted = 0;
    for seed in 1_000_000..1_000_060 {
        let summary = round(&judge, seed);
        assert_eq!(summary.findings, [], "seed {seed}");
        accepted += summary.accepted;
    }
    assert!(accepted > 3000, "{accepted}");
}
