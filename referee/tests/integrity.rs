//! What is found in databases that do not fit together, by us and by SQLite.

use sqldb_referee::integrity::{round, summarize, these};

mod common;
use common::directory;

const CHOSEN: &str = include_str!("scripts/integrity.sql");

#[test]
fn chosen_databases_have_the_same_problems() {
    let summary = these(&directory("integrity-chosen"), CHOSEN).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    let parts = CHOSEN.split("\n\n").count() as u64;
    assert_eq!(summary.databases, parts);
    assert!(summary.problems > 60, "{}", summarize(&summary));
    assert!(summary.keys >= 4, "{}", summarize(&summary));
}

#[test]
fn random_databases_have_the_same_problems() {
    let directory = directory("integrity-random");
    let (mut problems, mut sound, mut keys) = (0, 0, 0);
    for seed in 1_000_000..1_002_000 {
        let summary = round(&directory, seed).unwrap();
        assert!(summary.findings.is_empty(), "{}", summarize(&summary));
        problems += summary.problems;
        sound += summary.sound;
        keys += summary.keys;
    }
    assert!(
        problems > 3000 && sound > 1000 && keys > 200,
        "{problems} {sound} {keys}"
    );
}
