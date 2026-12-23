//! Names, and what the host is asked. That queries mean what SQLite says is
//! checked in `referee/tests/resolve.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::cell::RefCell;
use std::time::Duration;

use otf_sqldb_engine::{
    Access, Action, Affinity, AllowAll, ErrorKind, Expr, Item, Limits, Part, Policy, QueryLimits,
    Resolved, Schema, SourceKind, resolve,
};
use otf_sqldb_format::{Collation, PageNumber, Value, write_record};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, parse};

const TABLES: &[&str] = &[
    "CREATE TABLE t(a INTEGER, b TEXT COLLATE nocase, c REAL)",
    "CREATE TABLE u(a TEXT, d, b BLOB)",
    "CREATE TABLE p(id INTEGER PRIMARY KEY, a NUMERIC, secret)",
    "CREATE VIEW v AS SELECT a, b AS z FROM t",
    "CREATE VIEW quoted AS SELECT \"nosuch\" AS text FROM t",
    "CREATE VIEW bad AS SELECT nosuch FROM t",
    "CREATE VIEW one AS SELECT * FROM two",
    "CREATE VIEW two AS SELECT * FROM one",
];

fn schema(more: &[String]) -> Schema {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let all = TABLES.iter().map(|sql| (*sql).to_owned());
    for (place, sql) in all.chain(more.iter().cloned()).enumerate() {
        let mut words = sql.split([' ', '(']);
        let kind = words.nth(1).unwrap().to_ascii_lowercase();
        let name = words.next().unwrap().to_owned();
        let root = if kind == "table" {
            i64::from(transaction.create_table().unwrap().get())
        } else {
            0
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Integer(root),
            Value::Text(sql.as_bytes()),
        ]);
        let place = i64::try_from(place).unwrap();
        transaction
            .put_row(PageNumber::MIN, place, &record)
            .unwrap();
    }
    Schema::read(&*transaction, 4, Limits::default(), &Options::default()).unwrap()
}

fn with(
    schema: &Schema,
    sql: &str,
    policy: &dyn Policy,
    limits: &QueryLimits,
) -> Result<Resolved, otf_sqldb_engine::Error> {
    let parsed = parse(sql, 0, &Options::default()).unwrap().unwrap();
    resolve(&parsed, sql, schema, policy, limits)
}

fn read(sql: &str) -> Resolved {
    with(&schema(&[]), sql, &AllowAll, &QueryLimits::default())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn error(sql: &str) -> String {
    match with(&schema(&[]), sql, &AllowAll, &QueryLimits::default()) {
        Ok(_) => panic!("{sql} was accepted"),
        Err(error) => error.to_string(),
    }
}

fn refused(sql: &str, why: &str) {
    let error = error(sql);
    assert!(error.contains(why), "{sql}: {error}");
}

fn names(sql: &str) -> Vec<String> {
    read(sql).names().iter().map(ToString::to_string).collect()
}

/// What the host is asked, in order, without repetition.
fn asked(sql: &str) -> Vec<String> {
    let all = RefCell::new(Vec::new());
    let policy = |access: &Access<'_>| {
        let what = match access.action {
            Action::ReadTable(table) => table.to_owned(),
            Action::ReadColumn { table, column } => format!("{table}.{column}"),
            Action::Call(function) => format!("{function}()"),
            _ => panic!("unknown"),
        };
        let what = match access.view {
            Some(view) => format!("{what} in {view}"),
            None => what,
        };
        if !all.borrow().contains(&what) {
            all.borrow_mut().push(what);
        }
        true
    };
    with(&schema(&[]), sql, &policy, &QueryLimits::default()).unwrap();
    all.into_inner()
}

#[test]
fn results_have_names() {
    assert_eq!(
        names("SELECT a, t.B, a + 1 , rowid x FROM t"),
        ["a", "b", "a + 1", "x"]
    );
    assert_eq!(
        names("SELECT * FROM t JOIN u USING (a)"),
        ["a", "b", "c", "d", "b"]
    );
    assert_eq!(names("SELECT u.*, 1 FROM t, u"), ["a", "d", "b", "1"]);
    assert_eq!(names("VALUES (1, 2), (3, 4)"), ["column1", "column2"]);
    assert_eq!(names("SELECT x FROM (SELECT a AS x FROM t)"), ["x"]);
    assert_eq!(names("WITH c(q) AS (SELECT 1) SELECT * FROM c"), ["q"]);
    // `VALUES` in a subquery has the names of its columns.
    assert_eq!(
        names("SELECT (SELECT b FROM (VALUES (t.b), (1))) AS n FROM t"),
        ["n"]
    );
}

#[test]
fn a_wrong_name_is_named() {
    refused("SELECT nosuch FROM t", "no such column: nosuch");
    refused("SELECT \"nosuch\" FROM t", "no such column: nosuch");
    refused("SELECT t.nosuch FROM t", "no such column: t.nosuch");
    refused("SELECT other.t.a FROM t", "no such column: other.t.a");
    refused("SELECT 1 FROM nosuch", "no such table: nosuch");
    refused("SELECT nosuch(1)", "no such function: nosuch");
    refused("SELECT abs(1, 2)", "wrong number of arguments");
    refused("SELECT a FROM t, u", "ambiguous column name: a");
    refused("SELECT * FROM t, t", "ambiguous");
    refused(
        "SELECT 1 FROM t JOIN u USING (c)",
        "column not present in both tables",
    );
    refused("SELECT a COLLATE nosuch FROM t", "nosuch");
    // SQLite would not look at these.
    refused("SELECT nosuch AND 0", "no such column: nosuch");
    refused("SELECT nosuch IN ()", "no such column: nosuch");
}

#[test]
fn what_is_not_a_query_is_not_supported_yet() {
    for sql in ["INSERT INTO t VALUES (1, 2, 3)", "DROP TABLE t", "BEGIN"] {
        let result = with(&schema(&[]), sql, &AllowAll, &QueryLimits::default());
        assert!(
            matches!(result.unwrap_err().kind, ErrorKind::Unsupported(_)),
            "{sql}"
        );
    }
}

#[test]
fn an_inner_name_hides_an_outer_one() {
    let resolved = read("SELECT (SELECT d FROM u WHERE u.a = t.a) FROM t");
    let correlated = resolved.queries().iter().filter(|query| query.correlated);
    assert_eq!(correlated.count(), 1);
    let resolved = read("SELECT (SELECT a FROM u) FROM t");
    assert!(resolved.queries().iter().all(|query| !query.correlated));
}

#[test]
fn aggregates_belong_to_the_query_of_their_columns() {
    // `sum(t.a)` groups the outer query, so its rows are one.
    let resolved = read("SELECT (SELECT sum(t.a) FROM u) FROM t");
    let grouped: Vec<_> = resolved
        .queries()
        .iter()
        .map(|query| match &query.parts[0].1 {
            Part::Select(select) => (select.grouped, select.aggregates.len()),
            Part::Values(_) => panic!("VALUES"),
        })
        .collect();
    assert!(
        grouped.contains(&(true, 1)) && grouped.contains(&(false, 0)),
        "{grouped:?}"
    );
    read("SELECT (SELECT t.a GROUP BY sum(t.a)) FROM t");
    read("SELECT (VALUES (min(t.a)), (1)) FROM t");
    refused("SELECT a FROM t WHERE sum(a)", "misuse of aggregate");
    refused("SELECT min(1) AS z, a FROM t GROUP BY z", "aggregate");
    refused("SELECT sum(sum(a)) FROM t", "misuse of aggregate");
    refused("SELECT a FROM t GROUP BY sum(a)", "aggregate");
    refused("VALUES (min(1)), (1)", "misuse of aggregate");
    refused("SELECT a FROM t HAVING a", "HAVING");
    refused(
        "SELECT a FROM t WHERE row_number() OVER ()",
        "misuse of window",
    );
    refused("SELECT row_number() FROM t", "misuse of window");
    refused("SELECT sum(a) OVER nosuch FROM t", "nosuch");
}

/// Without tables there is one row at most.
#[test]
fn an_order_without_tables_is_checked_and_dropped() {
    let resolved = read("SELECT 1 ORDER BY min(1), row_number() OVER ()");
    let query = resolved.root().unwrap();
    let Part::Select(select) = &query.parts[0].1 else {
        panic!("VALUES");
    };
    assert!(query.order_by.is_empty() && !select.grouped);
    assert!(select.aggregates.is_empty() && select.windows.is_empty());
    refused("SELECT 1 ORDER BY nosuch", "no such column: nosuch");
}

#[test]
fn a_shared_column_is_that_of_the_table_with_a_row() {
    let value = |sql: &str| {
        let resolved = read(sql);
        let Part::Select(select) = &resolved.root().unwrap().parts[0].1 else {
            panic!("VALUES");
        };
        match resolved.expr(select.columns[0]) {
            Expr::Coalesce(values) => format!("one of {}", values.len()),
            Expr::Column(source, _) => match &resolved.source(*source).kind {
                SourceKind::Table(table) => table.name.to_string(),
                _ => panic!("no table"),
            },
            other => panic!("{other:?}"),
        }
    };
    for columns in ["*", "a"] {
        assert_eq!(
            value(&format!("SELECT {columns} FROM t JOIN u USING (a)")),
            "t"
        );
        assert_eq!(
            value(&format!("SELECT {columns} FROM t LEFT JOIN u USING (a)")),
            "t"
        );
        assert_eq!(
            value(&format!("SELECT {columns} FROM t RIGHT JOIN u USING (a)")),
            "u"
        );
        let full = format!("SELECT {columns} FROM t FULL JOIN u USING (a)");
        assert_eq!(value(&full), "one of 2");
    }
}

#[test]
fn columns_have_types() {
    let types = |sql: &str| {
        let resolved = read(sql);
        let columns = &resolved.root().unwrap().columns;
        columns
            .iter()
            .map(|column| column.affinity)
            .collect::<Vec<_>>()
    };
    use Affinity::{Blob, Integer, Real, Text};
    assert_eq!(
        types("SELECT a, b, c, rowid, 1 FROM t")[..4],
        [Some(Integer), Some(Text), Some(Real), Some(Integer)]
    );
    assert_eq!(types("SELECT 1, +a FROM t"), [None, None]);
    // One that all parts agree on, or none.
    assert_eq!(types("SELECT 1 UNION SELECT a FROM t"), [Some(Integer)]);
    assert_eq!(types("SELECT a FROM t UNION SELECT 'x'"), [Some(Blob)]);
    assert_eq!(types("SELECT a FROM t UNION VALUES (1), (2)"), [Some(Blob)]);
}

#[test]
fn comparisons_have_a_type_and_an_order() {
    let compared = |condition: &str| {
        let resolved = read(&format!("SELECT 1 FROM t, p WHERE {condition}"));
        let Part::Select(select) = &resolved.root().unwrap().parts[0].1 else {
            panic!("VALUES");
        };
        let Expr::Binary(_, left, right) = resolved.expr(select.filter.unwrap()) else {
            panic!("no comparison");
        };
        let one = resolved.comparisons(*left, *right).unwrap()[0];
        (one.affinity, one.collation)
    };
    assert_eq!(
        compared("t.a = '1'"),
        (Some(Affinity::Integer), Collation::Binary)
    );
    assert_eq!(
        compared("t.b = 1"),
        (Some(Affinity::Text), Collation::NoCase)
    );
    assert_eq!(
        compared("'x' = t.b"),
        (Some(Affinity::Text), Collation::NoCase)
    );
    assert_eq!(
        compared("t.b = 'x' COLLATE rtrim"),
        (Some(Affinity::Text), Collation::RTrim)
    );
    assert_eq!(compared("1 = '1'"), (None, Collation::Binary));
}

#[test]
fn the_host_is_asked_about_everything() {
    assert_eq!(
        asked("SELECT abs(a) FROM t WHERE b"),
        ["t", "abs()", "t.a", "t.b"]
    );
    assert_eq!(asked("SELECT 1 FROM p WHERE rowid"), ["p", "p.id"]);
    assert_eq!(
        asked("SELECT z FROM v"),
        ["v", "t in v", "t.a in v", "t.b in v", "v.z"]
    );
    // An unused common table expression does nothing.
    assert_eq!(asked("WITH c AS (SELECT * FROM t) SELECT 1"), [""; 0]);
}

/// CVE-2026-119377: SQLite asked about one of the columns only.
#[test]
fn the_host_is_asked_about_each_column_of_using() {
    for join in [
        "t JOIN p USING (a)",
        "p JOIN t USING (a)",
        "t NATURAL JOIN p",
        "t NATURAL FULL JOIN p",
        "(t JOIN p USING (a))",
    ] {
        let asked = asked(&format!("SELECT 1 FROM {join}"));
        for column in ["t.a", "p.a"] {
            assert!(asked.iter().any(|one| one == column), "{join}: {asked:?}");
        }
    }
}

#[test]
fn a_refused_column_fails_the_query() {
    let no_secret = |access: &Access<'_>| {
        !matches!(
            access.action,
            Action::ReadColumn {
                column: "secret",
                ..
            }
        )
    };
    let run = |sql: &str| with(&schema(&[]), sql, &no_secret, &QueryLimits::default());
    assert!(run("SELECT id, a FROM p").is_ok());
    for sql in [
        "SELECT secret FROM p",
        "SELECT * FROM p",
        "SELECT 1 FROM p ORDER BY secret",
        "SELECT 1 FROM p WHERE EXISTS (SELECT 1 FROM t WHERE p.secret)",
        "SELECT 1 WHERE 1 IN p",
        "SELECT a.a FROM p AS a JOIN p AS b USING (secret)",
        "SELECT (SELECT secret FROM p) IS NULL",
    ] {
        let error = match run(sql) {
            // `IN p` has too many columns, but that is found later.
            Ok(_) => panic!("{sql} was allowed"),
            Err(error) => error,
        };
        assert!(
            matches!(&error.kind, ErrorKind::Denied(what) if what.contains("secret")),
            "{sql}: {error}"
        );
    }
}

#[test]
fn views() {
    // Only in a schema is text in double quotes a string.
    read("SELECT text FROM quoted");
    refused("SELECT * FROM bad", "no such column: nosuch");
    refused("SELECT * FROM bad", "in the view bad");
    refused("SELECT * FROM one", "circular");
}

#[test]
fn recursion() {
    read("WITH c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c");
    refused("WITH c AS (SELECT * FROM c) SELECT * FROM c", "circular");
    refused(
        "WITH c(x) AS (SELECT 1 UNION ALL SELECT sum(x) FROM c) SELECT * FROM c",
        "recursive aggregate",
    );
    refused(
        "WITH c(x, y) AS (SELECT 1) SELECT * FROM c",
        "c has 1 values for 2 columns",
    );
}

#[test]
fn limits_hold() {
    let small = QueryLimits::untrusted();
    let refused = |schema: &Schema, sql: &str, limits: &QueryLimits| {
        let error = with(schema, sql, &AllowAll, limits).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Limit(_)), "{error}");
    };
    let plain = schema(&[]);
    let joined = |count| vec!["(SELECT 1)"; count].join(", ");
    assert!(
        with(
            &plain,
            &format!("SELECT 1 FROM {}", joined(8)),
            &AllowAll,
            &small
        )
        .is_ok()
    );
    refused(&plain, &format!("SELECT 1 FROM {}", joined(9)), &small);
    refused(
        &plain,
        &format!("SELECT {}", vec!["1"; 101].join(", ")),
        &small,
    );

    // Each view uses the one before twice: 2^40 tables.
    let mut views = vec!["CREATE VIEW x0 AS SELECT 1 AS a".to_owned()];
    for one in 1..40 {
        let before = one - 1;
        views.push(format!(
            "CREATE VIEW x{one} AS SELECT l.a FROM x{before} AS l, x{before} AS r"
        ));
    }
    refused(
        &schema(&views),
        "SELECT * FROM x39",
        &QueryLimits::default(),
    );

    // Each uses the one before once, deeper than allowed.
    let mut views = vec!["CREATE VIEW x0 AS SELECT 1 AS a".to_owned()];
    views.extend((1..1500).map(|one| format!("CREATE VIEW x{one} AS SELECT a FROM x{}", one - 1)));
    let deep = schema(&views);
    refused(&deep, "SELECT * FROM x1499", &QueryLimits::default());
    assert!(
        with(
            &deep,
            "SELECT * FROM x200",
            &AllowAll,
            &QueryLimits::default()
        )
        .is_ok()
    );
}

#[test]
fn joins_in_brackets_stay_together() {
    let resolved = read("SELECT * FROM t LEFT JOIN (u JOIN p ON 1) ON 1");
    let Part::Select(select) = &resolved.root().unwrap().parts[0].1 else {
        panic!("VALUES");
    };
    assert!(select.from[1].left);
    assert!(matches!(&select.from[1].item, Item::Nested(inner) if inner.len() == 2));
}
