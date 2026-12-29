//! Queries, from the text to the rows. What SQLite answers is compared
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
        found.push(row.iter().map(text).collect::<Vec<_>>().join(" "));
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
fn windows_count_as_memory_and_work() {
    let database = numbers(2000);
    let free = RunLimits::default();
    let sql = "SELECT sum(a) OVER (ORDER BY a ROWS 3 PRECEDING) FROM t";
    assert_eq!(run(&database, sql, free).unwrap().len(), 2000);
    let memory = RunLimits {
        memory: 10_000,
        ..free
    };
    let error = run(&database, sql, memory).unwrap_err().to_string();
    assert!(error.contains("over the limit: "), "{error}");

    // With a second window the rows are there twice for a while.
    let least = |sql: &str| {
        let (mut low, mut high) = (0, 16 << 20);
        while high - low > 1000 {
            let memory = (low + high) / 2;
            match run(&database, sql, RunLimits { memory, ..free }) {
                Ok(_) => high = memory,
                Err(_) => low = memory,
            }
        }
        high
    };
    let one = least("SELECT row_number() OVER (ORDER BY a), a, a + 1 FROM t");
    let two =
        least("SELECT row_number() OVER (ORDER BY a), row_number() OVER (ORDER BY -a) FROM t");
    assert!(two > one + one / 2, "{one}, {two}");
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
            plan_without_covering(&database.1, &sql),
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

/// The plan if an index alone is never enough.
fn plan_without_covering(schema: &Schema, sql: &str) -> Vec<String> {
    let covering = false;
    let planner = Planner {
        covering,
        ..Planner::FULL
    };
    plan_with(schema, sql, planner)
}

fn plan_with(schema: &Schema, sql: &str, planner: Planner) -> Vec<String> {
    let limits = QueryLimits::default();
    let parsed = parse(sql, 0, &Options::default()).unwrap().unwrap();
    let resolved = resolve(&parsed, sql, schema, &AllowAll, &limits).unwrap();
    let program = compile_with(&resolved, &limits, planner).unwrap();
    program.plan().to_vec()
}

#[test]
fn an_index_with_all_that_is_needed_is_read_alone() {
    let database = indexed(20);
    for (sql, plan, rows) in [
        (
            "SELECT id FROM t WHERE a = 5",
            "SEARCH t USING COVERING INDEX a (a=?)",
            &["5"][..],
        ),
        // Row 3 has the wrong number in that index, and the table is not asked.
        (
            "SELECT id FROM t WHERE c = '3'",
            "SEARCH t USING COVERING INDEX gone (c=?)",
            &["-3"],
        ),
        (
            "SELECT b, c, rowid FROM t WHERE b = 1",
            "SEARCH t USING COVERING INDEX b (b=?)",
            &["1 3 3", "1 2 2"],
        ),
        // This needs the row.
        (
            "SELECT b FROM t WHERE a = 5",
            "SEARCH t USING INDEX a (a=?)",
            &["2"],
        ),
        // What is not in the condition counts too.
        (
            "SELECT id FROM t WHERE a = 5 ORDER BY b",
            "SEARCH t USING INDEX a (a=?)",
            &["5"],
        ),
        (
            "SELECT count(d) FROM t",
            "SCAN t USING COVERING INDEX nulls",
            &["0"],
        ),
        (
            "SELECT count(*) FROM t",
            "SCAN t USING COVERING INDEX a",
            &["20"],
        ),
        (
            "SELECT count(*) + 1 FROM t HAVING count(*) > 20",
            "SCAN t USING COVERING INDEX a",
            &[],
        ),
        (
            "SELECT count(*) FROM t WHERE a > 5",
            "SEARCH t USING COVERING INDEX a (a>?)",
            &["15"],
        ),
        (
            "SELECT count(*), b FROM t NOT INDEXED LIMIT 0",
            "SCAN t",
            &[],
        ),
    ] {
        let program = program(&database.1, sql).unwrap();
        assert_eq!(
            program.plan().first().map(String::as_str),
            Some(plan),
            "{sql}"
        );
        assert_eq!(all(&database, sql), rows, "{sql}");
    }
}

#[test]
fn groups_and_rows_that_repeat_are_found_by_an_order() {
    let database = indexed(40);
    let by_group = "USE TEMP B-TREE FOR GROUP BY";
    let by_order = "USE TEMP B-TREE FOR ORDER BY";
    let by_row = "USE TEMP B-TREE FOR DISTINCT";
    for (sql, plans) in [
        ("SELECT b, count(*) FROM t GROUP BY b", &[][..]),
        ("SELECT b, max(a) FROM t GROUP BY b ORDER BY b LIMIT 3", &[]),
        (
            "SELECT b, count(*) FROM t GROUP BY b ORDER BY b DESC",
            &[by_order],
        ),
        (
            "SELECT b, count(*) FROM t GROUP BY b ORDER BY count(*), b",
            &[by_order],
        ),
        (
            "SELECT b, c FROM t WHERE b = 3 GROUP BY c COLLATE nocase",
            &[],
        ),
        ("SELECT b + 0, count(*) FROM t GROUP BY b + 0", &[by_group]),
        // Its order is another collation's.
        (
            "SELECT c, count(*) FROM t GROUP BY c COLLATE nocase",
            &[by_group],
        ),
        ("SELECT DISTINCT b FROM t", &[]),
        ("SELECT DISTINCT b, 1 FROM t", &[]),
        ("SELECT DISTINCT b FROM t ORDER BY b DESC", &[]),
        ("SELECT DISTINCT b % 2 FROM t", &[by_row]),
        // Rows with the same `b` can be apart.
        ("SELECT DISTINCT b FROM t ORDER BY a", &[by_row]),
        // Many rows can have no `a`, though it is unique.
        (
            "SELECT DISTINCT b FROM t ORDER BY a, b",
            &[by_order, by_row],
        ),
        ("SELECT DISTINCT a, b FROM t ORDER BY a", &[by_row]),
        (
            "SELECT DISTINCT b, b FROM t ORDER BY d, b",
            &[by_order, by_row],
        ),
        (
            "SELECT b, count(*) FROM t GROUP BY b ORDER BY b, count(*) DESC",
            &[],
        ),
    ] {
        let program = program(&database.1, sql).unwrap();
        let trees = program.plan().iter().filter(|line| line.starts_with("USE"));
        assert_eq!(trees.collect::<Vec<_>>(), plans, "{sql}");
        let mut found = all(&database, sql);
        let mut plain = all_with(&database, sql, Planner::PLAIN);
        if !sql.contains("ORDER BY") {
            found.sort();
            plain.sort();
        }
        assert_eq!(found, plain, "{sql}");
    }
}

/// The rows of a query with another planner.
fn all_with(
    database: &(Reader<MemoryStorage>, Schema),
    sql: &str,
    planner: Planner,
) -> Vec<String> {
    let limits = QueryLimits::default();
    let parsed = parse(sql, 0, &Options::default()).unwrap().unwrap();
    let resolved = resolve(&parsed, sql, &database.1, &AllowAll, &limits).unwrap();
    let program = compile_with(&resolved, &limits, planner).unwrap();
    let mut rows = program.run(&database.0, &[], RunLimits::default(), None);
    let mut found = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        found.push(row.iter().map(text).collect::<Vec<_>>().join(" "));
    }
    found
}

#[test]
fn what_no_index_can_answer_reads_all_rows() {
    let (_, schema) = indexed(1);
    for condition in [
        "a + 0 = 1",
        "+a = 1",
        "a = b",
        "a = 1 OR b + 0 = 2",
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
        assert_eq!(
            plan_without_covering(&schema, &sql),
            ["SCAN t"],
            "{condition}"
        );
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
    assert_eq!(error.to_string(), "no query solution");
}

#[test]
fn an_entry_without_its_row_is_damage() {
    let database = indexed(5);
    let query = |c: &str| format!("SELECT a FROM t WHERE c = '{c}'");
    assert_eq!(all(&database, &query("2")), ["2"]);
    let error = run(&database, &query("3"), RunLimits::default()).unwrap_err();
    assert!(matches!(error.kind, ErrorKind::Record(_)), "{error}");
    // The table itself is sound.
    let limits = QueryLimits::default();
    let sql = query("3");
    let parsed = parse(&sql, 0, &Options::default()).unwrap().unwrap();
    let resolved = resolve(&parsed, &sql, &database.1, &AllowAll, &limits).unwrap();
    let program = compile_with(&resolved, &limits, Planner::PLAIN).unwrap();
    let mut rows = program.run(&database.0, &[], RunLimits::default(), None);
    let row = rows
        .next()
        .unwrap()
        .map(|row| row.iter().map(text).collect::<Vec<_>>());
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

fn plan(schema: &Schema, sql: &str) -> String {
    program(schema, sql).unwrap().plan().join("; ")
}

#[test]
fn an_index_gives_the_order_if_it_can() {
    let database = indexed(300);
    let sort = "USE TEMP B-TREE FOR ORDER BY";
    for (sql, sorted) in [
        ("SELECT id FROM t ORDER BY id", false),
        ("SELECT id FROM t ORDER BY id DESC", false),
        ("SELECT id FROM t ORDER BY rowid DESC, a", false),
        ("SELECT id FROM t ORDER BY 7 + 0, id", false),
        (
            "SELECT id FROM t WHERE id > 20 ORDER BY id DESC LIMIT 3",
            false,
        ),
        ("SELECT id FROM t ORDER BY id NULLS LAST", true),
        ("SELECT id FROM t ORDER BY id + 1", true),
        ("SELECT id FROM t WHERE id IN (5, 3, 9) ORDER BY id", true),
        ("SELECT id FROM t UNION ALL SELECT 1 ORDER BY 1", true),
    ] {
        let found = plan(&database.1, sql);
        assert_eq!(found.contains(sort), sorted, "{sql}: {found}");
    }
    let last = all(
        &database,
        "SELECT id FROM t WHERE id > 20 ORDER BY id DESC LIMIT 3",
    );
    assert_eq!(last, ["300", "299", "298"]);
    let some = all(&database, "SELECT id FROM t WHERE id < 5 ORDER BY id DESC");
    assert_eq!(some, ["4", "3", "2", "1"]);
    let some = all(
        &database,
        "SELECT id FROM t WHERE id IN (5, 3, 9) ORDER BY id DESC",
    );
    assert_eq!(some, ["9", "5", "3"]);
}

#[test]
fn the_first_rows_in_order_need_little_work_and_memory() {
    let database = numbers(20_000);
    let few = |steps, memory| RunLimits {
        steps,
        memory,
        ..RunLimits::default()
    };
    let rows = |sql, limits| run(&database, sql, limits);
    // The greatest key is at the end of the table.
    let little = few(Some(2000), 1 << 20);
    assert_eq!(rows("SELECT max(rowid) FROM t", little).unwrap(), ["20000"]);
    let last = "SELECT rowid FROM t ORDER BY rowid DESC LIMIT 2";
    assert_eq!(rows(last, little).unwrap(), ["20000", "19999"]);
    // To sort all needs more than that, to sort for the first ones does not.
    let little = few(None, 200_000);
    let error = rows("SELECT a FROM t ORDER BY -a", little).unwrap_err();
    assert_eq!(error.to_string(), "over the limit: memory");
    let first = "SELECT rowid FROM t ORDER BY -rowid LIMIT 2 OFFSET 1";
    assert_eq!(rows(first, little).unwrap(), ["19999", "19998"]);
}

#[test]
fn what_is_sorted_or_grouped_counts_as_memory() {
    let database = numbers(20_000);
    let little = RunLimits {
        memory: 200_000,
        ..RunLimits::default()
    };
    for sql in [
        "SELECT DISTINCT -rowid FROM t",
        "SELECT count(*) FROM t GROUP BY -rowid",
        "SELECT count(DISTINCT rowid) FROM t",
        "SELECT group_concat(rowid, '------------') FROM t",
        "SELECT group_concat(rowid, '' ORDER BY -rowid) FROM t",
    ] {
        let error = run(&database, sql, little).unwrap_err();
        assert_eq!(error.to_string(), "over the limit: memory", "{sql}");
        run(&database, sql, RunLimits::default()).unwrap();
    }
    // What comes in order needs no more than one row.
    for sql in [
        "SELECT DISTINCT rowid FROM t",
        "SELECT count(*) FROM t GROUP BY rowid",
    ] {
        assert_eq!(run(&database, sql, little).unwrap().len(), 20_000, "{sql}");
    }
    // Many groups, one after the other in what they need, are few at once.
    let sql = "SELECT count(*), sum(rowid) FROM t GROUP BY rowid % 10";
    assert_eq!(run(&database, sql, little).unwrap().len(), 10);
}

#[test]
fn a_long_text_of_a_group_is_over_the_limit() {
    let database = numbers(1000);
    let limits = |length| RunLimits {
        length,
        ..RunLimits::default()
    };
    // 1000 of one letter, and what is between them.
    let sql = "SELECT group_concat('x', '') FROM t";
    let [text] = &run(&database, sql, limits(1000)).unwrap()[..] else {
        panic!("not one row");
    };
    assert_eq!(text.matches('x').count(), 1000);
    let error = run(&database, sql, limits(999)).unwrap_err();
    assert_eq!(error.to_string(), "over the limit: the bytes of a value");
}

#[test]
fn a_sort_is_stopped_by_its_steps() {
    let database = numbers(5000);
    for sql in [
        "SELECT rowid FROM t ORDER BY -rowid",
        "SELECT group_concat(rowid ORDER BY -rowid) FROM t",
        "SELECT DISTINCT -rowid FROM t",
        "SELECT 1 FROM t GROUP BY -rowid",
    ] {
        // Reading the rows alone takes less.
        let limits = RunLimits {
            steps: Some(40_000),
            ..RunLimits::default()
        };
        let error = run(&database, sql, limits).unwrap_err();
        assert!(
            error.to_string().starts_with("over the limit"),
            "{sql}: {error}"
        );
    }
}

#[test]
fn without_rows_there_is_one_group_or_none() {
    let database = numbers(0);
    let sql = "SELECT count(*), count(a), sum(a), total(a), avg(a), min(a), max(a), \
               group_concat(a), a FROM t";
    let one = all(&database, sql);
    assert_eq!(one.len(), 1, "{one:?}");
    assert!(all(&database, "SELECT count(*) FROM t GROUP BY a").is_empty());
    assert!(all(&database, "SELECT count(*) FROM t HAVING count(*) > 0").is_empty());
    assert_eq!(all(&database, "SELECT count(*)"), ["1"]);
    assert!(all(&database, "SELECT a FROM t ORDER BY a").is_empty());
}

#[test]
fn sums_are_exact_while_they_can_be() {
    let database = numbers(3);
    let sum = |function: &str, [one, two, three]: [&str; 3]| {
        let sql = format!(
            "SELECT {function}(CASE rowid WHEN 1 THEN {one} WHEN 2 THEN {two} ELSE {three} END) FROM t"
        );
        run(&database, &sql, RunLimits::default()).map(|rows| rows.concat())
    };
    let most = "9223372036854775807";
    let error = sum("sum", [most, "1", "1"]).unwrap_err();
    assert_eq!(error.to_string(), "integer overflow");
    for (function, values, result) in [
        ("sum", [most, "-1", "1"], most),
        // One real makes all of it one.
        ("sum", [most, "1", "0.5"], "9.223372036854776e18"),
        ("total", [most, "1", "1"], "9.223372036854776e18"),
        // An integer that no real is.
        (
            "sum",
            ["9007199254740993", "0.5", "-9007199254740992"],
            "1.5",
        ),
        (
            "sum",
            ["0.5", "9007199254740993", "-9007199254740992"],
            "1.5",
        ),
        // What is lost on the way comes back.
        ("sum", ["1e100", "1.0", "-1e100"], "1.0"),
        ("avg", ["1e100", "3.0", "-1e100"], "1.0"),
        ("sum", ["9e999", "1", "1"], "inf"),
        ("sum", ["'2'", "'3x'", "NULL"], "5.0"),
        ("sum", ["'2'", "'3'", "NULL"], "5"),
        ("avg", ["1", "2", "NULL"], "1.5"),
    ] {
        assert_eq!(
            sum(function, values).unwrap(),
            result,
            "{function} {values:?}"
        );
    }
}

#[test]
fn columns_beside_an_aggregate_are_of_its_row() {
    let database = numbers(5);
    // 1, 3, 1, NULL and 3
    let value = "CASE rowid WHEN 1 THEN 1 WHEN 2 THEN 3 WHEN 3 THEN 1 WHEN 5 THEN 3 END";
    for (sql, row) in [
        (format!("max({value}), rowid"), "3 2"),
        (format!("min({value}), rowid"), "1 1"),
        // Not a row with 1, as SQLite says.
        (format!("max(DISTINCT {value}), rowid"), "3 2"),
        // Of two the last decides.
        (format!("max({value}), min(-rowid), rowid"), "3 -5 5"),
        (format!("min(-rowid), max({value}), rowid"), "-5 3 2"),
        // Without a value each row is as good.
        ("max(NULL), rowid".to_owned(), "NULL 5"),
        ("count(*), rowid".to_owned(), "5 1"),
    ] {
        let found = all(&database, &format!("SELECT {sql} FROM t"));
        assert_eq!(found, [row], "{sql}");
    }
}

#[test]
fn texts_of_a_group_are_joined() {
    let database = numbers(4);
    for (call, text) in [
        ("group_concat(rowid)", "1,2,3,4"),
        ("group_concat(rowid, '-')", "1-2-3-4"),
        ("group_concat(rowid, rowid)", "1223344"),
        ("group_concat(rowid, NULL)", "1234"),
        (
            "group_concat(CASE WHEN rowid > 1 THEN rowid END, '-')",
            "2-3-4",
        ),
        (
            "string_agg(rowid, '-' ORDER BY rowid % 2, -rowid)",
            "4-2-3-1",
        ),
        ("group_concat(DISTINCT rowid % 3)", "1,2,0"),
        ("group_concat(rowid) FILTER (WHERE rowid <> 2)", "1,3,4"),
    ] {
        let found = all(&database, &format!("SELECT {call} FROM t"));
        assert_eq!(found, [text], "{call}");
    }
}

#[test]
fn an_order_that_an_index_only_seems_to_have_is_sorted() {
    let database = indexed(40);
    let sort = "USE TEMP B-TREE FOR ORDER BY";
    for (sql, sorted) in [
        (
            "SELECT id FROM t WHERE b = 9 ORDER BY c COLLATE nocase DESC",
            false,
        ),
        (
            "SELECT id FROM t WHERE b = 9 ORDER BY c COLLATE nocase",
            false,
        ),
        ("SELECT id FROM t WHERE b = 9 ORDER BY c DESC", true),
        (
            "SELECT id FROM t WHERE b = 9 ORDER BY b, c COLLATE nocase DESC",
            false,
        ),
        (
            "SELECT id FROM t WHERE b > 9 ORDER BY b, c COLLATE nocase",
            true,
        ),
        (
            "SELECT id FROM t WHERE b > 9 ORDER BY b DESC, c COLLATE nocase",
            false,
        ),
        ("SELECT id FROM t WHERE a = 9 ORDER BY a, b", false),
    ] {
        let found = plan(&database.1, sql);
        assert_eq!(found.contains(sort), sorted, "{sql}: {found}");
    }
    let rows = |sql| all(&database, sql).join(" ");
    assert_eq!(
        rows("SELECT id FROM t WHERE b = 9 ORDER BY c COLLATE nocase"),
        "18 19"
    );
    assert_eq!(
        rows("SELECT id FROM t WHERE b > 17 AND b < 20 ORDER BY b DESC, c COLLATE nocase"),
        "38 39 36 37"
    );
    assert_eq!(
        rows("SELECT id FROM t WHERE b >= 18 AND b <= 19 ORDER BY b, c COLLATE nocase DESC"),
        "37 36 39 38"
    );
    // The least value is not in the first entries, which are `NULL`.
    assert_eq!(rows("SELECT min(d), count(*) FROM t"), "NULL 40");
    assert_eq!(rows("SELECT min(d), id FROM t"), "NULL 40");
    let least = "SELECT min(CASE WHEN a > 3 THEN a END), id FROM t";
    assert_eq!(rows(least), "4 4");
}

#[test]
fn equal_rows_are_left_out_before_they_are_counted() {
    let database = numbers(9);
    let sql = "SELECT DISTINCT rowid % 3 FROM t LIMIT 9 OFFSET 1";
    assert_eq!(all(&database, sql), ["2", "0"]);
    let sql = "SELECT DISTINCT rowid % 3 AS m FROM t ORDER BY m LIMIT 1 OFFSET 2";
    assert_eq!(all(&database, sql), ["2"]);
}

#[test]
fn a_join_looks_rows_up_with_those_before() {
    let (reader, schema) = indexed(3000);
    for (sql, plan, rows) in [
        // Whichever is written first.
        (
            "SELECT count(*) FROM t AS x, t AS y WHERE x.a = y.b AND y.id = 8",
            &["(rowid=?)", "a (a=?)"][..],
            "1",
        ),
        (
            "SELECT count(*) FROM t AS x LEFT JOIN t AS y ON y.a = x.id + 2999",
            &["SCAN", "a (a=?)"],
            "3000",
        ),
        // Only the condition after the join leaves rows out.
        (
            "SELECT count(*) FROM t AS x LEFT JOIN t AS y ON y.a = x.id + 2999 WHERE y.id IS NULL",
            &["SCAN", "a (a=?)"],
            "2999",
        ),
        (
            "SELECT count(*) FROM t WHERE id IN (SELECT b FROM t WHERE a < 9)",
            &["(rowid=?)", "SUBQUERY"],
            "4",
        ),
        (
            "SELECT sum((SELECT count(*) FROM t AS y WHERE y.a = x.b)) FROM t AS x",
            &["SCAN", "SUBQUERY", "a (a=?)"],
            "2999",
        ),
    ] {
        let program = program(&schema, sql).unwrap();
        let lines = program.plan();
        for wanted in plan {
            assert!(
                lines.iter().any(|line| line.contains(wanted)),
                "{sql}: {lines:?}"
            );
        }
        // Far less than all pairs, which are nine million.
        let limits = RunLimits {
            steps: Some(300_000),
            ..RunLimits::default()
        };
        let mut running = program.run(&reader, &[], limits, None);
        let row = running.next().unwrap().unwrap();
        assert_eq!(row.iter().map(text).collect::<Vec<_>>(), [rows]);
    }
}

/// The rows of a query with integers only, or why there are none.
fn integers(
    (reader, schema): &(Reader<MemoryStorage>, Schema),
    sql: &str,
    limits: RunLimits,
) -> Result<Vec<Vec<String>>, Error> {
    let program = program(schema, sql)?;
    let mut running = program.run(reader, &[], limits, None);
    let mut rows = Vec::new();
    while let Some(row) = running.next()? {
        rows.push(row.iter().map(text).collect());
    }
    Ok(rows)
}

#[test]
fn a_query_without_an_end_ends_with_its_limit() {
    let database = numbers(3);
    let endless = "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n)";
    for (sql, rows) in [
        ("SELECT x FROM n LIMIT 2 OFFSET 5", vec!["6", "7"]),
        // In a query that runs for each row, too.
        (
            "SELECT (SELECT x FROM n WHERE x > t.a * 10 LIMIT 1) FROM t",
            vec!["11", "21", "31"],
        ),
        ("SELECT 5 IN (SELECT x FROM n LIMIT 9)", vec!["1"]),
        ("SELECT EXISTS (SELECT x FROM n WHERE x = 50)", vec!["1"]),
    ] {
        let found = integers(&database, &format!("{endless} {sql}"), RunLimits::default());
        assert_eq!(found.unwrap().concat(), rows, "{sql}");
    }
    // Others stop at a limit.
    let small = RunLimits {
        memory: 100_000,
        steps: Some(1_000_000),
        ..RunLimits::default()
    };
    for sql in [
        "SELECT count(*) FROM n",
        "SELECT 0 IN (SELECT x FROM n)",
        "SELECT x FROM n ORDER BY x LIMIT 1",
        "SELECT * FROM t LEFT JOIN n ON x = a",
        "SELECT x FROM n UNION SELECT 1",
    ] {
        let error = integers(&database, &format!("{endless} {sql}"), small).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Limit(_)), "{sql}: {error}");
    }
}

#[test]
fn what_a_subquery_kept_is_given_back() {
    let database = numbers(400);
    // Each keeps rows for every row outside, and those of one run fit well.
    let small = RunLimits {
        memory: 200_000,
        ..RunLimits::default()
    };
    for inner in [
        "x.a IN (SELECT y.a FROM t AS y WHERE y.a <= x.a + 9)",
        "x.a = (SELECT max(a) FROM (SELECT DISTINCT y.a FROM t AS y WHERE y.a <= x.a))",
        "x.a = (SELECT y.a FROM t AS y WHERE y.a <= x.a ORDER BY y.a DESC LIMIT 1)",
        "x.a = (SELECT count(*) FROM (SELECT y.a FROM t AS y WHERE y.a <= x.a UNION SELECT 1))",
        "x.a = (SELECT count(*) FROM (SELECT 1 WHERE x.a) JOIN (SELECT y.a FROM t AS y WHERE y.a <= x.a))",
        "1 = (SELECT count(*) FROM (SELECT 1 AS k WHERE x.a) AS k \
            FULL JOIN (SELECT y.a AS k FROM t AS y WHERE y.a = x.a) AS z ON z.k = x.a)",
        "x.a = (SELECT count(*) FROM (SELECT y.a FROM t AS y WHERE y.a <= x.a GROUP BY y.a))",
    ] {
        let sql = format!("SELECT count(*) FROM t AS x WHERE {inner}");
        let found = integers(&database, &sql, small);
        assert_eq!(found.unwrap(), [["400"]], "{inner}");
    }
}

#[test]
fn a_subquery_that_depends_on_nothing_runs_once() {
    let database = numbers(300);
    let limits = RunLimits {
        steps: Some(60_000),
        ..RunLimits::default()
    };
    for condition in [
        "a <= (SELECT max(a) FROM t)",
        "a IN (SELECT a FROM t)",
        "EXISTS (SELECT 1 FROM t WHERE a = 300)",
        "(a, 1) IN (SELECT a, 1 FROM t)",
    ] {
        let sql = format!("SELECT count(*) FROM t WHERE {condition}");
        let found = integers(&database, &sql, limits);
        assert_eq!(found.unwrap(), [["300"]], "{condition}");
    }
}

#[test]
fn many_tables_and_deep_queries_need_no_stack() {
    let database = numbers(2);
    let joins: String = (0..40)
        .map(|n| format!(" LEFT JOIN t AS t{n} ON t{n}.id = t.id"))
        .collect();
    let sql = format!("SELECT count(*) FROM t{joins}");
    let found = integers(&database, &sql, RunLimits::default());
    assert_eq!(found.unwrap(), [["2"]]);
    let mut sql = "SELECT max(a) AS a FROM t".to_owned();
    for _ in 0..25 {
        sql = format!("SELECT a FROM ({sql}) WHERE a IN (SELECT a FROM t)");
    }
    let found = integers(&database, &sql, RunLimits::default());
    assert_eq!(found.unwrap(), [["2"]]);
}

#[test]
fn a_cross_join_keeps_its_order() {
    let (_, schema) = indexed(10);
    let first = |sql: &str| program(&schema, sql).unwrap().plan()[0].clone();
    // The second table is better first, since then the other can be looked up.
    let rest = "t AS x JOIN t AS y WHERE x.a = y.d AND y.id = 3";
    let chosen = first(&format!("SELECT 1 FROM {rest}"));
    assert!(chosen.contains("(rowid=?)"), "{chosen}");
    let rest = rest.replace("JOIN", "CROSS JOIN");
    let kept = first(&format!("SELECT 1 FROM {rest}"));
    assert!(kept.contains("SCAN"), "{kept}");
}

#[test]
fn rows_like_others_are_kept_once() {
    let database = numbers(2000);
    let small = RunLimits {
        memory: 60_000,
        ..RunLimits::default()
    };
    // The set of each row outside is small, and all together would be too much.
    let sql = "SELECT count(*) FROM t AS x WHERE x.a IN (SELECT a FROM t AS y WHERE y.id = x.id)";
    assert_eq!(integers(&database, sql, small).unwrap(), [["2000"]]);
}
