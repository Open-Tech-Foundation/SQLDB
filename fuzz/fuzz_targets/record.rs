//! Any bytes as a record.
//!
//! An input reaches this if it is a record with a value that can be read.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Places, Record, Value};
use otf_sqldb_fuzz::count;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let Ok(record) = Record::parse(bytes) else {
        return false;
    };
    let mut places = Places::default();
    places.start(bytes).unwrap();
    for (place, value) in record.values().enumerate() {
        assert_eq!(places.value(bytes, place).transpose(), Some(value));
    }
    let mut held = 0;
    let mut reached = false;
    for value in record.values() {
        match value {
            Ok(Value::Text(value) | Value::Blob(value)) => held += value.len(),
            Ok(Value::Real(value)) => assert!(!value.is_nan()),
            Ok(_) => {}
            Err(_) => return reached,
        }
        reached = true;
    }
    assert!(held <= bytes.len());
    reached
}
