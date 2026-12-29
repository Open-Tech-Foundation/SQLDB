//! Any bytes as JSON or JSONB, a path into it, and a function of both.
//!
//! An input reaches this if the JSON is read.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target, fuzzer_mutate};
use otf_sqldb::{Database, ErrorCode, MemoryStorage, Options, Value};
use otf_sqldb_fuzz::{count, text};

// The first byte says whether it is a blob, how it is walked, and which function has it. The path follows, up to
// a byte that ends it.
fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fuzz_mutator!(|data: &mut [u8], size: usize, most: usize, seed: u32| {
    // The JSON itself, if it is a text. The path and the rest change byte by byte.
    let json = data[..size].iter().position(|byte| *byte == 0xfe);
    match json {
        Some(end) if data[0] & 1 == 0 && seed % 8 > 0 => {
            text::mutate(data, size, most, seed / 8, end + 1, &text::JSON)
        }
        _ => fuzzer_mutate(data, size, most),
    }
});

/// Functions that make JSON or JSONB of `?1`, with the path `?2`, and what they are as
/// the other.
const MADE: &[(&str, &str)] = &[
    ("json(?1)", "jsonb(?1)"),
    ("json_set(?1, ?2, 'x')", "jsonb_set(?1, ?2, 'x')"),
    (
        "json_insert(?1, ?2, json('[1]'))",
        "jsonb_insert(?1, ?2, json('[1]'))",
    ),
    ("json_replace(?1, ?2, 1.5)", "jsonb_replace(?1, ?2, 1.5)"),
    ("json_remove(?1, ?2)", "jsonb_remove(?1, ?2)"),
    (
        "json_array_insert(?1, ?2, NULL)",
        "jsonb_array_insert(?1, ?2, NULL)",
    ),
    ("json_patch(?1, ?1)", "jsonb_patch(?1, ?1)"),
    (
        "json_patch('{\"a\":{\"b\":1}}', ?1)",
        "jsonb_patch('{\"a\":{\"b\":1}}', ?1)",
    ),
    ("json_array(json(?1), ?2)", "jsonb_array(json(?1), ?2)"),
    ("json_object(?2, json(?1))", "jsonb_object(?2, json(?1))"),
    ("json_group_array(json(?1))", "jsonb_group_array(json(?1))"),
    ("json_extract(?1, '$', ?2)", "jsonb_extract(?1, '$', ?2)"),
    ("json(json_pretty(?1, '\t'))", "jsonb(json_pretty(?1))"),
    ("?1 -> ?2", "jsonb(?1 -> ?2)"),
];

/// Whatever a function makes is JSON, and the same as text and as JSONB.
fn made(connection: &mut otf_sqldb::Connection<'_, MemoryStorage>, number: u8, given: &[Value]) {
    let (text, binary) = MADE[usize::from(number) % MADE.len()];
    let sql = format!(
        "WITH m(t, b) AS (SELECT {text}, {binary}) SELECT t IS json(t), t IS json(b), \
         ifnull(json_valid(t), 1), ifnull(json_valid(b, 8), 1), \
         json_error_position(?1) IS NOT 0, json_type(t) IS json_type(b) FROM m WHERE ?2 IS ?2"
    );
    let mut rows = connection.query(&sql, given).unwrap();
    match rows.next() {
        Ok(row) => {
            let row: Vec<Value> = row.unwrap().values().cloned().collect();
            let right = [1, 1, 1, 1, 0, 1].map(Value::Integer);
            assert_eq!(row, right, "{text}");
        }
        Err(error) => assert_ne!(error.code(), ErrorCode::Internal, "{error}"),
    }
}

fn run(bytes: &[u8]) -> bool {
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    let mut parts = rest.splitn(2, |byte| *byte == 0xfe);
    let (path, json) = (parts.next().unwrap_or(b""), parts.next().unwrap_or(b""));
    let json = if first & 1 == 0 {
        Value::Text(json.into())
    } else {
        Value::Blob(json.into())
    };
    let path = [b"$", path].concat();
    let database = Database::open(MemoryStorage::default(), Options::untrusted()).unwrap();
    let mut connection = database.connect();
    let name = if first & 2 == 0 {
        "json_tree"
    } else {
        "json_each"
    };
    let sql = format!("SELECT * FROM {name}(?1, ?2)");
    let given = [json, Value::Text(path.into())];
    made(&mut connection, first >> 2, &given);
    let mut again = Vec::new();
    let done = (|| {
        let mut rows = connection.query(&sql, &given)?;
        while let Some(row) = rows.next()? {
            let own: Vec<Value> = row.values().cloned().collect();
            // An array or object is written as JSON, which can be read again.
            if own[3] == Value::Null && own[2] != Value::Text(b"null"[..].into()) {
                again.push(own[1].clone());
            }
        }
        Ok::<_, otf_sqldb::Error>(())
    })();
    if let Err(error) = &done {
        assert_ne!(error.code(), ErrorCode::Internal, "{error}");
    }
    for json in again.into_iter().take(4) {
        let sql = "SELECT value FROM json_tree(?1) LIMIT 1";
        let mut rows = connection.query(sql, std::slice::from_ref(&json)).unwrap();
        match rows.next() {
            Ok(row) => assert_eq!(row.unwrap().values().next(), Some(&json)),
            Err(error) => assert_eq!(error.code(), ErrorCode::LimitExceeded, "{error}"),
        }
    }
    done.is_ok()
}
