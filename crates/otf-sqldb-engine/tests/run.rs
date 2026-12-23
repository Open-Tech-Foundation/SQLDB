//! Queries of one table, from the text to the rows. What SQLite answers is compared
//! in `referee/tests/results.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::cell::Cell;
use std::time::Duration;

use otf_sqldb_engine::{
    AllowAll, Error, ErrorKind, Limits, OwnedValue, Program, QueryLimits, RunLimits, Schema,
    compile, resolve,
};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage, Reader};
use otf_sqldb_syntax::{Options, parse};

const TABLE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b REAL, \
    c AS (d + d), d AS (e + e), e AS (a + a), f TEXT DEFAULT -9223372036854775809)";

/// A database with that table and these records in it.
fn database(records: &[Vec<u8>]) -> (Reader<MemoryStorage>, Schema) {
    made(TABLE, records)
}

fn made(table: &str, records: &[Vec<u8>]) -> (Reader<MemoryStorage>, Schema) {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let root = transaction.create_table().unwrap();
    let row = write_record(&[
        Value::Text(b"table"),
        Value::Text(b"t"),
        Value::Text(b"t"),
        Value::Integer(root.get().into()),
        Value::Text(table.as_bytes()),
    ]);
    transaction.put_row(PageNumber::MIN, 1, &row).unwrap();
    for (rowid, record) in (1..).zip(records) {
        transaction.put_row(root, rowid, record).unwrap();
    }
    transaction.commit().unwrap();
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    (reader, schema)
}

fn numbers(count: i64) -> (Reader<MemoryStorage>, Schema) {
    let row = |a| write_record(&[Value::Null, Value::Integer(a), Value::Integer(a)]);
    database(&(1..=count).map(row).collect::<Vec<_>>())
}

fn program(schema: &Schema, sql: &str) -> Result<Program, Error> {
    let limits = QueryLimits::default();
    let parsed = parse(sql, 0, &Options::default())?.unwrap();
    compile(&resolve(&parsed, sql, schema, &AllowAll, &limits)?, &limits)
}

fn text(value: &OwnedValue) -> String {
    match value {
        OwnedValue::Null => "NULL".to_owned(),
        OwnedValue::Integer(value) => value.to_string(),
        OwnedValue::Real(value) => format!("{value:?}"),
        OwnedValue::Text(bytes) | OwnedValue::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

fn run(
    (reader, schema): &(Reader<MemoryStorage>, Schema),
    sql: &str,
    limits: RunLimits,
) -> Result<Vec<String>, Error> {
    let program = program(schema, sql)?;
    let given = [OwnedValue::Integer(7)];
    let mut rows = program.run(reader, &given, limits, None);
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(row.map(text).collect::<Vec<_>>().join(" "));
    }
    // It stays at the end.
    assert!(rows.next()?.is_none());
    Ok(found)
}

fn all(database: &(Reader<MemoryStorage>, Schema), sql: &str) -> Vec<String> {
    run(database, sql, RunLimits::default()).unwrap()
}

#[test]
fn rows_come_from_a_table() {
    let database = numbers(3);
    assert_eq!(
        all(&database, "SELECT id, a, b FROM t"),
        ["1 1 1.0", "2 2 2.0", "3 3 3.0"]
    );
    assert_eq!(all(&database, "SELECT a FROM t WHERE a <> 2"), ["1", "3"]);
    assert_eq!(all(&database, "SELECT rowid FROM t WHERE a > 5"), [""; 0]);
    assert_eq!(all(&database, "SELECT name FROM sqlite_schema"), ["t"]);
    assert_eq!(all(&database, "SELECT ?1, ?2"), ["7 NULL"]);
    let both = "VALUES (8), (9) UNION ALL SELECT a FROM t WHERE a < 3";
    assert_eq!(all(&database, both), ["8", "9", "1", "2"]);
    assert_eq!(
        program(&database.1, "SELECT a, 1 AS x FROM t")
            .unwrap()
            .columns(),
        &["a".into(), "x".into()]
    );
}

#[test]
fn limits_count_the_rows_of_all_parts() {
    let database = numbers(4);
    for (sql, expected) in [
        ("SELECT a FROM t LIMIT 2", &["1", "2"][..]),
        ("SELECT a FROM t LIMIT 2 OFFSET 1", &["2", "3"]),
        ("SELECT a FROM t LIMIT 0", &[]),
        ("SELECT a FROM t LIMIT -1 OFFSET 3", &["4"]),
        ("SELECT a FROM t LIMIT 1 OFFSET -5", &["1"]),
        ("SELECT a FROM t LIMIT '2.0'", &["1", "2"]),
        ("SELECT a FROM t WHERE a > 1 LIMIT 1 OFFSET 1", &["3"]),
        (
            "VALUES (8), (9) UNION ALL SELECT a FROM t LIMIT 2 OFFSET 1",
            &["9", "1"],
        ),
    ] {
        assert_eq!(all(&database, sql), expected, "{sql}");
    }
    for limit in ["1.5", "'x'", "NULL", "1 OFFSET NULL"] {
        let sql = format!("SELECT a FROM t LIMIT {limit}");
        let error = run(&database, &sql, RunLimits::default()).unwrap_err();
        assert_eq!(error.to_string(), "datatype mismatch", "{sql}");
    }
}

#[test]
fn generated_columns_are_calculated_for_each_row() {
    let database = numbers(2);
    // Each needs the next, and all are asked for more than once.
    let sql = "SELECT c, d, e, c + d FROM t WHERE c > 0";
    assert_eq!(all(&database, sql), ["8 4 2 12", "16 8 4 24"]);
}

#[test]
fn a_row_from_before_a_column_has_its_default() {
    let long = [
        Value::Null,
        Value::Integer(1),
        Value::Null,
        Value::Text(b"x"),
    ];
    let database = database(&[write_record(&[Value::Null]), write_record(&long)]);
    assert_eq!(
        all(&database, "SELECT a, f FROM t"),
        ["NULL -9223372036854775809", "1 x"]
    );
}

#[test]
fn columns_have_a_collation_even_if_none_is_written() {
    // That of the column on the left goes first.
    let row = [Value::Text(b"A"), Value::Text(b"a")];
    let database = made("CREATE TABLE t(n COLLATE nocase, p)", &[write_record(&row)]);
    let sql = "SELECT n = p, p = n, p = (n || ''), p BETWEEN n AND 'b', 'a' = n FROM t";
    assert_eq!(all(&database, sql), ["1 0 0 1 1"]);
}

#[test]
fn a_damaged_row_is_an_error_only_if_it_is_read() {
    let mut record = write_record(&[Value::Null, Value::Integer(5), Value::Text(b"abc")]);
    record.pop();
    let database = database(&[record]);
    assert_eq!(all(&database, "SELECT id, a FROM t"), ["1 5"]);
    let error = run(&database, "SELECT b FROM t", RunLimits::default()).unwrap_err();
    assert!(matches!(error.kind, ErrorKind::Record(_)), "{error}");
}

#[test]
fn a_statement_uses_no_more_than_it_may() {
    let database = numbers(200);
    let limited =
        |sql: &str, limits: RunLimits| run(&database, sql, limits).map_err(|e| e.to_string());
    let free = RunLimits::default();

    let length = RunLimits { length: 5, ..free };
    assert_eq!(limited("SELECT 'abc' || 'de'", length).unwrap(), ["abcde"]);
    let error = limited("SELECT 'abc' || 'def'", length).unwrap_err();
    assert_eq!(error, "over the limit: the bytes of a value");
    // The row of the schema is longer than that.
    let error = limited("SELECT name FROM sqlite_schema", length).unwrap_err();
    assert_eq!(error, "over the limit: the bytes of a row");

    let memory = RunLimits { memory: 8, ..free };
    // Values that are replaced no longer count.
    let sql = "SELECT 'abc' || a FROM t WHERE 'xy' || a";
    assert_eq!(limited(sql, memory).unwrap(), [""; 0]);
    assert_eq!(
        limited("SELECT a || 'abcd' FROM t LIMIT 3", memory)
            .unwrap()
            .len(),
        3
    );
    let error = limited("SELECT 'abc' || 'd', 'abc' || 'de'", memory).unwrap_err();
    assert_eq!(error, "over the limit: memory");

    // Each reading of a column is a value of its own.
    let read = "SELECT name || '', sql, sql FROM sqlite_schema";
    let twice = RunLimits {
        memory: TABLE.len() * 2,
        ..free
    };
    assert_eq!(limited(read, twice).unwrap_err(), "over the limit: memory");

    let pattern = RunLimits { pattern: 3, ..free };
    assert_eq!(limited("SELECT 'abc' LIKE 'ab%'", pattern).unwrap(), ["1"]);
    let error = limited("SELECT 'abc' LIKE 'abc%'", pattern).unwrap_err();
    assert_eq!(error, "over the limit: the bytes of a pattern");

    let steps = RunLimits {
        steps: Some(500),
        ..free
    };
    assert_eq!(limited("SELECT a FROM t LIMIT 5", steps).unwrap().len(), 5);
    let error = limited("SELECT a FROM t WHERE a < 0", steps).unwrap_err();
    assert_eq!(error, "over the limit: instructions run");
}

#[test]
fn the_host_can_stop_it() {
    let (reader, schema) = numbers(2000);
    // By rows, and in the midst of one long comparison.
    let pattern = format!(
        "SELECT '{}' LIKE '%{}b'",
        "a".repeat(20_000),
        "a".repeat(9_000)
    );
    for sql in ["SELECT a FROM t WHERE a < 0", &pattern] {
        let program = program(&schema, sql).unwrap();
        let asked = Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() == 5
        };
        let mut rows = program.run(&reader, &[], RunLimits::default(), Some(&stop));
        let error = rows.next().map(|_| ()).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Interrupted), "{error}");
        assert_eq!(asked.get(), 5);
        // There are no rows after an error.
        assert!(rows.next().unwrap().is_none());
    }
}

#[test]
fn large_expressions_need_no_stack() {
    let database = numbers(1);
    let deep = format!("SELECT {}a{} FROM t", "(1 + ".repeat(900), ")".repeat(900));
    let sum = std::thread::Builder::new().stack_size(256 << 10);
    let sum = sum.spawn(move || all(&database, &deep)).unwrap();
    assert_eq!(sum.join().unwrap(), ["901"]);
    let database = numbers(1);
    let list = (2..5000)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(
        all(&database, &format!("SELECT a IN ({list}, 1) FROM t")),
        ["1"]
    );
}

#[test]
fn a_program_has_a_largest_size() {
    let (_, schema) = numbers(1);
    let sql = "SELECT a + 1 FROM t";
    let parsed = parse(sql, 0, &Options::default()).unwrap().unwrap();
    let mut limits = QueryLimits::default();
    let resolved = resolve(&parsed, sql, &schema, &AllowAll, &limits).unwrap();
    limits.instructions = 5;
    let error = compile(&resolved, &limits).unwrap_err();
    assert_eq!(
        error.to_string(),
        "over the limit: instructions in the program"
    );
}

#[test]
fn what_is_missing_is_named() {
    let (_, schema) = numbers(1);
    for (sql, what) in [
        ("SELECT a FROM t ORDER BY a", "ORDER BY"),
        ("SELECT DISTINCT a FROM t", "DISTINCT"),
        ("SELECT count(*) FROM t", "aggregates"),
        ("SELECT 1 FROM t GROUP BY a", "GROUP BY"),
        ("SELECT row_number() OVER () FROM t", "window functions"),
        ("SELECT 1 FROM t, t AS u", "joins"),
        ("SELECT 1 FROM (SELECT 1)", "subqueries"),
        ("SELECT EXISTS (SELECT 1)", "subqueries"),
        ("SELECT (1, 2) = (1, 2)", "row values"),
        ("SELECT 1 UNION SELECT 2", "UNION"),
        ("SELECT CURRENT_DATE", "the current time"),
        ("SELECT a -> 1 FROM t", "the function ->()"),
        ("SELECT abs(a) FROM t", "the function abs()"),
        ("DELETE FROM t", "statements that write"),
    ] {
        let error = program(&schema, sql).unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Unsupported(_)),
            "{sql}: {error}"
        );
        assert!(error.to_string().contains(what), "{sql}: {error}");
    }
}
