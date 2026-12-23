//! Statements that write, as we and as SQLite run them.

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
