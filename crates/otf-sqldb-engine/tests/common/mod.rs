//! Schemas for tests, made without SQLite.

use std::time::Duration;

use otf_sqldb_engine::{Limits, Policy, QueryLimits, Resolved, Schema, resolve};
use otf_sqldb_format::{PageNumber, Value, write_record};
use otf_sqldb_storage::{Database, MemoryStorage, Options as Storage};
use otf_sqldb_syntax::{Options, parse};

/// The schema of a database that these statements made. SQLite did not check them.
/// `AUTOINDEX t 1` stands for the index of the first `UNIQUE` or key of `t`.
pub fn schema(all: impl IntoIterator<Item = String>) -> Schema {
    let database = Database::open(MemoryStorage::new(), Storage::default()).unwrap();
    let mut transaction = database.write(Duration::ZERO).unwrap();
    for (place, sql) in all.into_iter().enumerate() {
        let words = sql.split([' ', '(']).filter(|word| *word != "UNIQUE");
        let words: Vec<_> = words.collect();
        let (kind, name, table, text);
        if words[0] == "AUTOINDEX" {
            kind = "index".to_owned();
            name = format!("sqlite_autoindex_{}_{}", words[1], words[2]);
            table = words[1];
            text = Value::Null;
        } else {
            kind = words[1].to_ascii_lowercase();
            name = words[2].to_owned();
            let on = words.iter().position(|word| *word == "ON");
            table = match on {
                Some(on) if kind != "view" && kind != "table" => words[on..][1],
                _ => words[2],
            };
            text = Value::Text(sql.as_bytes());
        }
        let root = match kind.as_str() {
            "table" if sql.ends_with("WITHOUT ROWID") => transaction.create_index().unwrap().get(),
            "table" => transaction.create_table().unwrap().get(),
            "index" => transaction.create_index().unwrap().get(),
            _ => 0,
        };
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(table.as_bytes()),
            Value::Integer(i64::from(root)),
            text,
        ]);
        let place = i64::try_from(place).unwrap();
        transaction
            .put_row(PageNumber::MIN, place, &record)
            .unwrap();
    }
    Schema::read(&*transaction, 4, Limits::default(), &Options::default()).unwrap()
}

/// Resolves a statement.
pub fn with(
    schema: &Schema,
    sql: &str,
    policy: &dyn Policy,
    limits: &QueryLimits,
) -> Result<Resolved, otf_sqldb_engine::Error> {
    let parsed = parse(sql, 0, &Options::default()).unwrap().unwrap();
    resolve(&parsed, sql, schema, policy, limits)
}
