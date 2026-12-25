//! Any bytes as a database to check. The check must end, and if it finds
//! nothing, every tree must read to its end.
//!
//! An input reaches this if the file opens and its schema can be read, so that there are trees to check.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{PageNumber, Record, Value};
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Cursor, MemoryStorage, Reader, Role, Storage};

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, bytes).unwrap();
    let Ok(Some(reader)) = Reader::open(storage) else {
        return false;
    };
    let problems = reader.check(20).unwrap();
    assert!(problems.len() <= 20);
    assert_eq!(
        reader.check(1).unwrap()[..],
        problems[..problems.len().min(1)]
    );
    if !problems.is_empty() {
        return has_schema(&reader);
    }
    let mut schema = reader.table(PageNumber::MIN);
    for row in walk(&mut schema) {
        let mut values = Record::parse(&row).unwrap().values();
        let kind = values.next().unwrap().unwrap();
        let root = values.nth(2).unwrap().unwrap();
        if matches!(kind, Value::Text(b"view" | b"trigger")) {
            continue;
        }
        let Value::Integer(root @ 1..) = root else {
            continue;
        };
        let root = PageNumber::new(root.try_into().unwrap()).unwrap();
        let mut table = reader.table(root);
        if table.first().is_ok() {
            walk(&mut table);
        } else {
            walk(&mut reader.index(root));
        }
    }
    has_schema(&reader)
}

fn has_schema(reader: &Reader<MemoryStorage>) -> bool {
    let mut schema = reader.table(PageNumber::MIN);
    schema.first().is_ok_and(|found| found) && schema.record().is_ok()
}

fn walk(cursor: &mut Cursor<'_, Reader<MemoryStorage>>) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        found.push(cursor.record().unwrap().unwrap().into_owned());
        on = cursor.forward().unwrap();
    }
    found
}
