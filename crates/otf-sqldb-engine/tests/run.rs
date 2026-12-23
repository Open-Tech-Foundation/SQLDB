//! Queries of one table, from the text to the rows. What SQLite answers is compared
//! in `referee/tests/results.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::cell::Cell;
use std::time::Duration;

use otf_sqldb_engine::{
    AllowAll, Error, ErrorKind, Limits, OwnedValue, Planner, Program, QueryLimits, RunLimits,
    Schema, compile, compile_with, resolve,
};
use otf_sqldb_format::{Collation, KeyPart, PageNumber, Value, write_record};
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

/// The numbers 1 to `count` as `a`, half of each as `b` and its text as `c`, with
/// indexes. The entry of row 3 in `gone` leads to no row.
fn indexed(count: i64) -> (Reader<MemoryStorage>, Schema) {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let table = transaction.create_table().unwrap();
    let mut roots = vec![(
        "t",
        "CREATE TABLE t(a INT, b INT, c TEXT, d REAL, id INTEGER PRIMARY KEY)",
        table,
    )];
    for (name, sql) in [
        ("a", "CREATE UNIQUE INDEX a ON t(a)"),
        ("b", "CREATE INDEX b ON t(b, c COLLATE nocase DESC)"),
        ("part", "CREATE INDEX part ON t(d) WHERE a > 1"),
        ("gone", "CREATE INDEX gone ON t(c)"),
        ("nulls", "CREATE INDEX nulls ON t(d)"),
    ] {
        roots.push((name, sql, transaction.create_index().unwrap()));
    }
    for (rowid, (name, sql, root)) in (1..).zip(&roots) {
        let row = write_record(&[
            Value::Text(if *name == "t" { b"table" } else { b"index" }),
            Value::Text(name.as_bytes()),
            Value::Text(b"t"),
            Value::Integer(root.get().into()),
            Value::Text(sql.as_bytes()),
        ]);
        transaction.put_row(PageNumber::MIN, rowid, &row).unwrap();
    }
    for rowid in 1..=count {
        let half = Value::Integer(rowid / 2);
        let text = rowid.to_string();
        let (number, text) = (Value::Integer(rowid), Value::Text(text.as_bytes()));
        let row = write_record(&[number, half, text, Value::Null, Value::Null]);
        transaction.put_row(table, rowid, &row).unwrap();
        let lost = if rowid == 3 {
            Value::Integer(-3)
        } else {
            number
        };
        for (root, values, order) in [
            (
                roots[1].2,
                vec![number, number],
                &[(Collation::Binary, false); 2][..],
            ),
            (
                roots[2].2,
                vec![half, text, number],
                &[
                    (Collation::Binary, false),
                    (Collation::NoCase, true),
                    (Collation::Binary, false),
                ],
            ),
            (
                roots[4].2,
                vec![text, lost],
                &[(Collation::Binary, false); 2],
            ),
            (
                roots[5].2,
                vec![Value::Null, number],
                &[(Collation::Binary, false); 2],
            ),
        ] {
            let key: Vec<_> = values
                .iter()
                .zip(order)
                .map(|(value, (collation, descending))| KeyPart {
                    value: *value,
                    collation: *collation,
                    descending: *descending,
                })
                .collect();
            transaction
                .put_entry(root, &key, &write_record(&values))
                .unwrap();
        }
    }
    transaction.commit().unwrap();
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    (reader, schema)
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

#[test]
fn a_condition_leads_to_its_rows() {
    let database = indexed(3000);
    for (condition, plan, rows) in [
        (
            "id = 70",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
            &["70"][..],
        ),
        (
            "rowid IN (9, '7', 7.0, 7.5, NULL, 'x', 8000)",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
            &["7", "9"],
        ),
        (
            "id > 2998.5",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid>?)",
            &["2999", "3000"],
        ),
        (
            "3 > rowid",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid<?)",
            &["1", "2"],
        ),
        (
            "id BETWEEN 5 AND 6",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)",
            &["5", "6"],
        ),
        (
            "id = 1.5",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
            &[],
        ),
        ("a = '12'", "SEARCH t USING INDEX a (a=?)", &["12"]),
        (
            "likely(a = ?1) AND d IS NULL",
            "SEARCH t USING INDEX a (a=?)",
            &["7"],
        ),
        ("a = NULL", "SEARCH t USING INDEX a (a=?)", &[]),
        ("a IS NULL", "SEARCH t USING INDEX a (a=?)", &[]),
        (
            "a IN (4, 5, 4) AND id > 4",
            "SEARCH t USING INDEX a (a=? AND rowid>?)",
            &["5"],
        ),
        ("a < 3", "SEARCH t USING INDEX a (a<?)", &["1", "2"]),
        // It goes past all the `NULL`s, or to none.
        ("d < 5", "SEARCH t USING INDEX nulls (d<?)", &[]),
        ("d = NULL", "SEARCH t USING INDEX nulls (d=?)", &[]),
        ("d <= NULL", "SEARCH t USING INDEX nulls (d<?)", &[]),
        // The least for a whole key: `b` alone would find two.
        ("b = 10 AND a = 21", "SEARCH t USING INDEX a (a=?)", &["21"]),
        // The larger text comes first.
        ("b = 10", "SEARCH t USING INDEX b (b=?)", &["21", "20"]),
        (
            "b = 10 AND c COLLATE nocase < '21'",
            "SEARCH t USING INDEX b (b=? AND c<?)",
            &["20"],
        ),
        (
            "b = 10 AND c COLLATE nocase >= '21'",
            "SEARCH t USING INDEX b (b=? AND c>?)",
            &["21"],
        ),
        // This collation is not the one of the index.
        (
            "b = 10 AND c < '21' AND c > '1'",
            "SEARCH t USING INDEX b (b=?)",
            &["20"],
        ),
        (
            "b IN (10, 1) AND c COLLATE nocase = '20'",
            "SEARCH t USING INDEX b (b=? AND c=?)",
            &["20"],
        ),
    ] {
        let sql = format!("SELECT id FROM t WHERE {condition}");
        assert_eq!(
            program(&database.1, &sql).unwrap().plan(),
            [plan],
            "{condition}"
        );
        // Far less than it takes to read all of the table.
        let limits = RunLimits {
            steps: Some(300),
            ..RunLimits::default()
        };
        assert_eq!(run(&database, &sql, limits).unwrap(), rows, "{condition}");
    }
}

#[test]
fn what_no_index_can_answer_reads_all_rows() {
    let (_, schema) = indexed(1);
    for condition in [
        "a + 0 = 1",
        "+a = 1",
        "a = b",
        "a = 1 OR b = 2",
        "NOT a = 1",
        "a <> 1",
        "a NOT IN (1, 2)",
        "b NOT BETWEEN 1 AND 2",
        "a IN (1, b)",
        "a IS NOT NULL",
        // In a comparison with a number the texts are numbers.
        "c = CAST(1 AS INT)",
        // It must fail for no row, or not at all.
        "a = (1 LIKE 2 ESCAPE 'long')",
    ] {
        let sql = format!("SELECT 1 FROM t WHERE {condition}");
        let program = program(&schema, &sql).unwrap();
        assert_eq!(program.plan(), ["SCAN t"], "{condition}");
    }
}

#[test]
fn a_statement_can_choose_the_index() {
    let database = indexed(20);
    for (from, plan) in [
        ("t NOT INDEXED WHERE a = 5", "SCAN t"),
        (
            "t NOT INDEXED WHERE a = 5 AND id = 5",
            "SEARCH t USING INTEGER PRIMARY KEY (rowid=?)",
        ),
        ("t INDEXED BY b WHERE a = 5", "SCAN t USING INDEX b"),
        (
            "t INDEXED BY b WHERE a = 5 AND b = 2 AND id = 5",
            "SEARCH t USING INDEX b (b=?)",
        ),
    ] {
        let sql = format!("SELECT id FROM t {from}").replace("t t", "t");
        assert_eq!(program(&database.1, &sql).unwrap().plan(), [plan], "{from}");
        assert_eq!(all(&database, &sql), ["5"], "{from}");
    }
    let error = program(&database.1, "SELECT 1 FROM t INDEXED BY part").unwrap_err();
    assert!(error.to_string().contains("a partial index"), "{error}");
}

#[test]
fn an_entry_without_its_row_is_damage() {
    let database = indexed(5);
    let query = |c: &str| format!("SELECT id FROM t WHERE c = '{c}'");
    assert_eq!(all(&database, &query("2")), ["2"]);
    let error = run(&database, &query("3"), RunLimits::default()).unwrap_err();
    assert!(matches!(error.kind, ErrorKind::Record(_)), "{error}");
    // The table itself is sound.
    let limits = QueryLimits::default();
    let sql = query("3");
    let parsed = parse(&sql, 0, &Options::default()).unwrap().unwrap();
    let resolved = resolve(&parsed, &sql, &database.1, &AllowAll, &limits).unwrap();
    let program = compile_with(&resolved, &limits, Planner { lookups: false }).unwrap();
    let mut rows = program.run(&database.0, &[], RunLimits::default(), None);
    let row = rows
        .next()
        .unwrap()
        .map(|row| row.map(text).collect::<Vec<_>>());
    assert_eq!(row, Some(vec!["3".to_owned()]));
}

#[test]
fn long_lists_are_looked_up_within_the_limits() {
    let database = indexed(100);
    let list = (0..5000)
        .rev()
        .map(|n| (n % 1000).to_string())
        .collect::<Vec<_>>();
    let sql = format!("SELECT count FROM (t) WHERE a IN ({})", list.join(", "));
    let sql = sql.replace("count", "a");
    assert_eq!(all(&database, &sql).len(), 100);
    let steps = RunLimits {
        steps: Some(6000),
        ..RunLimits::default()
    };
    let error = run(&database, &sql, steps).unwrap_err();
    assert_eq!(error.to_string(), "over the limit: instructions run");
}

#[test]
fn values_to_look_up_count_as_memory() {
    let database = indexed(20);
    let sql = "SELECT id FROM t WHERE c IN ('12' || '', '1' || '1', '1' || '2')";
    let limited = |memory| {
        let limits = RunLimits {
            memory,
            ..RunLimits::default()
        };
        run(&database, sql, limits).map_err(|error| error.to_string())
    };
    // Two of the three are left, and what the condition itself calculates.
    assert_eq!(limited(16).unwrap(), ["11", "12"]);
    assert_eq!(limited(9).unwrap_err(), "over the limit: memory");
}

#[test]
fn a_short_row_of_a_table_that_is_an_index_is_found() {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let root = transaction.create_index().unwrap();
    // The row is older than `b`.
    let sql = "CREATE TABLE t(a PRIMARY KEY, b DEFAULT 5) WITHOUT ROWID";
    let schema = write_record(&[
        Value::Text(b"table"),
        Value::Text(b"t"),
        Value::Text(b"t"),
        Value::Integer(root.get().into()),
        Value::Text(sql.as_bytes()),
    ]);
    transaction.put_row(PageNumber::MIN, 1, &schema).unwrap();
    let key = KeyPart {
        value: Value::Integer(1),
        collation: Collation::Binary,
        descending: false,
    };
    let row = write_record(&[Value::Integer(1)]);
    transaction.put_entry(root, &[key], &row).unwrap();
    transaction.commit().unwrap();
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    let sql = "SELECT a, b FROM t WHERE a = 1 AND b = 5";
    let plan = program(&schema, sql).unwrap();
    assert_eq!(plan.plan(), ["SEARCH t USING PRIMARY KEY (a=?)"]);
    assert_eq!(all(&(reader, schema), sql), ["1 5"]);
}
