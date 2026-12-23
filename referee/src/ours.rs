//! The storage of SQLDB, driven without its SQL for the power cuts. SQLite, in
//! memory, says what each transaction does to the rows, and SQLDB does that.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use otf_sqldb_format::{Collation, KeyPart, PageNumber, Record, Value, write_record};
use otf_sqldb_os::FileStorage;
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Database, Error, Options, Source, Transaction};
use rusqlite::Connection;

type Ours = Database<FileStorage>;

/// Rows of the workload's table `kv`, and how many are in `done`.
#[derive(Default)]
struct Rows {
    kv: BTreeMap<i64, (String, String)>,
    done: i64,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn rows(sqlite: &Connection) -> rusqlite::Result<Rows> {
    let mut statement = sqlite.prepare("SELECT id, name, data FROM kv")?;
    let kv = statement.query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?;
    Ok(Rows {
        kv: kv.collect::<rusqlite::Result<_>>()?,
        done: sqlite.query_row("SELECT count(*) FROM done", [], |row| row.get(0))?,
    })
}

/// The key of an index on one column.
fn key(value: &str, id: i64) -> [Value<'_>; 2] {
    [Value::Text(value.as_bytes()), Value::Integer(id)]
}

fn parts<'a>(key: &[Value<'a>]) -> Vec<KeyPart<'a>> {
    let part = |value: &Value<'a>| KeyPart {
        value: *value,
        collation: Collation::Binary,
        descending: false,
    };
    key.iter().map(part).collect()
}

/// The roots of `kv`, its two indexes and `done`.
struct Roots {
    kv: PageNumber,
    name: PageNumber,
    data: PageNumber,
    done: PageNumber,
}

/// What SQLite's schema table says.
fn roots(source: &impl Source) -> Result<Option<Roots>, Error> {
    let mut found = BTreeMap::new();
    let mut schema = otf_sqldb_storage::Cursor::on_table(source, PageNumber::MIN);
    let mut more = schema.first()?;
    while more {
        let record = schema.record()?.unwrap_or_default();
        let values: Vec<_> = Record::parse(&record)
            .and_then(|record| record.values().collect())
            .map_err(|error| Error::Page(1, error))?;
        if let [_, Value::Text(name), _, Value::Integer(root), ..] = values[..] {
            let root = u32::try_from(root).ok().and_then(PageNumber::new);
            found.insert(name.to_vec(), root.unwrap_or(PageNumber::MAX));
        }
        more = schema.forward()?;
    }
    let mut root = |name: &str| found.remove(name.as_bytes());
    Ok(
        match (
            root("kv"),
            root("sqlite_autoindex_kv_1"),
            root("by_data"),
            root("done"),
        ) {
            (Some(kv), Some(name), Some(data), Some(done)) => Some(Roots {
                kv,
                name,
                data,
                done,
            }),
            _ => None,
        },
    )
}

/// Makes the tables as SQLite would for these statements.
fn create(
    transaction: &mut Transaction<'_, FileStorage>,
    statements: &[String],
) -> Result<(), Error> {
    let [kv_sql, done_sql, index_sql] = statements else {
        return Err(Error::Unsupported("another schema"));
    };
    let (kv, name) = (transaction.create_table()?, transaction.create_index()?);
    let (done, data) = (transaction.create_table()?, transaction.create_index()?);
    for (rowid, (kind, name, table, root, sql)) in (1..).zip([
        ("table", "kv", "kv", kv, Some(kv_sql)),
        ("index", "sqlite_autoindex_kv_1", "kv", name, None),
        ("table", "done", "done", done, Some(done_sql)),
        ("index", "by_data", "kv", data, Some(index_sql)),
    ]) {
        let record = write_record(&[
            Value::Text(kind.as_bytes()),
            Value::Text(name.as_bytes()),
            Value::Text(table.as_bytes()),
            Value::Integer(root.get().into()),
            sql.map_or(Value::Null, |sql| Value::Text(sql.as_bytes())),
        ]);
        transaction.put_row(PageNumber::MIN, rowid, &record)?;
    }
    Ok(())
}

/// Turns the rows before into the rows after.
fn change(
    transaction: &mut Transaction<'_, FileStorage>,
    before: &Rows,
    after: &Rows,
) -> Result<(), Error> {
    let roots = roots(&**transaction)?.ok_or(Error::Unsupported("a missing table"))?;
    for (id, row) in &before.kv {
        if after.kv.get(id) != Some(row) {
            transaction.remove_entry(roots.name, &parts(&key(&row.0, *id)))?;
            transaction.remove_entry(roots.data, &parts(&key(&row.1, *id)))?;
            if !after.kv.contains_key(id) {
                transaction.remove_row(roots.kv, *id)?;
            }
        }
    }
    for (id, row) in &after.kv {
        if before.kv.get(id) != Some(row) {
            // The number is the row's own, so the record has nothing for it.
            let record = [
                Value::Null,
                Value::Text(row.0.as_bytes()),
                Value::Text(row.1.as_bytes()),
            ];
            transaction.put_row(roots.kv, *id, &write_record(&record))?;
            for (root, value) in [(roots.name, &row.0), (roots.data, &row.1)] {
                let key = key(value, *id);
                transaction.put_entry(root, &parts(&key), &write_record(&key))?;
            }
        }
    }
    for number in before.done..after.done {
        transaction.put_row(roots.done, number + 1, &write_record(&[Value::Null]))?;
    }
    Ok(())
}

/// Does the workload, calling `done` after each commit.
///
/// Every other seed begins with a file of SQLite's, in rollback mode. Half of
/// them have so small a cache that transactions go to the WAL before they end.
///
/// # Errors
///
/// When an operation fails.
pub fn work(
    path: &Path,
    seed: u64,
    transactions: &[Vec<String>],
    mut done: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let mut rng = Rng::new(seed ^ 1);
    let memory = Connection::open_in_memory().map_err(text)?;
    let options = || {
        let mut options = Options::default();
        options.checkpoint_after = Some(60);
        if seed % 4 >= 2 {
            options.cache = 30_000;
        }
        options
    };
    let open = || Ours::open(FileStorage::open(path)?, options());
    let mut transactions = transactions.iter();
    let first = transactions.next().ok_or("no transactions")?;
    memory.execute_batch(&first.join(";")).map_err(text)?;
    if seed.is_multiple_of(2) {
        let sqlite = Connection::open(path).map_err(text)?;
        let sql = format!("BEGIN; {}; COMMIT", first.join(";"));
        sqlite.execute_batch(&sql).map_err(text)?;
        drop(sqlite);
    } else {
        let database = open().map_err(text)?;
        let mut transaction = database.write(Duration::ZERO).map_err(text)?;
        create(&mut transaction, first).map_err(text)?;
        transaction.commit().map_err(text)?;
    }
    // SQLite does not sync that its journal is gone. Opening the file does.
    let mut database = open().map_err(text)?;
    done()?;
    let mut before = Rows::default();
    for statements in transactions {
        memory.execute_batch(&statements.join(";")).map_err(text)?;
        let after = rows(&memory).map_err(text)?;
        let mut transaction = database.write(Duration::ZERO).map_err(text)?;
        change(&mut transaction, &before, &after).map_err(text)?;
        transaction.commit().map_err(text)?;
        before = after;
        done()?;
        match rng.below(12) {
            0 | 1 => {
                database.checkpoint(Duration::ZERO).map_err(text)?;
            }
            2 => {
                database.close().map_err(text)?;
                database = open().map_err(text)?;
            }
            3 => {
                // As if it had died: the next one has to recover.
                drop(database);
                database = open().map_err(text)?;
            }
            // Undone, so it must leave nothing.
            4 => {
                let mut transaction = database.write(Duration::ZERO).map_err(text)?;
                change(&mut transaction, &before, &Rows::default()).map_err(text)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Everything in the database, as `crash` writes it, and what our own check says.
///
/// # Errors
///
/// When it cannot be opened, read, or is damaged.
pub fn contents(path: &Path) -> Result<String, String> {
    let storage = FileStorage::open(path).map_err(text)?;
    let database = Ours::open(storage, Options::default()).map_err(text)?;
    let reader = database.read();
    if let Some(problem) = reader.check(1).map_err(text)?.first() {
        return Err(format!("it is damaged: {problem}"));
    }
    let Some(roots) = roots(&reader).map_err(text)? else {
        return Ok("no tables".into());
    };
    let mut out = String::new();
    for root in [roots.kv, roots.done] {
        let mut cursor = reader.table(root);
        let mut more = cursor.first().map_err(text)?;
        while more {
            let _ = write!(out, "{}|", cursor.rowid().map_err(text)?.unwrap_or(0));
            let record = cursor.record().map_err(text)?.unwrap_or_default();
            for value in Record::parse(&record).map_err(text)?.values().skip(1) {
                if let Value::Text(value) = value.map_err(text)? {
                    let _ = write!(out, "'{}'|", String::from_utf8_lossy(value));
                }
            }
            out.push('\n');
            more = cursor.forward().map_err(text)?;
        }
    }
    Ok(out)
}
