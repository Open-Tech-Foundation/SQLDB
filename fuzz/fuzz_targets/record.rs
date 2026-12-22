//! Any bytes as a record.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_format::{Record, Value};

fuzz_target!(|bytes: &[u8]| {
    let Ok(record) = Record::parse(bytes) else {
        return;
    };
    let mut held = 0;
    for value in record.values() {
        match value {
            Ok(Value::Text(value) | Value::Blob(value)) => held += value.len(),
            Ok(Value::Real(value)) => assert!(!value.is_nan()),
            Ok(_) => {}
            Err(_) => return,
        }
    }
    assert!(held <= bytes.len());
});
