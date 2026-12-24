//! The results of queries, as we and as SQLite give them.

use std::collections::BTreeMap;

use otf_sqldb::{Database, MemoryStorage, Options, Value, params};
use otf_sqldb_sim::Rng;
use rusqlite::Connection;
use sqldb_referee::functions;
use sqldb_referee::results::{called, joined, listed, round, summarize, these};

mod common;
use common::directory;

/// Queries that a mistake once got wrong, or easily would.
const QUERIES: &str = include_str!("scripts/results.sql");
/// The same for several tables, and queries in queries.
const JOINS: &str = include_str!("scripts/joins.sql");
/// The same for what describes the schema.
const LISTINGS: &str = include_str!("scripts/listings.sql");

#[test]
fn chosen_queries_give_the_same() {
    let summary = these(&directory("results-chosen"), QUERIES).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    // Or nothing was compared.
    assert!(summary.answered > 115, "{}", summarize(&summary));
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

#[test]
fn chosen_listings_are_the_same() {
    let summary = these(&directory("results-listings"), LISTINGS).unwrap();
    assert!(summary.findings.is_empty(), "{}", summarize(&summary));
    // The other two ask for the columns of a view that makes no sense.
    assert_eq!(summary.answered, summary.queries - 2);
    assert!(summary.answered > 39, "{}", summarize(&summary));
}

#[test]
fn random_listings_are_the_same() {
    let directory = directory("results-listed");
    let (mut rows, mut answered) = (0, 0);
    for seed in 1_000_000..1_000_040 {
        let summary = listed(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        assert_eq!(summary.unsupported, 0, "seed {seed}");
        rows += summary.rows;
        answered += summary.answered;
    }
    assert!(rows > 8000, "{rows}");
    assert_eq!(answered, 440);
}

#[test]
fn random_calls_give_the_same() {
    let directory = directory("results-called");
    let mut answered = 0;
    for seed in 1_000_000..1_000_030 {
        let summary = called(&directory, seed).unwrap();
        assert_eq!(summary.findings, [], "seed {seed}");
        assert_eq!(summary.unsupported, 0, "seed {seed}");
        answered += summary.answered;
    }
    assert!(answered > 25_000, "{answered}");
}

/// Or the comparison would only show that both give `NULL`.
#[test]
fn random_calls_mean_something() {
    let sqlite = Connection::open_in_memory().unwrap();
    let mut rng = Rng::new(1);
    let mut seen = BTreeMap::<String, (u32, u32)>::new();
    for _ in 0..40_000 {
        let call = functions::call(&mut rng, &mut |_| "1".to_owned());
        let name = call.split('(').next().unwrap().to_owned();
        let sql = format!("SELECT ({call}) IS NOT NULL");
        let found = sqlite.query_row(&sql, [], |row| row.get::<_, bool>(0));
        let (all, some) = seen.entry(name).or_default();
        *all += 1;
        *some += u32::from(found.unwrap_or(false));
    }
    assert!(seen.len() > 55, "{}", seen.len());
    for (name, (all, some)) in seen {
        assert!(some * 8 > all, "{name}: {some} of {all}");
    }
}

/// Ours are those of Rust, SQLite's those of the C library.
#[test]
fn hyperbolic_functions_are_near() {
    let sqlite = Connection::open_in_memory().unwrap();
    let db = Database::open(MemoryStorage::default(), Options::default()).unwrap();
    let mut conn = db.connect();
    let mut rng = Rng::new(1);
    let mut compared = 0;
    for name in ["asinh", "acosh", "atanh"] {
        for _ in 0..2000 {
            let size = 10_f64.powi(i32::try_from(rng.below(12)).unwrap() - 6);
            let unit = f64::from(u32::try_from(rng.bits() >> 32).unwrap()) / f64::from(u32::MAX);
            let x = (unit - 0.5) * size;
            let sql = format!("SELECT {name}(?1)");
            let theirs: Option<f64> = sqlite.query_row(&sql, [x], |row| row.get(0)).unwrap();
            let mut rows = conn.query(&sql, &params![x]).unwrap();
            let ours = rows.next().unwrap().unwrap().values().next().cloned();
            match (ours, theirs) {
                (Some(Value::Null), None) => {}
                (Some(Value::Real(ours)), Some(theirs)) => {
                    // They lose digits near 0 and 1, each its own way.
                    let near = theirs.abs() * 1e-12 + 1e-15;
                    assert!(
                        (ours - theirs).abs() <= near,
                        "{name}({x}): {ours} {theirs}"
                    );
                    compared += 1;
                }
                other => panic!("{name}({x}): {other:?}"),
            }
        }
    }
    assert!(compared > 2500, "{compared}");
}

/// Ours is asked between two of theirs, until those agree.
#[test]
fn now_is_now() {
    let sqlite = Connection::open_in_memory().unwrap();
    let db = Database::open(MemoryStorage::default(), Options::default()).unwrap();
    let mut conn = db.connect();
    for sql in [
        "SELECT CURRENT_TIMESTAMP || date() || CURRENT_TIME || CURRENT_DATE",
        "SELECT datetime('now', 'start of day', '-1 month') || strftime('%s')",
        "SELECT typeof(julianday()) || typeof(unixepoch()) || typeof(unixepoch('subsec'))",
    ] {
        let theirs = || {
            sqlite
                .query_row(sql, [], |row| row.get::<_, String>(0))
                .unwrap()
        };
        let same = (0..20).any(|_| {
            let before = theirs();
            let mut rows = conn.query(sql, &[]).unwrap();
            let ours = rows.next().unwrap().unwrap().get::<String>(0).unwrap();
            assert!(ours >= before && ours <= theirs(), "{ours} {before}");
            before == theirs()
        });
        assert!(same);
    }
}
