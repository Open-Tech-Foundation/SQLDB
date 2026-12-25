//! Any bytes as JSON or JSONB, and a path into it.
//!
//! An input reaches this if the JSON is read.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target, fuzzer_mutate};
use otf_sqldb::{Database, ErrorCode, MemoryStorage, Options, Value};
use otf_sqldb_fuzz::{count, text};

// The first byte says whether it is a blob and how it is walked. The path follows, up to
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
