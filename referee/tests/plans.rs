//! Which way the planner takes, beside SQLite's `EXPLAIN QUERY PLAN` of the same query.

use sqldb_referee::results::Table;

mod common;
use common::directory;

const SCHEMA: &[&str] = &[
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, age INT, score REAL)",
    "CREATE INDEX by_age ON users(age)",
    "CREATE INDEX by_lower ON users(lower(name))",
    "CREATE TABLE orders(id INTEGER PRIMARY KEY, user_id INT, amount REAL, state TEXT)",
    "CREATE INDEX by_user ON orders(user_id)",
    "CREATE INDEX by_open ON orders(amount) WHERE state = 'open'",
    "CREATE TABLE tags(name TEXT, user_id INT)",
    "CREATE TABLE pairs(a TEXT, b INT, c, PRIMARY KEY (a, b)) WITHOUT ROWID",
    "CREATE TABLE dated(day INT, kind INT, what TEXT)",
    "CREATE INDEX by_day ON dated(day DESC, kind)",
    "CREATE INDEX by_kind ON dated(kind) WHERE what IS NOT NULL",
];

/// Queries for which both take the same way.
const SAME: &[&str] = &[
    "SELECT name FROM users WHERE id = 1",
    "SELECT name FROM users WHERE id IN (1, 2)",
    "SELECT name FROM users WHERE id > 5",
    "SELECT id FROM users WHERE age BETWEEN 30 AND 33",
    "SELECT name FROM users WHERE age BETWEEN 30 AND 33",
    "SELECT name FROM users WHERE age = 3 AND score > 1",
    "SELECT id, age FROM users ORDER BY age DESC LIMIT 10",
    "SELECT name FROM users ORDER BY id",
    "SELECT name FROM users ORDER BY name",
    "SELECT age, count(*) FROM users GROUP BY age",
    "SELECT score, count(*) FROM users GROUP BY score",
    "SELECT DISTINCT age FROM users",
    "SELECT DISTINCT score FROM users",
    // Equal rows only have to be together, whatever way the index goes.
    "SELECT day, kind, max(what) FROM dated GROUP BY day, kind",
    "SELECT DISTINCT day FROM dated",
    "SELECT day, count(*) FROM dated GROUP BY day ORDER BY day",
    "SELECT day, kind, max(what) FROM dated GROUP BY day, kind ORDER BY count(*)",
    "SELECT sum(score) FROM users",
    "SELECT name FROM users WHERE id = 7 OR age = 2",
    "SELECT name FROM users WHERE id = 7 OR score = 2",
    "SELECT name FROM users WHERE lower(name) = 'x'",
    "SELECT name FROM users WHERE upper(name) = 'X'",
    "SELECT user_id FROM orders WHERE state = 'open' AND amount > 4",
    "SELECT user_id FROM orders WHERE amount > 4",
    "SELECT what FROM dated WHERE kind = 1 AND what > 'x'",
    "SELECT what FROM dated WHERE kind = 1 AND what IS NOT NULL",
    "SELECT what FROM dated WHERE kind = 1",
    "SELECT c FROM pairs WHERE a = 'x' AND b > 2",
    "SELECT c FROM pairs WHERE b = 2",
    "SELECT u.name, o.amount FROM users u JOIN orders o ON o.user_id = u.id WHERE u.id = 9",
    "SELECT sum(o.amount) FROM users u JOIN orders o ON o.user_id = u.id WHERE u.age > 70",
    "SELECT o.amount FROM orders o JOIN users u ON o.user_id = u.id WHERE u.age = 70",
    "SELECT a.user_id FROM tags a JOIN tags b ON a.name = b.name",
    "SELECT a.user_id FROM tags a LEFT JOIN tags b ON a.name = b.name",
    "SELECT u.name, o.state FROM users u LEFT JOIN orders o ON o.user_id = u.id AND o.id = 4",
];

/// A step without what the two only word differently.
fn plain(line: &str) -> Option<String> {
    if line.starts_with("BLOOM FILTER") {
        return None;
    }
    // One reads what it needs from the entry, and goes to the row if that is not all.
    let line = line.replace("COVERING ", "").replace(" LEFT-JOIN", "");
    // SQLite calls a table by the name the query gives it.
    let mut words: Vec<_> = line.split(' ').collect();
    if matches!(words.first(), Some(&("SCAN" | "SEARCH"))) && words.len() > 1 {
        words.remove(1);
    }
    Some(words.join(" "))
}

#[test]
fn both_take_the_same_way() {
    let made: Vec<_> = SCHEMA.iter().map(|sql| (*sql).to_owned()).collect();
    let table = Table::new(&directory("plans"), &made).unwrap();
    let mut differ = Vec::new();
    for sql in SAME {
        let (ours, theirs) = table.plans(sql).unwrap();
        let of = |lines: &[String]| {
            lines
                .iter()
                .filter_map(|line| plain(line))
                .collect::<Vec<_>>()
        };
        // The lines of a sorter come first here, and last there.
        let sorted = |lines: &[String]| {
            let (sorts, mut rest): (Vec<_>, Vec<_>) = of(lines)
                .into_iter()
                .partition(|line| line.starts_with("USE"));
            rest.extend(sorts);
            rest
        };
        if sorted(&ours) != sorted(&theirs) {
            differ.push(format!("{sql}\n  ours:   {ours:?}\n  SQLite: {theirs:?}"));
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// One that SQLite does better: it leaves out a table that cannot change the result.
/// If this fails because ours has one step too, it belongs in `SAME`.
#[test]
fn a_join_for_nothing_is_still_done() {
    let made: Vec<_> = SCHEMA.iter().map(|sql| (*sql).to_owned()).collect();
    let table = Table::new(&directory("plans-unused"), &made).unwrap();
    let sql = "SELECT u.name FROM users u LEFT JOIN orders o ON o.id = u.id";
    let (ours, theirs) = table.plans(sql).unwrap();
    assert_eq!((ours.len(), theirs.len()), (2, 1), "{ours:?} {theirs:?}");
}

#[test]
fn an_entry_that_has_all_is_read_alone_by_both() {
    let made: Vec<_> = SCHEMA.iter().map(|sql| (*sql).to_owned()).collect();
    let table = Table::new(&directory("plans-covering"), &made).unwrap();
    for (sql, covering) in [
        ("SELECT id FROM users WHERE age BETWEEN 30 AND 33", true),
        ("SELECT max(age) FROM users", true),
        ("SELECT age, count(*) FROM users GROUP BY age", true),
        ("SELECT name FROM users WHERE age BETWEEN 30 AND 33", false),
    ] {
        let (ours, theirs) = table.plans(sql).unwrap();
        for lines in [ours, theirs] {
            let found = lines.iter().any(|line| line.contains("COVERING"));
            assert_eq!(found, covering, "{sql}: {lines:?}");
        }
    }
}
