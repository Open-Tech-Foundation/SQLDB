//! Any bytes as a database: walks a tree from every page, both ways.
//!
//! An input reaches this if a tree with an entry is read whole.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Collation, KeyPart, PageNumber, Record, Value};
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Cursor, MemoryStorage, Reader, Result, Role, Source, Storage};

type Entries = Vec<(Option<i64>, Vec<u8>)>;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, bytes).unwrap();
    let Ok(Some(reader)) = Reader::open(storage) else {
        return false;
    };
    let mut reached = false;
    for number in (1..=reader.pages()).filter_map(PageNumber::new) {
        reached |= table(reader.table(number));
        reached |= index(reader.index(number));
    }
    reached
}

/// All entries, if the whole tree can be read. This must end for any bytes.
fn walk(cursor: &mut Cursor<'_, Reader<MemoryStorage>>, forward: bool) -> Result<Entries> {
    let mut found = Vec::new();
    let mut on = if forward {
        cursor.first()?
    } else {
        cursor.last()?
    };
    while on {
        let record = cursor.record()?.unwrap().into_owned();
        assert_eq!(record.len(), cursor.record_size()? as usize);
        found.push((cursor.rowid()?, record));
        on = if forward {
            cursor.forward()?
        } else {
            cursor.backward()?
        };
    }
    assert!(!cursor.is_on_entry());
    Ok(found)
}

fn both(cursor: &mut Cursor<'_, Reader<MemoryStorage>>) -> Entries {
    let there = walk(cursor, true);
    let back = walk(cursor, false);
    match (there, back) {
        (Ok(there), Ok(mut back)) => {
            back.reverse();
            assert_eq!(there, back);
            there
        }
        // Each page is loaded in both directions, so both meet the damage.
        (there, back) => {
            assert!(there.is_err() && back.is_err());
            Vec::new()
        }
    }
}

fn table(mut cursor: Cursor<'_, Reader<MemoryStorage>>) -> bool {
    let found = both(&mut cursor);
    for (row, _) in found.iter().take(20) {
        let _ = cursor.seek_row(row.unwrap());
    }
    let _ = cursor.seek_row(i64::MAX);
    !found.is_empty()
}

fn index(mut cursor: Cursor<'_, Reader<MemoryStorage>>) -> bool {
    let found = both(&mut cursor);
    for (_, record) in found.iter().take(20) {
        let Some(Ok(value)) = Record::parse(record)
            .ok()
            .and_then(|record| record.values().next())
        else {
            continue;
        };
        let key = [KeyPart {
            value,
            collation: Collation::NoCase,
            descending: matches!(value, Value::Null),
        }];
        let _ = cursor.seek_key(&key);
        let _ = cursor.seek_after(&key);
    }
    !found.is_empty()
}
