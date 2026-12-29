//! Queries whose speed depends on the planner, on SQLDB and on SQLite, with the plan of
//! each: `tsr bench:planner`.
//!
//! Both read the same file, which SQLite made, and prepare each query afresh. The
//! engines take turns, and each figure is the middle of the rounds.

use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use otf_sqldb::{Connection, Database, Options};
use otf_sqldb_os::FileStorage;
use sqldb_referee::results::Table;

const SCHEMA: &[&str] = &[
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER NOT NULL, \
     score REAL NOT NULL)",
    "CREATE INDEX users_age ON users(age)",
    "CREATE INDEX users_lower ON users(lower(name))",
    "CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), \
     amount REAL NOT NULL, state TEXT NOT NULL)",
    "CREATE INDEX orders_user ON orders(user_id)",
    "CREATE INDEX orders_open ON orders(amount) WHERE state = 'open'",
    "CREATE TABLE tags(name TEXT NOT NULL, user_id INTEGER NOT NULL)",
];

/// How long a query is repeated in each round, in milliseconds.
const ROUND: u64 = 150;

const ROWS: &[&str] = &[
    "INSERT INTO users WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100000) \
     SELECT i, 'User-' || i, i % 80, (i % 1000) / 10.0 FROM n",
    "INSERT INTO orders WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300000) \
     SELECT i, i % 100000 + 1, (i % 500) / 10.0, iif(i % 100, 'done', 'open') FROM n",
    "INSERT INTO tags WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) \
     SELECT 'tag-' || i, i * 7 FROM n",
];

const QUERIES: &[(&str, &str)] = &[
    (
        "a row by its id",
        "SELECT name, age FROM users WHERE id = 7919",
    ),
    (
        "ids from a list",
        "SELECT name FROM users WHERE id IN (5, 500, 5000, 50000)",
    ),
    (
        "an index range, only its columns",
        "SELECT id FROM users WHERE age BETWEEN 30 AND 33",
    ),
    (
        "an index range, other columns",
        "SELECT name FROM users WHERE age BETWEEN 30 AND 33",
    ),
    (
        "the first of an order",
        "SELECT id, age FROM users ORDER BY age DESC LIMIT 10",
    ),
    ("the least and the greatest", "SELECT max(age) FROM users"),
    ("how many", "SELECT count(*) FROM users"),
    (
        "how many of each",
        "SELECT age, count(*) FROM users GROUP BY age",
    ),
    ("each once", "SELECT DISTINCT age FROM users"),
    (
        "all rows, added up",
        "SELECT count(*), sum(score), avg(age) FROM users",
    ),
    (
        "one or the other",
        "SELECT name FROM users WHERE id = 77 OR age = 200",
    ),
    (
        "an index of an expression",
        "SELECT id FROM users WHERE lower(name) = 'user-4711'",
    ),
    (
        "a partial index",
        "SELECT id FROM orders WHERE state = 'open' AND amount > 49.0",
    ),
    (
        "a join by an index",
        "SELECT count(*), sum(o.amount) FROM users u JOIN orders o ON o.user_id = u.id \
         WHERE u.age > 70",
    ),
    (
        "a join of a few rows",
        "SELECT u.name, o.amount FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id = 99",
    ),
    (
        "a join without an index",
        "SELECT count(*) FROM tags a JOIN tags b ON a.name = b.name",
    ),
    (
        "a subquery for each row",
        "SELECT u.id, (SELECT count(*) FROM orders o WHERE o.user_id = u.id) FROM users u \
         WHERE u.age = 5",
    ),
];

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// How often it runs in a second, and how many rows it gives.
fn rate(
    mut run: impl FnMut() -> Result<u64, String>,
    time: Duration,
) -> Result<(f64, u64), String> {
    let start = Instant::now();
    let mut times = 0_u32;
    loop {
        let rows = run()?;
        times += 1;
        let spent = start.elapsed();
        if spent >= time {
            return Ok((f64::from(times) / spent.as_secs_f64(), rows));
        }
    }
}

fn ours(connection: &mut Connection<'_, FileStorage>, sql: &str) -> Result<u64, String> {
    let mut rows = connection.query(sql, &[]).map_err(text)?;
    let mut count = 0;
    while rows.next().map_err(text)?.is_some() {
        count += 1;
    }
    Ok(count)
}

fn theirs(connection: &rusqlite::Connection, sql: &str) -> Result<u64, String> {
    let mut statement = connection.prepare(sql).map_err(text)?;
    let mut rows = statement.raw_query();
    let mut count = 0;
    while rows.next().map_err(text)?.is_some() {
        count += 1;
    }
    Ok(count)
}

fn middle(mut runs: Vec<f64>) -> f64 {
    runs.sort_by(f64::total_cmp);
    runs[runs.len() / 2]
}

fn main() -> Result<(), String> {
    let mut arguments = std::env::args().skip(1);
    let folder = arguments.next().unwrap_or("../target/bench".into());
    // Only the queries whose description has this in it, if it is given.
    let only = arguments.next().unwrap_or_default();
    let folder = Path::new(&folder);
    std::fs::create_dir_all(folder).map_err(text)?;
    let made: Vec<_> = SCHEMA.iter().map(|sql| (*sql).to_owned()).collect();
    let plans = Table::new(folder, &made)?;

    // Both have to have the file for themselves, so each has its own.
    let path = |name: &str| folder.join(format!("planner-{name}.db"));
    let _ = std::fs::remove_file(path("sqlite"));
    let sqlite = rusqlite::Connection::open(path("sqlite")).map_err(text)?;
    sqlite
        .execute_batch("PRAGMA synchronous = OFF; PRAGMA cache_size = -64000; BEGIN")
        .map_err(text)?;
    for sql in SCHEMA.iter().chain(ROWS) {
        sqlite.execute_batch(sql).map_err(text)?;
    }
    sqlite.execute_batch("COMMIT").map_err(text)?;
    std::fs::copy(path("sqlite"), path("sqldb")).map_err(text)?;
    let storage = FileStorage::open(path("sqldb")).map_err(text)?;
    let mut options = Options::default();
    options.storage.cache = 64_000 << 10;
    let database = Database::open(storage, options).map_err(text)?;
    let mut sqldb = database.connect();

    let mut table = String::from("| Query | SQLite | SQLDB | Ratio |\n|---|---:|---:|---:|\n");
    let mut ways = String::new();
    for (what, sql) in QUERIES.iter().filter(|(what, _)| what.contains(&only)) {
        let (mut one, mut two) = (Vec::new(), Vec::new());
        for _ in 0..3 {
            let time = Duration::from_millis(ROUND);
            let (rate_one, rows_one) = rate(|| theirs(&sqlite, sql), time)?;
            let (rate_two, rows_two) = rate(|| ours(&mut sqldb, sql), time)?;
            if rows_one != rows_two {
                return Err(format!("{sql}: {rows_two} rows, and SQLite has {rows_one}"));
            }
            one.push(rate_one);
            two.push(rate_two);
        }
        let (one, two) = (middle(one), middle(two));
        let _ = writeln!(table, "| {what} | {one:.0} | {two:.0} | {:.3} |", two / one);
        let (us, them) = plans.plans(sql)?;
        let _ = writeln!(
            ways,
            "{sql}\n  SQLite: {}\n  SQLDB:  {}",
            them.join("; "),
            us.join("; ")
        );
    }
    println!("Times each query runs in a second:\n\n{table}\n{ways}");
    Ok(())
}
