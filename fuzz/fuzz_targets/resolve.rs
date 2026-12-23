//! Names in any query on a schema with shared names and views of views.
#![no_main]

use std::cell::Cell;
use std::sync::LazyLock;
use std::time::Duration;

use libfuzzer_sys::fuzz_target;
use otf_sqldb_engine::{Access, Limits, QueryLimits, Schema, resolve};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, parse};

const SQL: &[(&str, &str, &str)] = &[
    ("table", "t", "CREATE TABLE t(a INTEGER, b TEXT COLLATE nocase, c REAL)"),
    ("table", "u", "CREATE TABLE u(a TEXT, d, b BLOB)"),
    ("table", "p", "CREATE TABLE p(id INTEGER PRIMARY KEY, a NUMERIC, e)"),
    ("view", "v", "CREATE VIEW v AS SELECT a, b AS z, a + 1, \"x y\" FROM t"),
    ("view", "w", "CREATE VIEW w(x, a) AS SELECT z, count(*) FROM v GROUP BY z"),
    ("view", "j", "CREATE VIEW j AS SELECT * FROM t NATURAL FULL JOIN (u JOIN p USING (a))"),
    ("view", "s", "CREATE VIEW s AS SELECT * FROM s"),
];

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    for (place, (kind, name, sql)) in SQL.iter().enumerate() {
        let root = match *kind {
            "table" => i64::from(transaction.create_table().unwrap().get()),
            _ => 0,
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Integer(root),
            Value::Text(sql.as_bytes()),
        ]);
        transaction
            .put_row(PageNumber::MIN, place as i64, &record)
            .unwrap();
    }
    Schema::read(&*transaction, 4, Limits::default(), &Options::default()).unwrap()
});

fuzz_target!(|bytes: &[u8]| {
    let Ok(sql) = std::str::from_utf8(bytes) else {
        return;
    };
    let Ok(Some(parsed)) = parse(sql, 0, &Options::untrusted()) else {
        return;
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
            return;
        }
    };
    for query in resolved.queries() {
        for (_, part) in &query.parts {
            assert_eq!(part.columns().len(), query.columns.len());
        }
    }
    let width = resolved.root().map_or(0, |query| query.columns.len());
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
});
