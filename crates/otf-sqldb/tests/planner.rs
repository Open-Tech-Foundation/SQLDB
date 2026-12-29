//! Queries that are only quick if the planner finds a way: each has far fewer steps to
//! run than there are rows, and must give what a scan gives.
#![allow(clippy::unwrap_used)]

use otf_sqldb::{Connection, Database, ErrorCode, MemoryStorage, Options, Value};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Blob(bytes) => format!("{bytes:02x?}"),
    }
}

fn rows(conn: &mut Conn<'_>, sql: &str) -> Result<String, ErrorCode> {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).map_err(|error| error.code())?;
    while let Some(row) = rows.next().map_err(|error| error.code())? {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    Ok(found.join(" | "))
}

const SCHEMA: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, a INT, b INT, c TEXT);
    CREATE INDEX lowered ON t(lower(name));
    CREATE INDEX sums ON t(a + b);
    CREATE INDEX open ON t(b) WHERE c = 'open';
    CREATE INDEX known ON t(c) WHERE c IS NOT NULL;
    CREATE INDEX by_a ON t(a);
    INSERT INTO t WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5000)
        SELECT i, 'Name-' || i, i, i * 2, iif(i % 1000 = 0, 'open', NULL) FROM n;
    CREATE TABLE u(x, y);
    INSERT INTO u WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
        SELECT i, i % 10 FROM n;
    INSERT INTO u VALUES (NULL, 77), (NULL, 78);";

/// The same data, for a connection with these limits.
fn database(steps: Option<u64>, memory: Option<usize>) -> Db {
    let place = MemoryStorage::default();
    let made = Database::open(place.another(), Options::default()).unwrap();
    made.connect().execute_script(SCHEMA).unwrap();
    assert!(made.close().unwrap());
    let mut options = Options::default();
    options.running.steps = steps;
    if let Some(memory) = memory {
        options.running.memory = memory;
    }
    Database::open(place, options).unwrap()
}

#[test]
fn few_steps_find_few_rows() {
    let db = database(Some(1_500), None);
    let mut conn = db.connect();
    for (sql, found) in [
        ("SELECT id FROM t WHERE lower(name) = 'name-4711'", "4711"),
        ("SELECT id FROM t WHERE 'name-7' = LOWER(name)", "7"),
        ("SELECT id FROM t WHERE a + b = 30", "10"),
        (
            "SELECT id FROM t WHERE a + b BETWEEN 30 AND 36",
            "10 | 11 | 12",
        ),
        (
            "SELECT id FROM t WHERE b > 7000 AND c = 'open'",
            "4000 | 5000",
        ),
        (
            "SELECT id FROM t WHERE c = 'open'",
            "1000 | 2000 | 3000 | 4000 | 5000",
        ),
        ("SELECT id FROM t WHERE b = 2000 AND c <> 'shut'", "1000"),
        ("SELECT id FROM t WHERE id = 9 OR a = 4", "4 | 9"),
        // A row that both sides find comes once.
        ("SELECT id FROM t WHERE a = 4 OR id = 4 OR a = 5", "4 | 5"),
        (
            "SELECT id FROM t WHERE id = 9 OR a = 4 ORDER BY id DESC",
            "9 | 4",
        ),
        ("SELECT id FROM t WHERE (id = 9 OR a = 4) AND b > 10", "9"),
        ("SELECT id FROM t WHERE id = 9 OR a = NULL", "9"),
        ("SELECT count(*) FROM t", "5000"),
    ] {
        assert_eq!(rows(&mut conn, sql).as_deref(), Ok(found), "{sql}");
    }
}

#[test]
fn what_only_looks_alike_reads_all_rows() {
    let few = database(Some(1_500), None);
    let all = database(None, None);
    for (sql, found) in [
        // Another expression than the index has.
        ("SELECT id FROM t WHERE b + a = 30", "10"),
        ("SELECT id FROM t WHERE upper(name) = 'NAME-7'", "7"),
        // These indexes may not have all the rows.
        ("SELECT id FROM t WHERE b = 20", "10"),
        ("SELECT count(*) FROM t WHERE c IS NULL", "4995"),
        // One side has no index.
        ("SELECT id FROM t WHERE id = 9 OR b = 4", "2 | 9"),
    ] {
        let (mut few, mut all) = (few.connect(), all.connect());
        assert_eq!(rows(&mut few, sql), Err(ErrorCode::LimitExceeded), "{sql}");
        assert_eq!(rows(&mut all, sql).as_deref(), Ok(found), "{sql}");
    }
}

#[test]
fn a_join_makes_the_index_it_lacks() {
    let sums = "SELECT count(*), sum(one.y) FROM u one JOIN u two ON one.x = two.x";
    // Of `NULL`s only `IS` finds the partner.
    let nulls = "SELECT count(*) FROM u one JOIN u two ON one.x IS two.x";
    let left = "SELECT count(*), count(two.x) FROM u one LEFT JOIN u two ON two.x = one.x + 500";
    // Made again for each row of the outer query, as nothing says it stays the same.
    let inner = "SELECT sum((SELECT count(*) FROM u one JOIN u two ON one.x = two.x \
                 WHERE one.y = v.y)) FROM u v WHERE v.x < 4";
    let answers = [
        (sums, "1000 4500"),
        (nulls, "1004"),
        (left, "1002 500"),
        (inner, "300"),
    ];
    // Without an index, a million pairs would be compared.
    let quick = database(Some(400_000), None);
    for (sql, found) in answers {
        assert_eq!(
            rows(&mut quick.connect(), sql).as_deref(),
            Ok(found),
            "{sql}"
        );
    }
    // With too little memory for one, that is what happens, and it is no error.
    let small = database(None, Some(60_000));
    for (sql, found) in answers {
        assert_eq!(
            rows(&mut small.connect(), sql).as_deref(),
            Ok(found),
            "{sql}"
        );
    }
}

#[test]
fn numbers_of_rows_that_do_not_fit_are_not_collected() {
    let sql = "SELECT count(*), min(id), max(id) FROM t WHERE a > 10 OR a < 5";
    for memory in [40_000, 1 << 20] {
        let db = database(None, Some(memory));
        let found = rows(&mut db.connect(), sql);
        assert_eq!(found.as_deref(), Ok("4994 1 5000"), "{memory}");
    }
}

#[test]
fn an_index_that_makes_no_sense_is_not_used() {
    let db = database(None, None);
    let mut conn = db.connect();
    // It cannot be asked for either.
    for (sql, code) in [
        (
            "SELECT id FROM t INDEXED BY open WHERE b = 20",
            ErrorCode::Invalid,
        ),
        (
            "SELECT id FROM t INDEXED BY gone WHERE b = 20",
            ErrorCode::NoSuch,
        ),
    ] {
        assert_eq!(rows(&mut conn, sql), Err(code), "{sql}");
    }
    let sql = "SELECT id FROM t INDEXED BY open WHERE b = 2000 AND c = 'open'";
    assert_eq!(rows(&mut conn, sql).as_deref(), Ok("1000"));
}

#[test]
fn a_join_of_many_tables_goes_from_one_to_the_next() {
    use std::fmt::Write as _;
    const TABLES: usize = 40;
    let mut options = Options::default();
    options.running.steps = Some(100_000);
    let db = Database::open(MemoryStorage::default(), options).unwrap();
    let mut conn = db.connect();
    // Each leads to the next, and only the last says where to begin.
    let (mut from, mut conditions) = (String::new(), String::new());
    for table in 0..TABLES {
        let script = format!(
            "CREATE TABLE t{table}(a{table} INTEGER PRIMARY KEY, b{table} INT);
             INSERT INTO t{table} VALUES (1, 2), (2, 3), (3, 4), (4, 5), (5, 1);"
        );
        conn.execute_script(&script).unwrap();
        let comma = if table == 0 { "" } else { ", " };
        write!(from, "{comma}t{table}").unwrap();
        if table > 0 {
            let before = table - 1;
            write!(conditions, "a{before} = b{table} AND ").unwrap();
        }
    }
    let last = TABLES - 1;
    let sql = format!("SELECT a0, b{last} FROM {from} WHERE {conditions} a{last} = 1");
    assert_eq!(rows(&mut conn, &sql).as_deref(), Ok("5 2"));
}

/// The rows of a query after a script, with so many steps for each statement.
fn after(script: &str, steps: Option<u64>, sql: &str) -> Result<String, ErrorCode> {
    let place = MemoryStorage::default();
    let made = Database::open(place.another(), Options::default()).unwrap();
    made.connect().execute_script(script).unwrap();
    assert!(made.close().unwrap());
    let mut options = Options::default();
    options.running.steps = steps;
    let db = Database::open(place, options).unwrap();
    rows(&mut db.connect(), sql)
}

#[test]
fn an_index_of_some_rows_serves_only_who_wants_no_others() {
    let script = |filter: &str| {
        format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, x INT, y INT);
             CREATE INDEX i ON t(k) WHERE {filter};
             INSERT INTO t VALUES (1, 5, 2, 2), (2, 5, 2, 3), (3, 5, 1, 2), (4, 5, NULL, 2),
                (5, 5, 3, NULL);"
        )
    };
    for (filter, condition, found) in [
        ("x > 1 AND y = 2", "x > 1", "1 | 2 | 5"),
        ("x > 1 AND y = 2", "y = 2 AND x > 1", "1"),
        ("x = 1", "x = 2", "1 | 2"),
        ("x IS NULL", "x = 2", "1 | 2"),
        ("x IS NULL", "x IS NULL", "4"),
        ("x IS NOT NULL", "x IS NULL", "4"),
        ("x IS NOT NULL", "x < 3", "1 | 2 | 3"),
        ("x IS NOT NULL", "x NOT IN (1, 2)", "5"),
        ("x IS NOT NULL", "y NOT IN (3)", "1 | 3 | 4"),
        ("x IS NOT NULL", "(x = 1 OR y = 2)", "1 | 3 | 4"),
        ("x = 1 OR y = 3", "y = 3", "2"),
        ("x = 1 OR y = 3", "x = 2", "1 | 2"),
    ] {
        let sql = format!("SELECT id FROM t WHERE k = 5 AND {condition} ORDER BY id");
        let rows = after(&script(filter), None, &sql);
        assert_eq!(rows.as_deref(), Ok(found), "{condition} with {filter}");
    }
}

/// So many rows that a scan has too many steps.
const MANY: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, k INT, x INT, y TEXT);
    INSERT INTO t WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
        SELECT i, i % 7, i, i FROM n;";

#[test]
fn one_side_of_an_or_is_enough_for_a_filter() {
    let script = format!("{MANY} CREATE INDEX i ON t(k) WHERE x = 14 OR x = 16;");
    let sql = "SELECT id FROM t WHERE k = 2 AND x = 16";
    assert_eq!(after(&script, Some(500), sql).as_deref(), Ok("16"));
}

#[test]
fn a_comparison_finds_rows_in_an_index_without_nulls() {
    for filter in ["x IS NOT NULL", "x NOTNULL"] {
        let script = format!(
            "{MANY} UPDATE t SET x = NULL WHERE id > 20; CREATE INDEX i ON t(k) WHERE {filter};"
        );
        for (condition, found) in [
            ("x = 9", "9"),
            ("x IS NOT NULL", "2 | 9 | 16"),
            ("x NOTNULL", "2 | 9 | 16"),
            ("x BETWEEN 3 AND 17", "9 | 16"),
            ("x IN (2, 16)", "2 | 16"),
            ("5 > x", "2"),
        ] {
            let sql = format!("SELECT id FROM t WHERE k = 2 AND {condition} ORDER BY id");
            let found_here = after(&script, Some(1_000), &sql);
            assert_eq!(
                found_here.as_deref(),
                Ok(found),
                "{condition} with {filter}"
            );
        }
    }
}

#[test]
fn an_expression_is_that_of_the_index_or_it_is_not() {
    let script = "CREATE TABLE t(a, b);
        CREATE INDEX n ON t(CAST(a AS INTEGER));
        CREATE INDEX i ON t(CAST(a AS TEXT));
        CREATE INDEX j ON t(a + b);
        CREATE INDEX k ON t(a + 1);
        CREATE TABLE s(a, b);
        INSERT INTO t VALUES (1.5, 1), (1, 2), (7, 7);
        INSERT INTO s VALUES (1, 2);";
    for (sql, found) in [
        ("SELECT rowid FROM t WHERE CAST(a AS TEXT) = '1.5'", "1"),
        ("SELECT rowid FROM t WHERE CAST(a AS INTEGER) = 1", "1 | 2"),
        ("SELECT rowid FROM t WHERE CAST(a AS NUMERIC) = 1.5", "1"),
        ("SELECT rowid FROM t WHERE a + 6 = 7", "2"),
        // The sum of the other table says nothing about this one.
        (
            "SELECT t.rowid FROM s JOIN t WHERE s.a + s.b = 3 ORDER BY 1",
            "1 | 2 | 3",
        ),
        (
            "SELECT t.rowid FROM s JOIN t WHERE t.a + t.b = s.a + s.b",
            "2",
        ),
    ] {
        assert_eq!(after(script, None, sql).as_deref(), Ok(found), "{sql}");
    }
}

#[test]
fn an_index_made_for_a_join_compares_as_the_join_does() {
    let script = "CREATE TABLE n(v INT); INSERT INTO n VALUES (1), (2), (3);
        CREATE TABLE s(v TEXT); INSERT INTO s VALUES ('1'), ('2.0'), ('x');";
    let sql = "SELECT n.v, s.v FROM n LEFT JOIN s ON s.v = n.v";
    let found = after(script, None, sql);
    assert_eq!(found.as_deref(), Ok("1 1 | 2 2.0 | 3 NULL"));
}

#[test]
fn an_index_made_for_a_join_is_made_again_when_rows_changed() {
    let db = database(None, None);
    let mut conn = db.connect();
    let sql = "INSERT INTO u VALUES (5000, 1), (5000, 2), (5001, 3) \
               RETURNING (SELECT count(*) FROM u one JOIN u two ON one.x = two.x)";
    assert_eq!(rows(&mut conn, sql).as_deref(), Ok("1001 | 1004 | 1005"));
}

#[test]
fn sides_of_an_or_are_found_anew_for_each_row() {
    let script = format!("{MANY} CREATE INDEX i ON t(x);");
    let sql = "SELECT count(*) FROM t one JOIN t two ON two.id = one.x + 1 OR two.x = one.id - 1 \
               WHERE one.id <= 1000";
    assert_eq!(after(&script, Some(200_000), sql).as_deref(), Ok("1999"));
}

#[test]
fn a_row_without_a_partner_has_nothing_of_the_last_one() {
    let script =
        format!("{MANY} CREATE INDEX i ON t(x); CREATE TABLE s(v); INSERT INTO s VALUES (5), (6);");
    // The index alone says that it does not fit, so the row was never read.
    let sql = "SELECT s.v, t.y, t.k FROM s LEFT JOIN t ON t.x = s.v AND t.x <> 6";
    assert_eq!(
        after(&script, None, sql).as_deref(),
        Ok("5 5 5 | 6 NULL NULL")
    );
}

#[test]
fn rows_that_repeat_can_be_apart_in_a_longer_order() {
    let script = "CREATE TABLE t(x INT, y INT); CREATE INDEX i ON t(x, y);
        INSERT INTO t VALUES (1, 1), (1, 2), (2, 1), (2, 3);";
    let sql = "SELECT DISTINCT y, y FROM t ORDER BY x, y";
    assert_eq!(after(script, None, sql).as_deref(), Ok("1 1 | 2 2 | 3 3"));
}
