//! Names in any statement on a schema with shared names, views of views, and
//! triggers that set each other off.
//!
//! An input reaches this if the names of a statement are found.
#![no_main]

use std::cell::Cell;
use std::sync::LazyLock;
use std::time::Duration;

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use otf_sqldb_engine::{Access, Limits, QueryLimits, Schema, resolve};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_fuzz::{count, text};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, parse};

/// The kind, the name, the table, and the SQL.
const SQL: &[(&str, &str, &str, &str)] = &[
    (
        "table",
        "t",
        "t",
        "CREATE TABLE t(a INTEGER, b TEXT COLLATE nocase, c REAL)",
    ),
    ("table", "u", "u", "CREATE TABLE u(a TEXT, d, b BLOB)"),
    (
        "table",
        "p",
        "p",
        "CREATE TABLE p(id INTEGER PRIMARY KEY, a NUMERIC, e)",
    ),
    (
        "table",
        "g",
        "g",
        "CREATE TABLE g(id INTEGER PRIMARY KEY, a DEFAULT (1 + 1) CHECK (a > 0), \
        b, c AS (a + 1), d AS (c || b) STORED)",
    ),
    ("table", "o", "o", "CREATE TABLE o(a, b AS (c), c AS (b))"),
    (
        "index",
        "gab",
        "g",
        "CREATE UNIQUE INDEX gab ON g(a, b COLLATE nocase)",
    ),
    (
        "index",
        "gl",
        "g",
        "CREATE UNIQUE INDEX gl ON g(lower(b)) WHERE a > 1",
    ),
    (
        "view",
        "v",
        "v",
        "CREATE VIEW v AS SELECT a, b AS z, a + 1, \"x y\" FROM t",
    ),
    (
        "view",
        "w",
        "w",
        "CREATE VIEW w(x, a) AS SELECT z, count(*) FROM v GROUP BY z",
    ),
    (
        "view",
        "j",
        "j",
        "CREATE VIEW j AS SELECT * FROM t NATURAL FULL JOIN (u JOIN p USING (a))",
    ),
    ("view", "s", "s", "CREATE VIEW s AS SELECT * FROM s"),
    (
        "trigger",
        "ti",
        "t",
        "CREATE TRIGGER ti AFTER INSERT ON t WHEN new.a > 1 BEGIN \
        UPDATE t SET b = new.c WHERE rowid = new.rowid; SELECT * FROM w; END",
    ),
    (
        "trigger",
        "tu",
        "t",
        "CREATE TRIGGER tu BEFORE UPDATE OF b ON t BEGIN \
        INSERT INTO t(a) VALUES (old.a) ON CONFLICT DO NOTHING; DELETE FROM v; END",
    ),
    (
        "trigger",
        "vd",
        "v",
        "CREATE TRIGGER vd INSTEAD OF DELETE ON v BEGIN \
        SELECT RAISE(ABORT, 'no') FROM g WHERE a = old.z; END",
    ),
    (
        "trigger",
        "ud",
        "u",
        "CREATE TRIGGER ud AFTER DELETE ON u BEGIN SELECT new.a; END",
    ),
];

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    for (place, (kind, name, table, sql)) in SQL.iter().enumerate() {
        let root = match *kind {
            "table" => i64::from(transaction.create_table().unwrap().get()),
            "index" => i64::from(transaction.create_index().unwrap().get()),
            _ => 0,
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(table.as_bytes()),
            Value::Integer(root),
            Value::Text(sql.as_bytes()),
        ]);
        transaction
            .put_row(PageNumber::MIN, place as i64, &record)
            .unwrap();
    }
    Schema::read(&*transaction, 4, Limits::default(), &Options::default()).unwrap()
});

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fuzz_mutator!(|data: &mut [u8], size: usize, most: usize, seed: u32| {
    text::mutate(data, size, most, seed, 0, &text::SQL)
});

fn run(bytes: &[u8]) -> bool {
    let Ok(sql) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(Some(parsed)) = parse(sql, 0, &Options::untrusted()) else {
        return false;
    };
    let limits = QueryLimits::untrusted();
    let asked = Cell::new(0_u32);
    let count = |_: &Access<'_>| {
        asked.set(asked.get() + 1);
        true
    };
    let resolved = match resolve(&parsed, sql, &SCHEMA, &count, &limits) {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = error.to_string();
            return false;
        }
    };
    for query in resolved.queries() {
        for (_, part) in &query.parts {
            assert_eq!(part.columns().len(), query.columns.len());
        }
    }
    let returning = resolved
        .root_write()
        .and_then(|write| write.returning.as_ref());
    let returned = returning.map_or(0, |returning| returning.columns.len());
    let width = resolved
        .root()
        .map_or(returned, |query| query.columns.len());
    assert_eq!(resolved.names().len(), width);
    // What the last question decides must decide the query.
    let last = asked.get();
    if last > 0 {
        asked.set(0);
        let refuse = |_: &Access<'_>| {
            asked.set(asked.get() + 1);
            asked.get() != last
        };
        assert!(resolve(&parsed, sql, &SCHEMA, &refuse, &limits).is_err());
    }
    true
}
