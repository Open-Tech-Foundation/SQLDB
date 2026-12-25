//! Each line as the SQL of an object in a schema, which is then read.
//!
//! An input reaches this if the whole schema is read.
#![no_main]

use std::time::Duration;

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use otf_sqldb_engine::{ErrorKind, Indexed, Limits, Result, Schema};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_fuzz::{count, text};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, Statement, parse};

/// Type, name, table, whether it has a root page, SQL.
type Row = (&'static str, String, String, bool, String);

fn row(sql: &str) -> Row {
    let options = Options {
        schema: true,
        ..Options::untrusted()
    };
    let parsed = parse(sql, 0, &options).ok().flatten();
    let (kind, name, table, stored) = match parsed.map(|parsed| parsed.statement) {
        Some(Statement::CreateTable(it)) => ("table", it.name.clone(), it.name.name, true),
        Some(Statement::CreateVirtualTable(it)) => ("table", it.name.clone(), it.name.name, false),
        Some(Statement::CreateView(it)) => ("view", it.name.clone(), it.name.name, false),
        Some(Statement::CreateIndex(it)) => ("index", it.name, it.table, true),
        Some(Statement::CreateTrigger(it)) => ("trigger", it.name, it.table.name, false),
        _ => return ("table", "x".into(), "x".into(), true, sql.into()),
    };
    let (name, table) = (name.name.text.into(), table.text.into());
    (kind, name, table, stored, sql.into())
}

fn read(rows: &[Row]) -> Result<Schema> {
    let database = Database::open(MemoryStorage::new(), Storage::default())?;
    let mut transaction = database.write(Duration::ZERO)?;
    for (place, (kind, name, table, stored, sql)) in rows.iter().enumerate() {
        let number = if *stored {
            i64::from(transaction.create_table()?.get())
        } else {
            0
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(table.as_bytes()),
            Value::Integer(number),
            if sql.is_empty() {
                Value::Null
            } else {
                Value::Text(sql.as_bytes())
            },
        ]);
        transaction.put_row(PageNumber::MIN, place as i64, &record)?;
    }
    Schema::read(&*transaction, 4, Limits::default(), &Options::untrusted())
}

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fuzz_mutator!(|data: &mut [u8], size: usize, most: usize, seed: u32| {
    text::mutate(data, size, most, seed, 0, &text::SCHEMA)
});

fn run(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let mut rows: Vec<Row> = text.lines().take(8).map(row).collect();
    for _ in 0..12 {
        let error = match read(&rows) {
            Ok(schema) => {
                check(&schema);
                return true;
            }
            Err(error) => error,
        };
        let _ = error.to_string();
        // The indexes of constraints have rows without SQL.
        match error.kind {
            ErrorKind::Schema { object, why } if why == "it is missing from the schema" => {
                rows.push(("index", object, String::new(), true, String::new()));
            }
            _ => return false,
        }
    }
    false
}

fn check(schema: &Schema) {
    for table in schema.tables() {
        assert!(schema.table(&table.name).is_some());
        for (place, column) in table.columns.iter().enumerate() {
            assert_eq!(table.column(&column.name), Some(place));
        }
        for index in &table.indexes {
            assert!(schema.index(&index.name).is_some());
            assert!(index.key <= index.parts.len());
            for part in &index.parts {
                if let Indexed::Column(column) = part.value {
                    assert!(column < table.columns.len());
                }
            }
        }
    }
}
