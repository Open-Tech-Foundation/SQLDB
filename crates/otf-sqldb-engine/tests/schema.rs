//! Schemas as they are in a file. That sound ones mean what SQLite says is
//! checked in `referee/tests/schema.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::time::Duration;

use otf_sqldb_engine::{Error, ErrorKind, Limits, Result, Schema};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::Options;

/// The root page of a row.
#[derive(Clone, Copy)]
enum Root {
    New,
    Same,
    Page(i64),
    Missing,
}
use Root::{Missing, New, Page, Same};

type Row<'a> = (&'a str, &'a str, &'a str, Root, Option<&'a str>);

fn read_with(rows: &[Row<'_>], format: u32, limits: Limits) -> Result<Schema> {
    let database = Database::open(MemoryStorage::new(), Storage::default())?;
    let mut transaction = database.write(Duration::ZERO)?;
    let mut last = 0;
    for (place, (kind, name, table, root, sql)) in rows.iter().enumerate() {
        let root = match root {
            New => {
                last = i64::from(transaction.create_table()?.get());
                Value::Integer(last)
            }
            Same => Value::Integer(last),
            Page(number) => Value::Integer(*number),
            Missing => Value::Null,
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(table.as_bytes()),
            root,
            sql.map_or(Value::Null, |sql| Value::Text(sql.as_bytes())),
        ]);
        let place = i64::try_from(place).unwrap();
        transaction.put_row(PageNumber::MIN, place, &record)?;
    }
    Schema::read(&*transaction, format, limits, &Options::default())
}

fn read(rows: &[Row<'_>]) -> Result<Schema> {
    read_with(rows, 4, Limits::default())
}

const T: Row<'_> = ("table", "t", "t", New, Some("CREATE TABLE t(a UNIQUE, b)"));
const T1: Row<'_> = ("index", "sqlite_autoindex_t_1", "t", New, None);

#[test]
fn objects_are_found_by_name_in_any_case() {
    let schema = read(&[
        (
            "trigger",
            "R",
            "t",
            Page(0),
            Some("CREATE TRIGGER R INSERT ON t BEGIN SELECT 1; END"),
        ),
        ("index", "I", "T", New, Some("CREATE INDEX I ON T(b)")),
        T,
        T1,
        ("view", "V", "V", Missing, Some("CREATE VIEW V AS SELECT 1")),
        (
            "table",
            "f",
            "f",
            Page(0),
            Some("CREATE VIRTUAL TABLE F USING fts5(a, b)"),
        ),
        // As Turso writes names, which the SQL has as `Upper`.
        (
            "table",
            "upper",
            "upper",
            New,
            Some("CREATE TABLE Upper(x)"),
        ),
    ])
    .unwrap();
    assert_eq!(schema.tables().count(), 4);
    assert_eq!(&*schema.table("UPPER").unwrap().name, "Upper");
    assert_eq!(schema.table("T").unwrap().indexes.len(), 2);
    assert_eq!(&*schema.index("i").unwrap().0.name, "t");
    assert_eq!(&*schema.view("v").unwrap().name, "V");
    assert_eq!(&*schema.trigger("r").unwrap().name, "R");
    assert!(schema.table("v").is_none() && schema.view("t").is_none());
    for name in ["sqlite_schema", "SQLite_Master"] {
        let table = schema.table(name).unwrap();
        assert_eq!(table.root, Some(PageNumber::MIN));
        assert_eq!(table.columns.len(), 5);
    }
}

#[test]
fn an_empty_database_has_the_table_of_its_schema() {
    let schema = Schema::empty().unwrap();
    assert_eq!(schema.tables().count(), 1);
    assert_eq!(read(&[]).unwrap(), schema);
}

#[test]
fn old_formats_ignore_descending() {
    let index = ("index", "i", "t", New, Some("CREATE INDEX i ON t(b DESC)"));
    for (format, expected) in [(1, false), (3, false), (4, true)] {
        let schema = read_with(&[T, T1, index], format, Limits::default()).unwrap();
        assert_eq!(schema.index("i").unwrap().1.parts[0].descending, expected);
    }
}

#[test]
fn a_foreign_key_is_deferred_only_if_it_says_both() {
    let sql = "CREATE TABLE t(a, b,
        c REFERENCES u DEFERRABLE INITIALLY DEFERRED,
        d REFERENCES u DEFERRABLE,
        e REFERENCES u NOT DEFERRABLE INITIALLY DEFERRED,
        f REFERENCES u DEFERRABLE INITIALLY IMMEDIATE,
        g REFERENCES u,
        FOREIGN KEY (a, b) REFERENCES u DEFERRABLE INITIALLY DEFERRED,
        FOREIGN KEY (a, b) REFERENCES u NOT DEFERRABLE INITIALLY DEFERRED)";
    let schema = read(&[("table", "t", "t", New, Some(sql))]).unwrap();
    let keys = &schema.table("t").unwrap().foreign_keys;
    let deferred: Vec<_> = keys.iter().map(|key| key.deferred).collect();
    assert_eq!(deferred, [true, false, false, false, false, true, false]);
}

fn why(error: &Error) -> String {
    match &error.kind {
        ErrorKind::Schema { object, why } => format!("{object}: {why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn damage_is_an_error_that_names_the_object() {
    let missing = "sqlite_autoindex_t_1: it is missing from the schema";
    let differs = "its name or type differs from its SQL";
    let w = "CREATE TABLE w(a PRIMARY KEY) WITHOUT ROWID";
    let cases: &[(&[Row<'_>], &str)] = &[
        (&[T], missing),
        (&[T, T1, T1], "sqlite_autoindex_t_1: it is there twice"),
        (&[T1], "sqlite_autoindex_t_1: no table has such an index"),
        (&[T, T1, T], "t: it is there twice"),
        (&[("table", "u", "u", New, T.4)], differs),
        (&[("view", "t", "t", New, T.4)], differs),
        (&[("table", "t", "u", New, T.4)], differs),
        (
            &[("table", "t", "t", Missing, T.4)],
            "t: it has no root page",
        ),
        (
            &[("table", "t", "t", Page(0), T.4)],
            "t: it has no root page",
        ),
        (
            &[("table", "t", "t", Page(1), T.4)],
            "t: it has no root page",
        ),
        (
            &[("table", "t", "t", Page(99), T.4)],
            "t: a root page outside the file",
        ),
        (
            &[("table", "t", "t", Page(-2), T.4)],
            "t: a root page outside the file",
        ),
        (
            &[T, ("index", T1.1, "t", Same, None)],
            "shares its root page",
        ),
        (
            &[
                T,
                T1,
                ("index", "i", "t", Same, Some("CREATE INDEX i ON t(b)")),
            ],
            "shares its root",
        ),
        (
            &[("index", "i", "t", New, Some("CREATE INDEX i ON t(b)"))],
            "its table does not exist",
        ),
        (
            &[
                T,
                T1,
                ("index", "t", "t", New, Some("CREATE INDEX t ON t(b)")),
            ],
            "it is there twice",
        ),
        (
            &[
                T,
                T1,
                ("index", "i", "t", New, Some("CREATE INDEX i ON t(c)")),
            ],
            "no such column: c",
        ),
        (
            &[("view", "v", "v", New, Some("CREATE VIEW v AS SELECT 1"))],
            "for what is not stored",
        ),
        (
            &[(
                "trigger",
                "r",
                "t",
                Page(0),
                Some("CREATE TRIGGER r INSERT ON t BEGIN SELECT 1; END"),
            )],
            "its table does not exist",
        ),
        (
            &[("table", "t", "t", New, Some("CREATE TABLE t(a"))],
            "not complete",
        ),
        (
            &[("table", "t", "t", New, Some("CREATE TABLE t(a); SELECT 1"))],
            "more than one",
        ),
        (&[("table", "t", "t", New, Some("CREATE TABLE t(a) "))], ""),
        (
            &[("table", "t", "t", New, Some("-- nothing"))],
            "no statement",
        ),
        (
            &[("table", "t", "t", New, Some("DROP TABLE t"))],
            "no CREATE statement",
        ),
        (
            &[("table", "t", "t", New, Some("EXPLAIN CREATE TABLE t(a)"))],
            "more than one",
        ),
        (
            &[("table", "t", "t", New, Some("CREATE TABLE t AS SELECT 1"))],
            "defined by a query",
        ),
        (
            &[
                ("table", "w", "w", New, Some(w)),
                ("index", "sqlite_autoindex_w_1", "w", New, None),
            ],
            "a root page for the table's own tree",
        ),
        (
            &[
                (
                    "table",
                    "f",
                    "f",
                    Page(0),
                    Some("CREATE VIRTUAL TABLE f USING fts5(a)"),
                ),
                ("index", "i", "f", New, Some("CREATE INDEX i ON f(a)")),
            ],
            "virtual tables may not be indexed",
        ),
    ];
    for (rows, expected) in cases {
        match read(rows) {
            Err(error) => assert!(why(&error).contains(expected), "{expected}: {error}"),
            Ok(_) => assert!(expected.is_empty(), "{expected}"),
        }
    }
}

#[test]
fn limits_are_no_damage() {
    let few = |objects, columns| read_with(&[T, T1], 4, Limits { objects, columns });
    assert!(few(2, 2).is_ok());
    for (schema, what) in [(few(1, 2), "objects in the schema"), (few(2, 1), "columns")] {
        let error = schema.unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Limit(name) if name == what),
            "{error}"
        );
    }
}

/// Neither many columns nor many constraints take long, though each is compared
/// with those before it.
#[test]
fn large_definitions_are_read_quickly() {
    let columns: Vec<_> = (0..2000).map(|n| format!("c{n}")).collect();
    let mut rows = Vec::new();
    let mut keys = Vec::new();
    for n in 0..20_000 {
        keys.push(format!("UNIQUE (c{}, c{}, c1)", n / 2000, n % 2000));
        rows.push(format!("sqlite_autoindex_t_{}", n + 1));
    }
    let sql = format!("CREATE TABLE t({}, {})", columns.join(","), keys.join(","));
    let mut all: Vec<Row<'_>> = vec![("table", "t", "t", New, Some(&sql))];
    all.extend(rows.iter().map(|name| ("index", &**name, "t", New, None)));
    let start = std::time::Instant::now();
    let schema = read(&all).unwrap();
    assert_eq!(schema.table("t").unwrap().indexes.len(), 20_000);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}
