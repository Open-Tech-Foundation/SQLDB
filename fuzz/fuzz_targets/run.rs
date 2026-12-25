//! Any text as queries on a table with awkward rows, some of them damaged.
//!
//! An input reaches this if a query runs.
#![no_main]

use std::cell::Cell;
use std::sync::LazyLock;
use std::time::Duration;

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use otf_sqldb_engine::{
    AllowAll, ErrorKind, Host, Limits, OwnedValue, QueryLimits, RunLimits, Schema, Session,
    compile, resolve,
};
use otf_sqldb_format::{Collation, KeyPart, PageNumber, Value, write_record};
use otf_sqldb_fuzz::{count, text};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage, Reader};
use otf_sqldb_syntax::{Options, parse};

const SQL: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT COLLATE nocase, c REAL, \
    d AS (e || a), e AS (b || c), f DEFAULT -1.5)";

static DATABASE: LazyLock<(Reader<MemoryStorage>, Schema)> = LazyLock::new(|| {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    let root = transaction.create_table().unwrap();
    let schema = [
        Value::Text(b"table"),
        Value::Text(b"t"),
        Value::Text(b"t"),
        Value::Integer(root.get().into()),
        Value::Text(SQL.as_bytes()),
    ];
    let schema = write_record(&schema);
    transaction.put_row(PageNumber::MIN, 1, &schema).unwrap();
    // Entries in and out of order, with and without a row.
    let index = transaction.create_index().unwrap();
    let schema = write_record(&[
        Value::Text(b"index"),
        Value::Text(b"i"),
        Value::Text(b"t"),
        Value::Integer(index.get().into()),
        Value::Text(b"CREATE INDEX i ON t(a, b)"),
    ]);
    transaction.put_row(PageNumber::MIN, 2, &schema).unwrap();
    for (place, entry) in [
        vec![Value::Null, Value::Null, Value::Integer(0)],
        vec![Value::Integer(5), Value::Null, Value::Integer(1)],
        vec![Value::Integer(4), Value::Text(b"x"), Value::Integer(-1)],
        vec![Value::Integer(6), Value::Text(b"x"), Value::Integer(77)],
        vec![Value::Text(b"cut"), Value::Null, Value::Text(b"no")],
        vec![Value::Text(b"e")],
    ]
    .iter()
    .enumerate()
    {
        // They are all put at the end.
        let last = KeyPart {
            value: Value::Blob(&[255; 9][..=place]),
            collation: Collation::Binary,
            descending: false,
        };
        transaction
            .put_entry(index, &[last], &write_record(entry))
            .unwrap();
    }
    let mut rows = [
        write_record(&[
            Value::Null,
            Value::Integer(i64::MIN),
            Value::Text(b"\xff\0a"),
            Value::Integer(3),
        ]),
        write_record(&[Value::Null, Value::Real(1e300), Value::Text(b" 12.5e")]),
        write_record(&[
            Value::Null,
            Value::Blob(&[7; 3000]),
            Value::Null,
            Value::Real(f64::INFINITY),
        ]),
        write_record(&[Value::Null, Value::Text(b"cut"), Value::Text(b"short")]),
    ];
    rows[3].pop();
    for (rowid, row) in (-1..).zip(&rows) {
        transaction.put_row(root, rowid, row).unwrap();
    }
    transaction.commit().unwrap();
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    (reader, schema)
});

struct Fixed;

impl Host for Fixed {
    fn now(&self) -> Option<i64> {
        Some(1_700_000_000_123)
    }

    fn local_offset(&self, at: i64) -> Option<i64> {
        // It changes, as with a summer time.
        Some(if at & 1 << 24 == 0 { 12_600 } else { 16_200 })
    }

    fn random(&self, bytes: &mut [u8]) -> bool {
        bytes.fill(0xa5);
        true
    }
}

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
    let (reader, schema) = &*DATABASE;
    let limits = QueryLimits::untrusted();
    let Ok(resolved) = resolve(&parsed, sql, schema, &AllowAll, &limits) else {
        return false;
    };
    let sound = |kind: &ErrorKind| assert!(!matches!(kind, ErrorKind::Internal(_)), "{kind:?}");
    let program = match compile(&resolved, &limits) {
        Ok(program) => program,
        Err(error) => {
            sound(&error.kind);
            return false;
        }
    };
    let given = [OwnedValue::Integer(3), OwnedValue::text("1x")];
    let most = RunLimits {
        steps: Some(100_000),
        ..RunLimits::untrusted()
    };
    let asked = Cell::new(0_u64);
    let stop = || {
        asked.set(asked.get() + 1);
        false
    };
    let session = Session {
        host: Some(&Fixed),
        ..Session::default()
    };
    let rows = program.run(reader, &given, most, Some(&stop));
    let mut rows = rows.within(session);
    let failed = loop {
        match rows.next() {
            Ok(Some(row)) => {
                for value in row.iter() {
                    match value {
                        OwnedValue::Real(value) => assert!(!value.is_nan()),
                        OwnedValue::Text(bytes) | OwnedValue::Blob(bytes) => {
                            assert!(bytes.len() <= most.length);
                        }
                        _ => {}
                    }
                }
            }
            Ok(None) => break None,
            Err(error) => break Some(error.kind),
        }
    };
    if let Some(kind) = failed {
        sound(&kind);
    }
    assert!(matches!(rows.next(), Ok(None)));
    assert!(asked.get() <= 101);
    true
}
