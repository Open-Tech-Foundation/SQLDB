//! Any arguments for the functions that take a text apart.
//!
//! An input reaches this if a function gives a value.
#![no_main]

use std::sync::LazyLock;
use std::time::Duration;

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_engine::{
    AllowAll, ErrorKind, Host, Limits, OwnedValue, QueryLimits, RunLimits, Schema, Session,
    compile, resolve,
};
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage, Reader};
use otf_sqldb_syntax::{Options, parse};

const NAMES: [&str; 22] = [
    "date",
    "time",
    "datetime",
    "julianday",
    "unixepoch",
    "strftime",
    "timediff",
    "format",
    "substr",
    "instr",
    "replace",
    "trim",
    "ltrim",
    "rtrim",
    "hex",
    "unhex",
    "unistr",
    "unicode",
    "round",
    "quote",
    "unistr_quote",
    "length",
];

static EMPTY: LazyLock<(Reader<MemoryStorage>, Schema)> = LazyLock::new(|| {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    drop(database.write(Duration::ZERO).unwrap());
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    (reader, schema)
});

struct Zone(i64);

impl Host for Zone {
    fn now(&self) -> Option<i64> {
        Some(self.0)
    }

    fn local_offset(&self, at: i64) -> Option<i64> {
        Some(self.0 ^ at)
    }

    fn random(&self, _: &mut [u8]) -> bool {
        false
    }
}

// The function by the first byte, then its arguments, each after a byte for its type and
// up to a byte that ends it.
fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    let name = NAMES[usize::from(*first) % NAMES.len()];
    let given: Vec<_> = rest
        .split(|byte| *byte == 0xfe)
        .take(8)
        .map(|part| {
            let (kind, bytes) = part.split_first().unwrap_or((&0, &[]));
            let mut number = [0; 8];
            for (to, from) in number.iter_mut().zip(bytes) {
                *to = *from;
            }
            match kind % 8 {
                0 => OwnedValue::Null,
                1 => OwnedValue::Integer(i64::from_le_bytes(number)),
                2 if !f64::from_le_bytes(number).is_nan() => {
                    OwnedValue::Real(f64::from_le_bytes(number))
                }
                3 => OwnedValue::Blob(bytes.into()),
                _ => OwnedValue::Text(bytes.into()),
            }
        })
        .collect();
    let places: Vec<_> = (1..=given.len()).map(|place| format!("?{place}")).collect();
    let sql = format!("SELECT {name}({})", places.join(", "));
    let parsed = parse(&sql, 0, &Options::default()).unwrap().unwrap();
    let (reader, schema) = &*EMPTY;
    let limits = QueryLimits::default();
    // Too many arguments, or too few.
    let Ok(resolved) = resolve(&parsed, &sql, schema, &AllowAll, &limits) else {
        return false;
    };
    let program = compile(&resolved, &limits).unwrap();
    let most = RunLimits {
        steps: Some(100_000),
        ..RunLimits::untrusted()
    };
    let zone = Zone(i64::from(*first) << 33);
    let session = Session {
        host: Some(&zone),
        ..Session::default()
    };
    let mut rows = program.run(reader, &given, most, None).within(session);
    match rows.next() {
        Ok(row) => {
            let row = row.unwrap();
            let value = row.iter().next().unwrap();
            match value {
                OwnedValue::Text(bytes) | OwnedValue::Blob(bytes) => {
                    assert!(bytes.len() <= most.length);
                    if name == "date" {
                        let text = std::str::from_utf8(bytes).unwrap();
                        let text = text.strip_prefix('-').unwrap_or(text);
                        assert_eq!(text.len(), 10, "{text}");
                    }
                }
                OwnedValue::Real(value) => assert!(!value.is_nan()),
                _ => {}
            }
            true
        }
        Err(error) => {
            assert!(!matches!(error.kind, ErrorKind::Internal(_)), "{error}");
            false
        }
    }
}
