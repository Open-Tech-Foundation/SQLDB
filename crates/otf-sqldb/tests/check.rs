//! `integrity_check`, `quick_check` and `foreign_key_check`, on databases whose parts
//! were changed behind the back of the engine.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects
)]

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, MemoryStorage, Mode, Options, Policy,
    ReadOnly, Role, Storage, Value,
};
use otf_sqldb_engine::{Checker, Checking, Limits, QueryLimits, RunLimits, Schema, Session};
use otf_sqldb_format::{PageNumber, Record, Value as Stored, write_record};
use otf_sqldb_storage::{self as storage, Changes, Reader};

/// The rows of a query, as `a b | c d`.
fn rows(conn: &mut Connection<'_, MemoryStorage>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let values = row.values().map(|value| match value {
            Value::Null => "NULL".into(),
            Value::Integer(value) => value.to_string(),
            Value::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            other => format!("{other:?}"),
        });
        found.push(values.collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

/// Makes a database with a script, and then changes its pages.
fn changed(script: &str, change: impl FnOnce(&mut Changes<MemoryStorage>)) -> MemoryStorage {
    let place = MemoryStorage::default();
    let db = Database::open(place.another(), Options::default()).unwrap();
    db.connect().execute_script(script).unwrap();
    assert!(db.close().unwrap());
    let db = storage::Database::open(place.another(), storage::Options::default()).unwrap();
    let mut changes = db.write(Duration::ZERO).unwrap();
    change(&mut changes);
    changes.commit().unwrap();
    assert!(db.close().unwrap());
    place
}

fn open(place: &MemoryStorage) -> Database<MemoryStorage> {
    Database::open(place.another(), Options::default()).unwrap()
}

/// What `integrity_check` finds after the change.
fn found(script: &str, change: impl FnOnce(&mut Changes<MemoryStorage>)) -> String {
    let place = changed(script, change);
    rows(&mut open(&place).connect(), "PRAGMA integrity_check")
}

/// The root of what has a name, and its row in the schema.
fn root(changes: &Changes<MemoryStorage>, name: &str) -> (i64, PageNumber) {
    let mut cursor = changes.table(PageNumber::MIN);
    let mut more = cursor.first().unwrap();
    while more {
        let record = cursor.record().unwrap().unwrap();
        let values: Vec<_> = Record::parse(&record).unwrap().values().collect();
        if values[1] == Ok(Stored::Text(name.as_bytes())) {
            let Ok(Stored::Integer(root)) = values[3] else {
                panic!("no root");
            };
            let root = PageNumber::new(u32::try_from(root).unwrap()).unwrap();
            return (cursor.rowid().unwrap().unwrap(), root);
        }
        more = cursor.forward().unwrap();
    }
    panic!("no {name}");
}

/// Gives something in the schema another definition.
fn redefine(changes: &mut Changes<MemoryStorage>, name: &str, sql: &str) {
    let (rowid, _) = root(changes, name);
    let record = {
        let mut cursor = changes.table(PageNumber::MIN);
        assert!(cursor.seek_row(rowid).unwrap());
        let record = cursor.record().unwrap().unwrap();
        let mut values: Vec<_> = Record::parse(&record)
            .unwrap()
            .values()
            .map(Result::unwrap)
            .collect();
        values[4] = Stored::Text(sql.as_bytes());
        write_record(&values)
    };
    changes.put_row(PageNumber::MIN, rowid, &record).unwrap();
}

#[test]
fn nothing_is_wrong() {
    let place = changed(
        "CREATE TABLE p (id INTEGER PRIMARY KEY NOT NULL, a TEXT UNIQUE);
         CREATE TABLE c (id INTEGER PRIMARY KEY, p REFERENCES p, CHECK (p <> 5));
         CREATE INDEX i ON c (p, id DESC) WHERE p > 1;
         CREATE TABLE w (k PRIMARY KEY, v REAL NOT NULL) WITHOUT ROWID;
         CREATE VIEW v AS SELECT * FROM p;
         INSERT INTO p VALUES (1, 'a'), (2, NULL), (3, NULL);
         INSERT INTO c VALUES (1, 1), (2, 2), (3, NULL);
         INSERT INTO w VALUES (2, 1), ('x', 2.5);",
        |_| {},
    );
    let db = open(&place);
    let mut conn = db.connect();
    for sql in ["PRAGMA integrity_check", "PRAGMA main.QUICK_CHECK(3)"] {
        assert_eq!(rows(&mut conn, sql), "ok");
    }
    assert_eq!(rows(&mut conn, "PRAGMA integrity_check(c)"), "ok");
    assert_eq!(
        rows(&mut conn, "PRAGMA integrity_check(sqlite_schema)"),
        "ok"
    );
    assert_eq!(rows(&mut conn, "PRAGMA foreign_key_check"), "");
    let checked = conn.query("PRAGMA quick_check", &[]).unwrap();
    assert_eq!(&*checked.names()[0], "quick_check");
    drop(checked);
    // In a script the answer is dropped.
    conn.execute_script("PRAGMA integrity_check; PRAGMA foreign_key_check(c)")
        .unwrap();

    // Rows can be older than a column, also where they are found by their key.
    let place = changed(
        "CREATE TABLE t (a INTEGER, b, PRIMARY KEY (a)) WITHOUT ROWID;
         CREATE INDEX i ON t (b); INSERT INTO t VALUES (1, 2), (2, 1)",
        |changes| {
            let sql = "CREATE TABLE t (a INTEGER, b, c TEXT DEFAULT 'c' NOT NULL, \
                       PRIMARY KEY (a)) WITHOUT ROWID";
            redefine(changes, "t", sql);
        },
    );
    let db = open(&place);
    assert_eq!(rows(&mut db.connect(), "PRAGMA integrity_check"), "ok");

    // An empty database is sound too.
    let db = open(&MemoryStorage::default());
    assert_eq!(rows(&mut db.connect(), "PRAGMA integrity_check"), "ok");
}

#[test]
fn rows_break_what_the_schema_demands() {
    let script = "CREATE TABLE t (id INTEGER PRIMARY KEY, a, b, c);
        INSERT INTO t VALUES (1, 1, 'x', 2), (7, NULL, 5, '3'), (9, 2, x'00', 'y')";
    let with = |sql: &str| found(script, |changes| redefine(changes, "t", sql));
    assert_eq!(
        with("CREATE TABLE t (id INTEGER PRIMARY KEY, a NOT NULL, b TEXT, c INT)"),
        "NULL value in t.a, row 7 | NUMERIC value in t.b, row 7 | TEXT value in t.c, row 7"
    );
    assert_eq!(
        with("CREATE TABLE t (id INTEGER PRIMARY KEY, a REAL, b TEXT, c ANY) STRICT"),
        "non-TEXT value in t.b, row 7 | non-TEXT value in t.b, row 9"
    );
    // One problem for each row, and none where the outcome is `NULL`.
    assert_eq!(
        with(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a CHECK (a = 1), b, c, \
             CHECK (id < 9), CHECK (c <> 2))"
        ),
        "CHECK constraint failed in t, row 1 | CHECK constraint failed in t, row 9"
    );
    // The rows are older than the column.
    assert_eq!(
        with("CREATE TABLE t (id INTEGER PRIMARY KEY, a, b, c, d INT NOT NULL DEFAULT 3)"),
        "ok"
    );
    assert_eq!(
        with("CREATE TABLE t (id INTEGER PRIMARY KEY, a, b, c, d TEXT AS (a || 1) NOT NULL)"),
        "NULL value in t.d, row 7"
    );
}

#[test]
fn an_index_does_not_match_its_table() {
    let script = "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT);
        CREATE INDEX i ON t (a COLLATE NOCASE);
        INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z')";
    let row = |text: &str| write_record(&[Stored::Null, Stored::Text(text.as_bytes())]);
    let put = |text: &'static str| {
        found(script, move |changes| {
            let (_, table) = root(changes, "t");
            changes.put_row(table, 2, &row(text)).unwrap();
        })
    };
    assert_eq!(put("w"), "row 2 missing from index i");
    assert_eq!(put("Y"), "row 2 values differ from index i");
    let surplus = found(script, |changes| {
        let (_, table) = root(changes, "t");
        assert!(changes.remove_row(table, 2).unwrap());
    });
    assert_eq!(surplus, "wrong # of entries in index i");
    let more = found(script, |changes| {
        let (_, table) = root(changes, "t");
        changes.put_row(table, 4, &row("a")).unwrap();
    });
    assert_eq!(
        more,
        "row 4 missing from index i | wrong # of entries in index i"
    );
    // Of another index than the rows: in another order, or of other rows.
    let other = |sql: &'static str| found(script, move |changes| redefine(changes, "i", sql));
    let backwards = other("CREATE INDEX i ON t (a COLLATE NOCASE DESC)");
    let order = "entry 2 out of order in index i | entry 3 out of order in index i";
    assert!(backwards.ends_with(order), "{backwards}");
    assert_eq!(
        other("CREATE INDEX i ON t (a COLLATE NOCASE) WHERE id < 3"),
        "wrong # of entries in index i"
    );
    // Entries too short and too long.
    let short = other("CREATE INDEX i ON t (a COLLATE NOCASE, a, a)");
    let few = "cannot check index i: a row: damaged database: an index entry with too few values";
    assert!(short.ends_with(few), "{short}");
    let long = found(
        "CREATE TABLE t (a, b); CREATE INDEX i ON t (a, b); INSERT INTO t VALUES (1, 1)",
        |changes| redefine(changes, "i", "CREATE INDEX i ON t (a)"),
    );
    let surplus = "rowid not at end-of-record for entry 1 of index i";
    assert!(long.ends_with(surplus), "{long}");
    let unknown = other("CREATE INDEX i ON t (a COLLATE klingon)");
    assert!(unknown.contains("cannot check"), "{unknown}");
}

#[test]
fn keys_that_are_not_unique() {
    let script = "CREATE TABLE t (id INTEGER PRIMARY KEY, a, b);
        CREATE INDEX i ON t (a, b);
        INSERT INTO t VALUES (1, 1, 1), (2, 1, 1), (3, 1, NULL), (4, 1, NULL)";
    let unique = "CREATE UNIQUE INDEX i ON t (a, b)";
    let found_with = |table: &str| {
        found(script, |changes| {
            redefine(changes, "i", unique);
            redefine(changes, "t", table);
        })
    };
    // `NULL` is equal to nothing.
    assert_eq!(
        found_with("CREATE TABLE t (id INTEGER PRIMARY KEY, a, b)"),
        "non-unique entry in index i"
    );
    // But where it is not allowed.
    let twice = found_with("CREATE TABLE t (id INTEGER PRIMARY KEY, a, b NOT NULL)");
    assert_eq!(twice.matches("non-unique entry in index i").count(), 2);

    let keyed = found(
        "CREATE TABLE t (a, b, PRIMARY KEY (a DESC)) WITHOUT ROWID;
         INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
        |changes| {
            let sql = "CREATE TABLE t (a, b, PRIMARY KEY (a)) WITHOUT ROWID";
            redefine(changes, "t", sql);
        },
    );
    assert_eq!(
        keyed,
        "row 2 not in PRIMARY KEY order for t | row 3 not in PRIMARY KEY order for t"
    );
    // The same key twice, and with it the same entry.
    let twice = found(
        "CREATE TABLE t (a, b, c, PRIMARY KEY (a, c)) WITHOUT ROWID; CREATE INDEX i ON t (b);
         INSERT INTO t VALUES (1, 1, 1), (1, 1, 2)",
        |changes| {
            let sql = "CREATE TABLE t (a, b, c, PRIMARY KEY (a)) WITHOUT ROWID";
            redefine(changes, "t", sql);
        },
    );
    assert!(
        twice.contains("row 2 not in PRIMARY KEY order for t"),
        "{twice}"
    );
    assert!(twice.contains("entry 2 out of order in index i"), "{twice}");
}

#[test]
fn what_is_asked_for() {
    let script = "CREATE TABLE t (a, b); CREATE TABLE u (a, b); CREATE INDEX i ON t (a);
        INSERT INTO t VALUES (1, NULL), (2, NULL), (3, NULL); INSERT INTO u SELECT * FROM t";
    let place = changed(script, |changes| {
        redefine(changes, "t", "CREATE TABLE t (a, b NOT NULL)");
        redefine(changes, "u", "CREATE TABLE u (a, b NOT NULL)");
        redefine(changes, "i", "CREATE INDEX i ON t (a + 1)");
    });
    let db = open(&place);
    let mut conn = db.connect();
    let mut count = |sql: &str| rows(&mut conn, sql).split(" | ").count();
    assert_eq!(count("PRAGMA integrity_check"), 9);
    assert_eq!(count("PRAGMA integrity_check(4)"), 4);
    assert_eq!(count("PRAGMA integrity_check('5')"), 5);
    assert_eq!(count("PRAGMA integrity_check(u)"), 3);
    // The rows are not looked up in the index.
    assert_eq!(count("PRAGMA quick_check"), 6);

    for sql in ["0", "-1", "1.5"].map(|most| format!("PRAGMA integrity_check({most})")) {
        assert_eq!(
            conn.query(&sql, &[]).unwrap_err().code(),
            ErrorCode::Invalid
        );
    }
    for sql in [
        "PRAGMA integrity_check(none)",
        "PRAGMA foreign_key_check(none)",
        "PRAGMA temp.quick_check",
    ] {
        assert_eq!(conn.query(sql, &[]).unwrap_err().code(), ErrorCode::NoSuch);
    }
    // It gives rows, so it is no statement to execute.
    assert!(conn.execute("PRAGMA integrity_check(5)", &[]).is_err());
}

#[test]
fn keys_without_a_parent() {
    let db = open(&MemoryStorage::default());
    let mut conn = db.connect();
    conn.execute_script(
        "PRAGMA foreign_keys = OFF;
         CREATE TABLE p (id INTEGER PRIMARY KEY, a TEXT COLLATE NOCASE UNIQUE);
         CREATE TABLE c (x REFERENCES p, y REFERENCES p (a));
         CREATE TABLE w (k PRIMARY KEY, g REFERENCES gone) WITHOUT ROWID;
         INSERT INTO p VALUES (1, 'a'), (2, '7');
         INSERT INTO c VALUES (1, 'A'), ('2', 7), (NULL, NULL), (3, 'b'), ('x', NULL);
         INSERT INTO w VALUES ('k', 1), ('l', NULL)",
    )
    .unwrap();
    let all = "c 4 p 0 | c 4 p 1 | c 5 p 1 | w NULL gone 0";
    let sorted = |found: String| {
        let mut lines: Vec<&str> = found.split(" | ").collect();
        lines.sort_unstable();
        lines.join(" | ")
    };
    assert_eq!(sorted(rows(&mut conn, "PRAGMA foreign_key_check")), all);
    assert_eq!(
        rows(&mut conn, "PRAGMA foreign_key_check(w)"),
        "w NULL gone 0"
    );
    // Such a row does not make the database damaged.
    assert_eq!(rows(&mut conn, "PRAGMA integrity_check"), "ok");
    // What a transaction has not committed counts.
    let mut tx = conn.begin(Mode::Write).unwrap();
    tx.execute("DELETE FROM c WHERE rowid > 3", &[]).unwrap();
    assert_eq!(rows(&mut tx, "PRAGMA foreign_key_check(c)"), "");
    assert_eq!(rows(&mut tx, "PRAGMA integrity_check"), "ok");
    drop(tx);
    let wrong = "CREATE TABLE d (x REFERENCES p (none))";
    conn.execute(wrong, &[]).unwrap();
    let error = conn.query("PRAGMA foreign_key_check", &[]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "foreign key mismatch - \"d\" referencing \"p\""
    );
}

#[test]
fn keys_are_checked_in_the_rows_and_not_in_an_index() {
    let place = changed(
        "PRAGMA foreign_keys = OFF;
         CREATE TABLE t (id INTEGER PRIMARY KEY, a, b REFERENCES gone);
         CREATE INDEX i ON t (a);
         INSERT INTO t VALUES (1, NULL, 5), (2, 6, NULL)",
        |changes| redefine(changes, "i", "CREATE INDEX i ON t (b)"),
    );
    let db = open(&place);
    let found = rows(&mut db.connect(), "PRAGMA foreign_key_check");
    assert_eq!(found, "t 1 gone 0");
}

#[test]
fn a_damaged_file_is_no_error() {
    let script = "CREATE TABLE t (a); CREATE INDEX i ON t (a); CREATE TABLE u (a NOT NULL);
        INSERT INTO t VALUES (1), (2); INSERT INTO u VALUES (1)";
    // The first byte of a page says what it is.
    let broken = found(script, |changes| {
        let (_, page) = root(changes, "t");
        changes.change(page).unwrap()[0] = 77;
        redefine(changes, "u", "CREATE TABLE u (a NOT NULL CHECK (a = 2))");
    });
    let lines: Vec<&str> = broken.split(" | ").collect();
    assert!(lines[0].starts_with("page 2: "), "{broken}");
    assert!(broken.contains("cannot check the rows of t: "), "{broken}");
    // The rest is checked all the same.
    assert!(broken.contains("CHECK constraint failed in u, row 1"));

    // Not even the schema makes sense.
    let nonsense = found(script, |changes| redefine(changes, "t", "CREATE nonsense"));
    assert!(
        nonsense.starts_with("cannot read the schema: "),
        "{nonsense}"
    );
    // No more than were asked for.
    let both = changed(script, |changes| {
        let (_, page) = root(changes, "t");
        changes.change(page).unwrap()[0] = 77;
        redefine(changes, "u", "CREATE nonsense");
    });
    let one = rows(&mut open(&both).connect(), "PRAGMA integrity_check(1)");
    assert!(one.starts_with("page ") && !one.contains(" | "), "{one}");
    // One table whose definition does not work does not hide the others.
    let one = found(script, |changes| {
        redefine(changes, "t", "CREATE TABLE t (a CHECK (nofunction(a)))");
        redefine(changes, "u", "CREATE TABLE u (a TEXT)");
    });
    assert_eq!(
        one.matches(" | ").count(),
        1,
        "one for each table, and the index is right: {one}"
    );
    assert!(one.starts_with("cannot check the rows of t: no such function"));
    assert!(one.ends_with("NUMERIC value in u.a, row 1"));
}

#[test]
fn a_page_changed_within_the_transaction() {
    let place = MemoryStorage::default();
    let db = open(&place);
    let mut conn = db.connect();
    let script = "CREATE TABLE t (a, b); CREATE INDEX i ON t (a);
        INSERT INTO t WITH n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 500)
        SELECT x, zeroblob(x) FROM n";
    conn.execute_script(script).unwrap();
    let mut tx = conn.begin(Mode::Write).unwrap();
    // The freelist is another now, and the header says so only in the end.
    tx.execute_script("DELETE FROM t WHERE a > 20; CREATE TABLE u (a)")
        .unwrap();
    assert_eq!(rows(&mut tx, "PRAGMA integrity_check"), "ok");
    assert_eq!(rows(&mut tx, "PRAGMA quick_check(t)"), "ok");
    tx.commit().unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA integrity_check"), "ok");
}

struct NoChecks;

impl Policy for NoChecks {
    fn allows(&self, access: &Access<'_>) -> bool {
        !matches!(access.action, Action::Pragma { name, .. } if name.ends_with("_check"))
    }
}

#[test]
fn it_can_be_refused_stopped_and_limited() {
    let place = changed(
        "CREATE TABLE t (a, b); CREATE INDEX i ON t (a);
         INSERT INTO t WITH n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3000)
         SELECT x, 'text' FROM n",
        |changes| redefine(changes, "t", "CREATE TABLE t (a, b INT CHECK (b = 1))"),
    );
    let with = |options: Options, sql: &str| {
        let db = Database::open(place.another(), options).unwrap();
        let mut conn = db.connect();
        conn.query(sql, &[]).err().map(|error| error.code())
    };
    let checks = [
        "PRAGMA integrity_check(9)",
        "PRAGMA quick_check(t)",
        "PRAGMA foreign_key_check(t)",
    ];
    for sql in checks {
        // They change nothing.
        let mut options = Options::default();
        options.policy = Arc::new(ReadOnly);
        assert_eq!(with(options, sql), None);
        let mut options = Options::default();
        options.policy = Arc::new(NoChecks);
        assert_eq!(with(options, sql), Some(ErrorCode::Denied));
    }
    // Work is limited, whether the pages take it, the rows or the entries.
    let all = "PRAGMA integrity_check(1000000)";
    for (steps, enough) in [
        (5, false),
        (2000, false),
        (30_000, false),
        (10_000_000, true),
    ] {
        let mut options = Options::default();
        options.running.steps = Some(steps);
        let expected = (!enough).then_some(ErrorCode::LimitExceeded);
        assert_eq!(with(options, all), expected, "{steps}");
    }
    let mut options = Options::default();
    options.running.memory = 20_000;
    assert_eq!(with(options, all), Some(ErrorCode::LimitExceeded));
}

/// A `REAL` column can hold a text that looks like a number, in a file that something
/// else wrote. SQLite shows it as it is.
#[test]
fn a_text_in_a_real_column_stays_one() {
    let place = changed(
        "CREATE TABLE t (a, b); INSERT INTO t VALUES ('12', 3)",
        |changes| redefine(changes, "t", "CREATE TABLE t (a REAL, b REAL)"),
    );
    let db = open(&place);
    let mut conn = db.connect();
    let sql = "SELECT typeof(a), a, typeof(b) FROM t";
    assert_eq!(rows(&mut conn, sql), "text 12 real");
    assert_eq!(
        rows(&mut conn, "PRAGMA integrity_check"),
        "TEXT value in t.a, row 1"
    );
}

/// The storage of a database is only looked at.
#[test]
fn nothing_is_written() {
    let place = changed("CREATE TABLE t (a); INSERT INTO t VALUES (1)", |_| {});
    let before = place.size(Role::Wal).unwrap();
    let db = open(&place);
    rows(&mut db.connect(), "PRAGMA integrity_check");
    assert_eq!(place.size(Role::Wal).unwrap(), before);
}

const LARGE: &str = "CREATE TABLE t (a); CREATE INDEX i ON t (a); CREATE INDEX j ON t (a);
    INSERT INTO t VALUES (zeroblob(1000000))";

/// Leaves only the entries, so that no limit on the row itself serves.
fn without_the_row(changes: &mut Changes<MemoryStorage>) {
    let (_, table) = root(changes, "t");
    assert!(changes.remove_row(table, 1).unwrap());
}

/// An entry can be much work: its pages, and then its bytes.
#[test]
fn large_rows_count() {
    let place = changed(LARGE, without_the_row);
    let code = |steps, length| {
        let mut options = Options::default();
        options.running.steps = Some(steps);
        options.running.length = length;
        let db = Database::open(place.another(), options).unwrap();
        let mut conn = db.connect();
        let found = conn.query("PRAGMA quick_check", &[]);
        found.err().map(|error| (error.code(), error.to_string()))
    };
    // About 750 pages, 250 of them free now, and 31,000 for the entries.
    for steps in [300, 5000] {
        let (code, text) = code(steps, 2_000_000).unwrap();
        assert_eq!(code, ErrorCode::LimitExceeded, "{text}");
    }
    assert_eq!(code(100_000, 2_000_000), None);
    assert_eq!(code(100_000, 900_000).unwrap().0, ErrorCode::LimitExceeded);
}

/// Pages count even where there is no row at all.
#[test]
fn free_pages_count() {
    let script = "CREATE TABLE t (a); INSERT INTO t VALUES (zeroblob(1000000)); DROP TABLE t";
    let place = changed(script, |_| {});
    for (steps, expected) in [(100, Some(ErrorCode::LimitExceeded)), (2000, None)] {
        let mut options = Options::default();
        options.running.steps = Some(steps);
        let db = Database::open(place.another(), options).unwrap();
        let mut conn = db.connect();
        let found = conn.query("PRAGMA integrity_check", &[]);
        assert_eq!(found.err().map(|error| error.code()), expected);
    }
}

#[test]
fn it_asks_whether_to_stop() {
    let place = changed(LARGE, without_the_row);
    let reader = Reader::open(place).unwrap().unwrap();
    // Before each page.
    let asked = Cell::new(0_u32);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 10
    };
    assert!(reader.check_with(None, 9, &stop).unwrap().is_empty());
    assert_eq!(asked.get(), 11);

    let format = reader.header().schema_format;
    let schema = Schema::read(&reader, format, Limits::default(), &Default::default());
    let schema = schema.unwrap();
    let asked = Cell::new(0_u32);
    let stop = || {
        asked.set(asked.get() + 1);
        // Once for the rows, and once for each entry.
        asked.get() > 2
    };
    let checking = Checking {
        query: &QueryLimits::default(),
        run: RunLimits::default(),
        stop: Some(&stop),
        session: Session::default(),
        quick: true,
        most: 9,
    };
    let mut checker = Checker::new(&reader, &checking, Vec::new());
    let table = schema.table("t").unwrap();
    let error = checker.table(&schema, table).unwrap_err();
    assert_eq!(error.code(), ErrorCode::Interrupted);
}
