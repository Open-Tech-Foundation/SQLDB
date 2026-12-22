//! Databases that SQLite makes, for comparing how they are read.
// Each test file uses its own part of this.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use otf_sqldb_format::{Collation, KeyPart, PageNumber, Record, Value, write_record};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Cursor, Reader, Result, Storage};
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, params_from_iter};

pub type Row = Vec<Sql>;

pub fn select(connection: &Connection, sql: &str) -> Vec<Row> {
    let mut statement = connection.prepare(sql).unwrap();
    let columns = statement.column_count();
    let rows = statement.query_map([], |row| {
        (0..columns)
            .map(|index| {
                Ok(match row.get_ref(index)? {
                    ValueRef::Text(text) => Sql::Text(String::from_utf8_lossy(text).into_owned()),
                    other => other.try_into().unwrap(),
                })
            })
            .collect()
    });
    rows.unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

/// How SQLite orders each kind of tree: by row number, or by key.
pub const TREES: [(&str, &str); 4] = [
    ("t", "SELECT rowid, a, b, c FROM t ORDER BY rowid"),
    ("w", "SELECT k, j, v FROM w ORDER BY k, j"),
    ("ta", "SELECT a, rowid FROM t ORDER BY a, rowid"),
    ("tb", "SELECT b, c, rowid FROM t ORDER BY b DESC, c, rowid"),
];

pub fn value(rng: &mut Rng, page_size: usize) -> Sql {
    match rng.index(8) {
        0 => Sql::Null,
        1 => Sql::Integer(i64::try_from(rng.below(3)).unwrap()),
        // Every width, both signs.
        2 | 3 => {
            let value = (rng.below(u64::MAX) >> rng.below(64)).cast_signed();
            Sql::Integer(if rng.percent(50) { !value } else { value })
        }
        4 => Sql::Real(f64::from(rng.index(9000) as i32) / 7.0),
        5 => Sql::Text("é".repeat(rng.index(40))),
        6 => Sql::Text("long ".repeat(rng.index(page_size / 2))),
        _ => Sql::Blob(vec![0xab; rng.index(page_size + page_size / 8)]),
    }
}

pub fn directory(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A database with rows of every size and holes from those removed.
pub fn build(path: &Path, page_size: usize, reserved: u8, rows: usize, wal: bool) -> Connection {
    let first = Connection::open(path).unwrap();
    first
        .execute_batch(&format!(
            "PRAGMA synchronous = OFF; PRAGMA page_size = {page_size}; VACUUM; PRAGMA user_version = 7"
        ))
        .unwrap();
    drop(first);
    if reserved > 0 {
        // SQLite keeps to what the header of an empty database says.
        let mut bytes = std::fs::read(path).unwrap();
        assert_eq!(bytes.len(), page_size);
        bytes[20] = reserved;
        let content = u16::try_from(page_size - usize::from(reserved)).unwrap();
        bytes[105..107].copy_from_slice(&content.to_be_bytes());
        std::fs::write(path, bytes).unwrap();
    }
    let mut connection = Connection::open(path).unwrap();
    // Nothing here has to survive a power cut.
    connection
        .execute_batch("PRAGMA synchronous = OFF")
        .unwrap();
    if wal {
        connection
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 40")
            .unwrap();
    }
    connection
        .execute_batch(
            "CREATE TABLE t(a, b, c);
             CREATE TABLE w(k, j, v, PRIMARY KEY (k, j)) WITHOUT ROWID;
             CREATE INDEX ta ON t(a);
             CREATE INDEX tb ON t(b DESC, c)",
        )
        .unwrap();
    let mut rng = Rng::new(page_size as u64 + u64::from(reserved));
    for part in 0..10 {
        let transaction = connection.transaction().unwrap();
        for _ in 0..rows / 10 {
            let values: Vec<_> = (0..3).map(|_| value(&mut rng, page_size)).collect();
            transaction
                .execute("INSERT INTO t VALUES (?, ?, ?)", params_from_iter(values))
                .unwrap();
            let mut values: Vec<_> = (0..3).map(|_| value(&mut rng, page_size)).collect();
            values[0] = Sql::Integer(i64::try_from(rng.below(1 << 40)).unwrap());
            if values[1] == Sql::Null {
                values[1] = Sql::Integer(0);
            }
            transaction
                .execute("INSERT INTO w VALUES (?, ?, ?)", params_from_iter(values))
                .unwrap();
        }
        // Also negative row numbers, which take all 9 bytes.
        let sql = format!(
            "DELETE FROM t WHERE rowid % 7 = {part}; DELETE FROM w WHERE k % 5 = 1;
             UPDATE OR IGNORE t SET rowid = -rowid WHERE rowid % 11 = 3"
        );
        transaction.execute_batch(&sql).unwrap();
        transaction.commit().unwrap();
    }
    connection
}

/// A value of the file as SQLite's own library would give it.
pub fn sql(value: Value<'_>) -> Sql {
    match value {
        Value::Null => Sql::Null,
        Value::Integer(value) => Sql::Integer(value),
        Value::Real(value) => Sql::Real(value),
        Value::Text(text) => Sql::Text(String::from_utf8_lossy(text).into_owned()),
        Value::Blob(bytes) => Sql::Blob(bytes.to_vec()),
    }
}

/// How many values a record of this tree has. A damaged one can claim more,
/// which SQLite does not look at.
pub fn columns(tree: &str) -> usize {
    match tree {
        "schema" => 5,
        "ta" => 2,
        _ => 3,
    }
}

fn values(record: &[u8], columns: usize) -> Result<Row> {
    let wrong = |error| otf_sqldb_storage::Error::Page(0, error);
    let record = Record::parse(record).map_err(wrong)?;
    record
        .values()
        .take(columns)
        .map(|value| value.map(sql).map_err(wrong))
        .collect()
}

/// The current entry as `TREES` selects it, or `None`.
pub fn entry<S: Storage>(cursor: &Cursor<'_, Reader<S>>, columns: usize) -> Result<Option<Row>> {
    let Some(record) = cursor.record()? else {
        return Ok(None);
    };
    let mut row: Row = cursor.rowid()?.map(Sql::Integer).into_iter().collect();
    row.extend(values(&record, columns)?);
    Ok(Some(row))
}

pub fn scan<S: Storage>(
    cursor: &mut Cursor<'_, Reader<S>>,
    forward: bool,
    columns: usize,
) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    let mut on = if forward {
        cursor.first()?
    } else {
        cursor.last()?
    };
    while on {
        rows.push(entry(cursor, columns)?.unwrap());
        on = if forward {
            cursor.forward()?
        } else {
            cursor.backward()?
        };
    }
    Ok(rows)
}

/// The root of each tree, from the schema as we read it.
pub fn roots<S: Storage>(database: &Reader<S>) -> Result<BTreeMap<String, PageNumber>> {
    let mut roots = BTreeMap::new();
    for row in scan(
        &mut database.table(PageNumber::MIN),
        true,
        columns("schema"),
    )? {
        if let [_, _, Sql::Text(name), _, Sql::Integer(root), _] = &row[..] {
            let root = u32::try_from(*root).ok().and_then(PageNumber::new);
            roots.insert(name.clone(), root.unwrap_or(PageNumber::MAX));
        }
    }
    Ok(roots)
}

pub fn cursor<'d, S: Storage>(
    database: &'d Reader<S>,
    tree: &str,
    root: PageNumber,
) -> Cursor<'d, Reader<S>> {
    if tree == "t" {
        database.table(root)
    } else {
        database.index(root)
    }
}

/// The other way round.
pub fn stored(value: &Sql) -> Value<'_> {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(value) => Value::Integer(*value),
        Sql::Real(value) => Value::Real(*value),
        Sql::Text(text) => Value::Text(text.as_bytes()),
        Sql::Blob(bytes) => Value::Blob(bytes),
    }
}

pub fn record(row: &[Sql]) -> Vec<u8> {
    write_record(&row.iter().map(stored).collect::<Vec<_>>())
}

/// These values as a key. If `descending`, the first column is.
pub fn key(row: &[Sql], descending: bool) -> Vec<KeyPart<'_>> {
    let parts = row.iter().enumerate().map(|(index, value)| KeyPart {
        value: stored(value),
        collation: Collation::Binary,
        descending: descending && index == 0,
    });
    parts.collect()
}
