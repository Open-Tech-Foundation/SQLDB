//! Any bytes as a database to check. The check must end, and if it finds
//! nothing, every tree must read to its end.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_format::{PageNumber, Record, Value};
use otf_sqldb_storage::{Cursor, MemoryStorage, Reader, Role, Storage};

fuzz_target!(|bytes: &[u8]| {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, bytes).unwrap();
    let Ok(Some(reader)) = Reader::open(storage) else {
        return;
    };
    let problems = reader.check(20).unwrap();
    assert!(problems.len() <= 20);
    assert_eq!(
        reader.check(1).unwrap()[..],
        problems[..problems.len().min(1)]
    );
    if !problems.is_empty() {
        return;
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
});

fn walk(cursor: &mut Cursor<'_, Reader<MemoryStorage>>) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let mut on = cursor.first().unwrap();
    while on {
        found.push(cursor.record().unwrap().unwrap().into_owned());
        on = cursor.forward().unwrap();
    }
    found
}
