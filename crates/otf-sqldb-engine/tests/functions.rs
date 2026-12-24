//! What functions take from the host, and their limits. What they answer is compared
//! with SQLite in `referee/tests/results.rs`.
#![allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]

use std::cell::Cell;

use otf_sqldb_engine::{
    AllowAll, Error, ErrorKind, Host, Limits, OwnedValue, QueryLimits, RunLimits, Schema, Session,
    System, compile, resolve,
};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, parse};

/// A clock that goes on by a day each time it is asked, and a zone an hour ahead.
#[derive(Default)]
struct Ours(Cell<i64>);

impl Host for Ours {
    fn now(&self) -> Option<i64> {
        self.0.set(self.0.get() + 86_400_000);
        Some(self.0.get())
    }

    fn local_offset(&self, _: i64) -> Option<i64> {
        Some(3600)
    }

    fn random(&self, bytes: &mut [u8]) -> bool {
        bytes.fill(0x80);
        // The least integer there is.
        if let Some((last, rest)) = bytes.split_last_mut() {
            rest.fill(0);
            *last = 0x80;
        }
        true
    }
}

fn run(sql: &str, session: Session<'_>, most: RunLimits) -> Result<Vec<OwnedValue>, Error> {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let reader = database.read();
    let schema = Schema::read(&reader, 4, Limits::default(), &Options::default()).unwrap();
    let limits = QueryLimits::default();
    let parsed = parse(sql, 0, &Options::default())?.unwrap();
    let program = compile(
        &resolve(&parsed, sql, &schema, &AllowAll, &limits)?,
        &limits,
    )?;
    let mut rows = program.run(&reader, &[], most, None).within(session);
    let row = rows.next()?.unwrap();
    Ok(row.iter().cloned().collect())
}

fn asked(sql: &str, host: &dyn Host) -> Result<String, String> {
    let session = Session {
        host: Some(host),
        changes: 3,
        total_changes: 5,
        last_insert_rowid: 7,
    };
    let row = run(sql, session, RunLimits::default()).map_err(|error| error.to_string())?;
    let texts = row.iter().map(|value| match value {
        OwnedValue::Null => "NULL".to_owned(),
        OwnedValue::Integer(value) => value.to_string(),
        OwnedValue::Real(value) => format!("{value:?}"),
        OwnedValue::Text(bytes) => String::from_utf8(bytes.to_vec()).unwrap(),
        OwnedValue::Blob(bytes) => format!("{} bytes", bytes.len()),
    });
    Ok(texts.collect::<Vec<_>>().join(" "))
}

#[test]
fn a_statement_asks_for_the_time_once() {
    let host = Ours::default();
    let sql = "SELECT CURRENT_DATE, CURRENT_TIME, CURRENT_TIMESTAMP, date(), date('now'), \
        unixepoch('subsec'), strftime('%Y')";
    let one = "1970-01-02 00:00:00 1970-01-02 00:00:00 1970-01-02 1970-01-02 86400.0 1970";
    assert_eq!(asked(sql, &host).unwrap(), one);
    let next = asked("SELECT datetime('now', 'localtime'), 1", &host);
    assert_eq!(next.unwrap(), "1970-01-03 01:00:00 1");
    let back = asked("SELECT datetime('2020-01-01 12:00', 'utc')", &host);
    assert_eq!(back.unwrap(), "2020-01-01 11:00:00");
}

/// A zone that is only known from 1970 to 2037, as in many systems.
struct Known;

impl Host for Known {
    fn now(&self) -> Option<i64> {
        None
    }

    fn local_offset(&self, at: i64) -> Option<i64> {
        (0..2_145_916_800).contains(&at).then_some(3600)
    }

    fn random(&self, _: &mut [u8]) -> bool {
        false
    }
}

#[test]
fn a_zone_is_asked_only_for_years_it_knows() {
    let sql = "SELECT datetime('1960-02-29 23:30', 'localtime'), \
        datetime('2050-12-31 23:30', 'localtime'), datetime('0000-01-01', 'localtime'), \
        datetime('1970-01-01', 'localtime')";
    let local = "1960-03-01 00:30:00 2051-01-01 00:30:00 0000-01-01 01:00:00 1970-01-01 01:00:00";
    assert_eq!(asked(sql, &Known).unwrap(), local);
}

#[test]
fn what_the_session_says() {
    let sql = "SELECT changes(), total_changes(), last_insert_rowid()";
    assert_eq!(asked(sql, &Ours::default()).unwrap(), "3 5 7");
    let version = asked("SELECT sqlite_version(), sqldb_version()", &Ours::default());
    let own = env!("CARGO_PKG_VERSION");
    assert_eq!(version.unwrap(), format!("3.55.0 {own}"));
}

#[test]
fn random_never_gives_what_abs_cannot_take() {
    let sql = "SELECT random(), abs(random()), randomblob(3), randomblob(-1)";
    let most = i64::MAX;
    assert_eq!(
        asked(sql, &Ours::default()).unwrap(),
        format!("-{most} {most} 3 bytes 1 bytes")
    );
}

#[test]
fn the_system_is_there_without_asking() {
    let host = System::default();
    let sql = "SELECT date() > '2025', random() <> random(), randomblob(16) <> randomblob(16), \
        length(randomblob(13))";
    assert_eq!(asked(sql, &host).unwrap(), "1 1 1 13");
    let why = asked("SELECT datetime('now', 'localtime')", &host).unwrap_err();
    assert!(why.contains("no time zone"), "{why}");
}

#[test]
fn without_a_host_it_says_what_is_missing() {
    for (sql, what) in [
        ("SELECT CURRENT_TIME", "no clock"),
        ("SELECT date('now')", "no clock"),
        ("SELECT date('2020-01-01', 'localtime')", "no time zone"),
        ("SELECT time('12:00', 'utc')", "no time zone"),
        ("SELECT random()", "no randomness"),
        ("SELECT randomblob(4)", "no randomness"),
    ] {
        let error = run(sql, Session::default(), RunLimits::default()).unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Unsupported(_)), "{sql}");
        assert!(error.to_string().contains(what), "{sql}: {error}");
    }
    // These need none.
    let sql = "SELECT date(0), time('12:00'), last_insert_rowid()";
    assert!(run(sql, Session::default(), RunLimits::default()).is_ok());
}

/// Values are refused before there is memory for them.
#[test]
fn long_values_are_refused() {
    let host = System::default();
    let session = Session {
        host: Some(&host),
        ..Session::default()
    };
    let most = RunLimits {
        length: 1000,
        ..RunLimits::default()
    };
    for sql in [
        "SELECT zeroblob(1001)",
        "SELECT zeroblob(9223372036854775807)",
        "SELECT randomblob(9223372036854775807)",
        "SELECT hex(zeroblob(501))",
        "SELECT quote(zeroblob(499))",
        "SELECT format('%2147483647d', 1)",
        "SELECT format('%.2147483647d', 1)",
        "SELECT format('%.2147483647f', 1)",
        "SELECT format('%!.900f', 1e200)",
        "SELECT format('%.*c', 2000000000, 'x')",
        "SELECT format('%600s%600s', '', '')",
        "SELECT replace(hex(zeroblob(400)), '0', 'ab')",
        "SELECT concat(hex(zeroblob(400)), hex(zeroblob(400)))",
        "SELECT concat_ws(hex(zeroblob(400)), 1, 2, 3)",
        "SELECT strftime(replace(hex(zeroblob(100)), '0', '%F'), 0)",
    ] {
        let error = run(sql, session, most).unwrap_err();
        let long = matches!(error.kind, ErrorKind::Limit("the bytes of a value"));
        assert!(long, "{sql}: {error}");
    }
    for sql in [
        "SELECT zeroblob(1000)",
        "SELECT hex(zeroblob(500))",
        "SELECT randomblob(1000)",
        "SELECT replace(hex(zeroblob(250)), '0', 'ab')",
        "SELECT format('%1000d', 1)",
    ] {
        assert!(run(sql, session, most).is_ok(), "{sql}");
    }
}

/// Searches that take the square of the length count as work.
#[test]
fn slow_searches_reach_the_limit() {
    let most = RunLimits {
        steps: Some(2_000_000),
        ..RunLimits::default()
    };
    let long = "replace(hex(zeroblob(200000)), '00', 'aa')";
    for sql in [
        format!("SELECT instr({long}, replace(hex(zeroblob(100000)), '00', 'aa') || 'b')"),
        format!("SELECT replace({long}, replace(hex(zeroblob(100000)), '00', 'aa') || 'b', '')"),
        format!("SELECT trim({long}, replace(hex(zeroblob(100000)), '00', 'b') || 'a')"),
        format!("SELECT unhex(replace({long}, 'a', '-'), {long} || '-')"),
    ] {
        let error = run(&sql, Session::default(), most).unwrap_err();
        assert!(
            matches!(error.kind, ErrorKind::Limit("instructions run")),
            "{sql}: {error}"
        );
    }
}

/// Answers that SQLite gives too.
const KNOWN: &str = include_str!("functions.txt");

#[test]
fn known_answers() {
    let host = Ours::default();
    let mut lines = KNOWN.lines();
    let mut count = 0;
    while let (Some(sql), Some(answer)) = (lines.next(), lines.next()) {
        let ours = asked(sql, &host).unwrap_or_else(|error| format!("error: {error}"));
        assert_eq!(ours.escape_debug().to_string(), answer, "{sql}");
        count += 1;
    }
    assert!(count > 30, "{count}");
}

/// Making a long value is work, though it takes one step.
#[test]
fn long_random_values_are_work() {
    let host = System::default();
    let steps = |sql: &str| {
        let session = Session {
            host: Some(&host),
            ..Session::default()
        };
        let most = RunLimits {
            steps: Some(1000),
            ..RunLimits::default()
        };
        run(sql, session, most)
    };
    assert!(steps("SELECT randomblob(10)").is_ok());
    let error = steps("SELECT length(randomblob(10000000))").unwrap_err();
    assert!(matches!(error.kind, ErrorKind::Limit(_)), "{error}");
}
