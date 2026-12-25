//! Any bytes as a database, with changes to make in what follows its pages. On a
//! damaged one they must end. A sound one must stay so and hold what was put in.
//!
//! An input reaches this if a change is made.
#![no_main]

use std::collections::BTreeMap;

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Collation, KeyPart, PageNumber, Record, Value, write_record};
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Changes, MemoryStorage, Reader, Result, Role, Source, Storage};

type Rows = BTreeMap<i64, Vec<u8>>;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, bytes).unwrap();
    let Ok(Some(reader)) = Reader::open(storage.another()) else {
        return false;
    };
    let size = reader.header().page_size as usize;
    let sound = reader.check(1).unwrap().is_empty();
    let Ok(mut changes) = reader.changes() else {
        return false;
    };
    let trees = roots(&reader);
    let mut rows: BTreeMap<PageNumber, Rows> = BTreeMap::new();
    if sound {
        for (root, table) in &trees {
            if *table {
                rows.insert(*root, all(&reader, *root).unwrap());
            }
        }
    }
    let steps = bytes.get(reader.pages() as usize * size..).unwrap_or(&[]);
    let mut points = Vec::new();
    let mut reached = false;
    for step in steps.chunks_exact(4).take(200) {
        let [what, tree, n, long] = *step else {
            return reached;
        };
        if what & 0x38 == 0x38 {
            match points.get(usize::from(tree)).cloned() {
                None => match changes.savepoint() {
                    Ok(point) => points.push((point, rows.clone())),
                    Err(error) => assert!(!sound, "{error}"),
                },
                Some((point, before)) if n < 128 => {
                    changes.roll_back(point).unwrap();
                    rows = before;
                    points.truncate(usize::from(tree) + 1);
                }
                Some((point, _)) => {
                    changes.release(point).unwrap();
                    points.truncate(usize::from(tree));
                }
            }
            continue;
        }
        let numbered = PageNumber::new(u32::from(tree) + 1).unwrap();
        // Also trees that are none, in a file that is damaged anyway.
        let (root, table) = match trees.get(usize::from(tree) % trees.len().max(1)) {
            Some(tree) if sound || what & 0x80 == 0 => *tree,
            _ if sound => return reached,
            _ => (numbered, what & 0x40 == 0),
        };
        let row = i64::from(n) - 100;
        let blob = vec![what; usize::from(long) * 9];
        let result = if table {
            let record = write_record(&[Value::Blob(&blob)]);
            let model = rows.entry(root).or_default();
            match what & 3 {
                0 | 1 => changes.put_row(root, row, &record).map(|there| {
                    assert!(!sound || there == model.contains_key(&row));
                    model.insert(row, record);
                }),
                2 => changes.remove_row(root, row).map(|there| {
                    assert!(!sound || there == model.contains_key(&row));
                    model.remove(&row);
                }),
                _ if n > 9 => Ok(()),
                _ => changes.clear(root).map(|count| {
                    assert!(!sound || count == model.len() as u64);
                    model.clear();
                }),
            }
        } else {
            index(&mut changes, root, what, row, &blob)
        };
        reached |= result.is_ok();
        // Index entries that are not in order are damage our check does not find.
        if let (true, true, Err(error)) = (sound, table, &result) {
            panic!("{error}");
        }
    }
    let sealed = changes.seal();
    if !sound || sealed.is_err() {
        return reached;
    }
    for (number, bytes) in changes.changed() {
        let at = u64::from(number.get() - 1) * size as u64;
        storage.write(Role::Database, at, bytes).unwrap();
    }
    let after = Reader::open(storage).unwrap().unwrap();
    assert_eq!(after.pages(), changes.pages());
    assert_eq!(after.check(3).unwrap(), []);
    for (root, model) in rows {
        assert_eq!(all(&after, root).unwrap(), model);
    }
    reached
}

fn index(
    changes: &mut Changes<MemoryStorage>,
    root: PageNumber,
    what: u8,
    n: i64,
    blob: &[u8],
) -> Result<()> {
    let values = [Value::Blob(blob), Value::Integer(n)];
    let key = values.map(|value| KeyPart {
        value,
        collation: Collation::Binary,
        descending: false,
    });
    match what & 3 {
        0 | 1 => changes
            .put_entry(root, &key, &write_record(&values))
            .map(drop),
        2 => changes.remove_entry(root, &key[..1]).map(drop),
        _ if n > -90 => Ok(()),
        _ => changes.clear(root).map(drop),
    }
}

/// The trees after page 1 that the schema names, and which are tables.
fn roots(reader: &Reader<MemoryStorage>) -> Vec<(PageNumber, bool)> {
    let rows = all(reader, PageNumber::MIN).unwrap_or_default();
    let root = |record: &Vec<u8>| {
        let mut values = Record::parse(record).ok()?.values();
        let kind = values.next()?.ok()?;
        let Value::Integer(root) = values.nth(2)?.ok()? else {
            return None;
        };
        let views = matches!(kind, Value::Text(b"view" | b"trigger"));
        let root = PageNumber::new(root.try_into().ok()?)?;
        (!views && root != PageNumber::MIN).then(|| (root, reader.table(root).first().is_ok()))
    };
    rows.values().filter_map(root).collect()
}

fn all(reader: &Reader<MemoryStorage>, root: PageNumber) -> Result<Rows> {
    let mut cursor = reader.table(root);
    let mut found = Rows::new();
    let mut on = cursor.first()?;
    while on {
        let record = cursor.record()?.unwrap().into_owned();
        found.insert(cursor.rowid()?.unwrap(), record);
        on = cursor.forward()?;
    }
    Ok(found)
}
