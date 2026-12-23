//! Statements that write, beside SQLite's: random tables with constraints and
//! foreign keys, and the same statements for both. They must fail alike, change as
//! many rows, and leave the same rows in a file that SQLite finds sound.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb_engine::{
    AllowAll, ErrorKind, Later, OwnedValue, QueryLimits, RunLimits, Schema, Undoes, check_later,
    compile, resolve,
};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Changes, Database, MemoryStorage, Options as Storing, Role, Storage};
use otf_sqldb_syntax::{Options, parse};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode};

use crate::results::{ours as our_text, theirs as their_text};

/// What a comparison did.
#[derive(Debug, Default)]
pub struct Summary {
    /// How many statements it compared.
    pub statements: u64,
    /// That both ran.
    pub ran: u64,
    /// The rows that these changed.
    pub changed: u64,
    /// That both refused for a constraint.
    pub refused: u64,
    /// That we do not run yet.
    pub unsupported: u64,
    /// Where the two differ as `SPEC.md` says.
    pub set_aside: u64,
    /// The statements up to a difference, and what it is.
    pub findings: Vec<(String, String)>,
}

/// What a statement did: the rows changed and the last row number, or the error.
type Done = Result<(u64, Option<i64>), Failed>;

#[derive(Debug, Clone, PartialEq)]
struct Failed {
    constraint: bool,
    message: String,
}

type Ours = Changes<MemoryStorage>;

fn failed(error: &otf_sqldb_engine::Error) -> Failed {
    Failed {
        constraint: matches!(error.kind, ErrorKind::Constraint(_)),
        message: error.to_string(),
    }
}

fn schema(changes: &Ours) -> Result<Schema, String> {
    Schema::read(
        changes,
        4,
        otf_sqldb_engine::Limits::default(),
        &Options::default(),
    )
    .map_err(|error| error.to_string())
}

/// Runs a statement of ours. The keys to check at the end go to `later`.
fn ours(
    changes: &mut Ours,
    schema: &Schema,
    sql: &str,
    later: &mut Vec<Later>,
) -> Result<(u64, Option<i64>), otf_sqldb_engine::Error> {
    let limits = QueryLimits::default();
    let parsed = parse(sql, 0, &Options::default())?;
    let parsed = parsed.ok_or(ErrorKind::Internal("an empty statement".into()))?;
    let program = compile(&resolve(&parsed, sql, schema, &AllowAll, &limits)?, &limits)?;
    let before = changes.savepoint()?;
    let mut running = program.write(changes, &[], RunLimits::default(), None);
    let done = loop {
        match running.next().map(|row| row.is_some()) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    let done = done.map(|()| (running.changed(), running.inserted()));
    later.extend(running.take_later());
    drop(running);
    if let Err(error) = &done
        && error.undoes() != Undoes::Nothing
    {
        changes.roll_back(before)?;
    }
    changes.release(before)?;
    done
}

fn check(changes: &mut Ours, schema: &Schema, later: &[Later]) -> Result<(), Failed> {
    for key in later {
        let mut run = || -> Result<(), otf_sqldb_engine::Error> {
            let Some(program) = check_later(key, schema, &QueryLimits::default())? else {
                return Ok(());
            };
            let mut running = program.write(changes, &key.values, RunLimits::default(), None);
            while running.next()?.is_some() {}
            Ok(())
        };
        run().map_err(|error| failed(&error))?;
    }
    Ok(())
}

fn theirs(connection: &Connection, sql: &str) -> Done {
    let run = || -> rusqlite::Result<(u64, Option<i64>)> {
        connection.execute(sql, [])?;
        Ok((connection.changes(), Some(connection.last_insert_rowid())))
    };
    run().map_err(|error| Failed {
        constraint: error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation),
        message: match &error {
            rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
            _ => error.to_string(),
        },
    })
}

/// The rows of each table, as text.
fn their_rows(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let names = "SELECT name, (SELECT wr FROM pragma_table_list(s.name)) FROM sqlite_schema s
        WHERE type = 'table' ORDER BY name";
    let mut tables = connection.prepare(names)?;
    let tables = tables.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
    })?;
    let mut found = Vec::new();
    for table in tables {
        let (name, keyed) = table?;
        let rowid = if keyed { "" } else { "rowid, " };
        let sql = format!("SELECT {rowid}* FROM {name} NOT INDEXED");
        let mut rows = connection.prepare(&sql)?;
        let width = rows.column_count();
        let mut rows = rows.raw_query();
        while let Some(row) = rows.next()? {
            let mut line = name.clone();
            for column in 0..width {
                line = line + " " + &their_text(row.get_ref(column)?);
            }
            found.push(line);
        }
    }
    Ok(found)
}

fn our_rows(changes: &Ours, schema: &Schema) -> Result<Vec<String>, otf_sqldb_engine::Error> {
    let mut names: Vec<_> = schema.tables().collect();
    names.retain(|table| &*table.name != "sqlite_schema");
    names.sort_by_key(|table| table.name.clone());
    let mut found = Vec::new();
    for table in names {
        let rowid = if table.without_rowid() { "" } else { "rowid, " };
        let sql = format!("SELECT {rowid}* FROM {} NOT INDEXED", table.name);
        let limits = QueryLimits::default();
        let parsed = parse(&sql, 0, &Options::default())?;
        let parsed = parsed.ok_or(ErrorKind::Internal("an empty statement".into()))?;
        let program = compile(
            &resolve(&parsed, &sql, schema, &AllowAll, &limits)?,
            &limits,
        )?;
        let mut rows = program.run(changes, &[], RunLimits::default(), None);
        while let Some(row) = rows.next()? {
            let mut line = table.name.to_string();
            for value in row {
                line = line + " " + &our_text(value as &OwnedValue);
            }
            found.push(line);
        }
    }
    Ok(found)
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn first_difference(ours: &[String], theirs: &[String]) -> Option<String> {
    let longest = ours.len().max(theirs.len());
    (0..longest).find_map(|place| {
        let (one, other) = (ours.get(place), theirs.get(place));
        (one != other).then(|| format!("a row of ours is {one:?}, of SQLite {other:?}"))
    })
}

/// Whether they differ as `SPEC.md` says they do.
fn is_set_aside(ours: &Done, theirs: &Done) -> bool {
    // A foreign key that makes no sense is an error where it matters. SQLite has it
    // matter in more places, and with `REPLACE` in fewer.
    let senseless = |done: &Done| {
        let message = done.as_ref().err().map_or("", |error| &error.message);
        message.starts_with("no such table: ") || message.starts_with("foreign key mismatch")
    };
    if (senseless(ours) || senseless(theirs)) && ours != theirs {
        return true;
    }
    // SQLite undoes the whole transaction for this, though nothing is lost.
    let full = |error: &Failed| error.message.starts_with("database or disk is full");
    if theirs.as_ref().is_err_and(full) && ours.is_err() {
        return true;
    }
    // We look at types before we look whether the row number is taken. SQLite may
    // ignore the row for that, and then find another one wrong.
    let wrong_type = |error: &Failed| error.message.starts_with("cannot store ");
    ours != theirs && ours.as_ref().is_err_and(wrong_type)
}

/// Whether SQLite says of its own database that it is damaged, or that a foreign key is
/// broken where it can be no more.
fn is_broken(connection: &Connection) -> Result<bool, String> {
    let one = |sql: &str| connection.query_row(sql, [], |row| row.get::<_, String>(0));
    if one("PRAGMA integrity_check(1)").map_err(text)? != "ok" {
        return Ok(true);
    }
    // One that makes no sense cannot be checked.
    let broken = connection
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut keys| keys.exists([]))
        .unwrap_or(false);
    Ok(broken && connection.is_autocommit())
}

/// Whether the last row number is taken, so that both have to guess a free one.
fn guesses(connection: &Connection) -> Result<bool, String> {
    let last = format!(" {}", i64::MAX);
    let rows = their_rows(connection).map_err(text)?;
    Ok(rows.iter().any(|row| row.contains(&last)))
}

/// Makes a database with some statements, and compares what others do to it. Returns
/// how many ran before a difference, and that.
///
/// # Errors
///
/// When the database cannot be made.
fn compare(
    directory: &Path,
    made: &[String],
    statements: &[String],
    summary: &mut Summary,
) -> Result<Option<(usize, String)>, String> {
    let path = directory.join("writes.db");
    let _ = std::fs::remove_file(&path);
    let connection = Connection::open(&path).map_err(text)?;
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA foreign_keys = ON;
             PRAGMA cell_size_check = ON",
        )
        .map_err(text)?;
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
        .map_err(text)?;
    for sql in made {
        let _ = connection.execute_batch(sql);
    }
    let storage = MemoryStorage::new();
    let bytes = std::fs::read(&path).map_err(text)?;
    storage.write(Role::Database, 0, &bytes).map_err(text)?;
    let database = Database::open(storage.another(), Storing::default()).map_err(text)?;
    let mut later: Vec<Later> = Vec::new();
    let mut open = None;
    let mut inside = false;
    for (place, sql) in statements.iter().enumerate() {
        summary.statements += 1;
        let mut transaction = match open.take() {
            Some(transaction) => transaction,
            None => database.write(Duration::ZERO).map_err(text)?,
        };
        let own = schema(&transaction)?;
        let differs = |what: String| Ok(Some((place + 1, what)));
        let their = theirs(&connection, sql);
        let mut undone = false;
        let our = match sql.as_str() {
            "BEGIN" | "ROLLBACK" | "COMMIT" if inside == (sql == "BEGIN") => Err(Failed {
                constraint: false,
                message: "it is not the time for this".to_owned(),
            }),
            "BEGIN" => {
                inside = true;
                Ok((0, None))
            }
            "ROLLBACK" => {
                undone = true;
                Ok((0, None))
            }
            "COMMIT" => {
                let checked = check(&mut transaction, &own, &later);
                inside = checked.is_err();
                checked.map(|()| (0, None))
            }
            _ => {
                let mut keys = Vec::new();
                let done = ours(&mut transaction, &own, sql, &mut keys);
                if let Err(error) = &done {
                    if matches!(error.kind, ErrorKind::Unsupported(_)) {
                        summary.unsupported += 1;
                        // The other has done it, so there is nothing left to compare.
                        return Ok(None);
                    }
                    undone = error.undoes() == Undoes::Transaction;
                }
                let done = done.map_err(|error| failed(&error));
                later.append(&mut keys);
                let checked = if inside || undone {
                    Ok(())
                } else {
                    check(&mut transaction, &own, &later)
                };
                if checked.is_err() {
                    undone = true;
                }
                match (done, checked) {
                    (Ok(_), Err(error)) => Err(error),
                    (done, _) => done,
                }
            }
        };
        if undone {
            inside = false;
            later.clear();
            drop(transaction);
            transaction = database.write(Duration::ZERO).map_err(text)?;
        }
        if !matches!(sql.as_str(), "BEGIN" | "COMMIT" | "ROLLBACK") {
            // `RESEARCH.md` §1.8: SQLite can damage its own database.
            if is_set_aside(&our, &their) || (our != their && is_broken(&connection)?) {
                summary.set_aside += 1;
                return Ok(None);
            }
            match (&our, &their) {
                (Ok(our), Ok(their)) => {
                    summary.ran += 1;
                    summary.changed += their.0;
                    if our.0 != their.0 {
                        return differs(format!("we changed {} rows, SQLite {}", our.0, their.0));
                    }
                    if our.1.is_some() && our.0 > 0 && our.1 != their.1 {
                        let far = |row: Option<i64>| row.is_some_and(|row| row > 1 << 40);
                        if guesses(&connection)? || (far(our.1) && far(their.1)) {
                            summary.set_aside += 1;
                            return Ok(None);
                        }
                        return differs(format!(
                            "we inserted row {:?}, SQLite {:?}",
                            our.1, their.1
                        ));
                    }
                }
                (Err(our), Err(their)) => {
                    summary.refused += u64::from(their.constraint);
                    // Foreign keys are independent of all else that can be wrong, so
                    // either may be found first.
                    let foreign = |error: &Failed| error.message.starts_with("FOREIGN KEY");
                    if foreign(our) || foreign(their) {
                    } else if our.constraint != their.constraint
                        || (our.constraint && our.message != their.message)
                    {
                        return differs(format!(
                            "we say: {}, SQLite says: {}",
                            our.message, their.message
                        ));
                    }
                }
                (Err(our), Ok(_)) => return differs(format!("we say: {}", our.message)),
                (Ok(_), Err(their)) => return differs(format!("SQLite says: {}", their.message)),
            }
        } else if our.is_ok() != their.is_ok() {
            return differs(format!("we say {our:?}, SQLite {their:?}"));
        }
        let rows = our_rows(&transaction, &own).map_err(text)?;
        let their = their_rows(&connection).map_err(text)?;
        if let Some(what) = first_difference(&rows, &their) {
            if guesses(&connection)? {
                summary.set_aside += 1;
                return Ok(None);
            }
            return differs(what);
        }
        if inside {
            open = Some(transaction);
        } else {
            later.clear();
            transaction.commit().map_err(text)?;
        }
    }
    drop(open);
    let end = statements.len();
    if inside {
        connection.execute_batch("ROLLBACK").map_err(text)?;
    }
    database.close().map_err(text)?;
    let size = storage.size(Role::Database).map_err(text)?.unwrap_or(0);
    let mut bytes = vec![0; usize::try_from(size).map_err(text)?];
    storage.read(Role::Database, 0, &mut bytes).map_err(text)?;
    let path = directory.join("ours.db");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, bytes).map_err(text)?;
    let ours = Connection::open(&path).map_err(text)?;
    let problems: String = ours
        .query_row("PRAGMA integrity_check(5)", [], |row| row.get(0))
        .map_err(text)?;
    let before: String = connection
        .query_row("PRAGMA integrity_check(5)", [], |row| row.get(0))
        .map_err(text)?;
    if problems != "ok" {
        return Ok(Some((end, format!("our file is damaged: {problems}"))));
    }
    if before != "ok" {
        summary.set_aside += 1;
        return Ok(None);
    }
    let rows = (their_rows(&ours), their_rows(&connection));
    let what = first_difference(&rows.0.map_err(text)?, &rows.1.map_err(text)?);
    Ok(what.map(|what| (end, format!("in the file {what}"))))
}

/// Values for columns that must often be equal.
const VALUES: &[&str] = &[
    "NULL",
    "0",
    "1",
    "2",
    "3",
    "1.0",
    "2.5",
    "'1'",
    "'a'",
    "'A'",
    "'a '",
    "x'61'",
    "-1",
    "7",
    "''",
    "'3.0'",
    "9223372036854775807",
    "-0.0",
    "1e19",
];

struct Writer {
    rng: Rng,
    /// Tables with their columns, all that can be given.
    tables: Vec<(String, Vec<String>)>,
    /// What a foreign key can refer to, each with the types of the columns.
    keys: Vec<(Vec<String>, String)>,
    /// Whether there are foreign keys.
    related: bool,
}

impl Writer {
    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.rng.index(of.len())]
    }

    fn value(&mut self) -> &'static str {
        // Mostly the first ones.
        let among = if self.rng.percent(80) {
            9
        } else {
            VALUES.len()
        };
        VALUES[self.rng.index(among)]
    }

    fn conflict(&mut self, percent: u64) -> String {
        if !self.rng.percent(percent) {
            return String::new();
        }
        let what = self.one(&["ABORT", "FAIL", "IGNORE", "REPLACE", "REPLACE", "ROLLBACK"]);
        format!(" ON CONFLICT {what}")
    }

    fn collation(&mut self) -> &'static str {
        self.one(&["", "", "", "", " COLLATE nocase", " COLLATE rtrim"])
    }

    fn condition(&mut self, columns: &[String]) -> String {
        let column = columns[self.rng.index(columns.len())].clone();
        match self.rng.below(7) {
            0 => format!("{column} IS NOT NULL"),
            1 => format!("{column} < 3"),
            2 => format!("{column} <> {}", self.value()),
            3 => format!("typeof({column}) <> 'text'"),
            4 => format!("{column} IN ({}, {})", self.value(), self.value()),
            _ => format!("{column} = {}", self.value()),
        }
    }

    fn table(&mut self, name: &str, others: &[String]) -> Vec<String> {
        let kind = self.rng.below(6);
        let (keyed, strict) = (kind == 0, kind == 1);
        let mut parts = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut own_keys = Vec::new();
        let mut types = Vec::new();
        for column in ["a", "b", "c", "d"].iter().take(2 + self.rng.index(3)) {
            let kind = if strict {
                self.one(&["ANY", "TEXT", "INT", "REAL", "BLOB"])
            } else {
                self.one(&["", "INT", "TEXT", "REAL", "NUMERIC", "BLOB"])
            };
            let mut part = format!("{column} {kind}{}", self.collation());
            types.push(kind.to_owned());
            if self.rng.percent(25) {
                part += &format!(" NOT NULL{}", self.conflict(35));
            }
            if self.rng.percent(30) {
                part += &format!(" DEFAULT {}", self.value());
            }
            if self.rng.percent(20) {
                part += &format!(" UNIQUE{}", self.conflict(35));
                own_keys.push((vec![kind.to_owned()], format!("{name}({column})")));
            }
            parts.push(part);
            names.push((*column).to_owned());
        }
        if self.rng.percent(25) {
            parts.push(format!("CHECK ({})", self.condition(&names)));
        }
        if self.rng.percent(15) {
            parts.push(format!(
                "CONSTRAINT small CHECK ({})",
                self.condition(&names)
            ));
        }
        if keyed {
            let conflict = self.conflict(30);
            parts.push(match self.rng.below(3) {
                0 => format!("PRIMARY KEY (b, a){conflict}"),
                1 => format!("PRIMARY KEY (b DESC){conflict}"),
                _ => format!("PRIMARY KEY (a COLLATE nocase, b){conflict}"),
            });
        } else if self.rng.percent(60) {
            let auto = self.one(&["", "", " AUTOINCREMENT"]);
            let conflict = self.conflict(30);
            let place = self.rng.index(names.len());
            parts.insert(place, format!("id INTEGER PRIMARY KEY{conflict}{auto}"));
            names.push("id".to_owned());
            own_keys.push((vec!["INT".to_owned()], format!("{name}(id)")));
            own_keys.push((vec!["INT".to_owned()], name.to_owned()));
        } else if self.rng.percent(30) {
            parts.push("PRIMARY KEY (a, b)".to_owned());
            own_keys.push((types[..2].to_vec(), format!("{name}(a, b)")));
            own_keys.push((types[..2].to_vec(), name.to_owned()));
        }
        if self.rng.percent(20) {
            parts.push(format!("UNIQUE (b, a){}", self.conflict(35)));
            own_keys.push((
                vec![types[1].clone(), types[0].clone()],
                format!("{name}(b, a)"),
            ));
        }
        let mut used = Vec::new();
        for _ in 0..self.rng.below(3) {
            // Rarely one that refers to itself.
            let mut parents = others.to_vec();
            if others.is_empty() || self.rng.percent(25) {
                parents.push(name.to_owned());
            }
            let parent = parents[self.rng.index(parents.len())].clone();
            let own = names[self.rng.index(names.len())].clone();
            let mut key = match self.rng.below(5) {
                0 => format!("FOREIGN KEY (a, b) REFERENCES {parent}(b, a)"),
                1 => format!("FOREIGN KEY ({own}) REFERENCES {parent}"),
                2 => format!("FOREIGN KEY ({own}) REFERENCES {parent}(a)"),
                _ => format!("FOREIGN KEY ({own}) REFERENCES {parent}(id)"),
            };
            let mut sensible = self.keys.clone();
            if sensible.is_empty() || self.rng.percent(30) {
                sensible.extend(own_keys.iter().cloned());
            }
            // Of the same types. Else SQLite can find the parent of a row, but not the
            // row for the parent.
            let mut sensible = sensible.iter().filter_map(|(kinds, parent)| {
                let own = match kinds.as_slice() {
                    [one] => {
                        let mut pairs = types.iter().zip(["a", "b", "c", "d"]);
                        pairs.find(|(kind, _)| *kind == one)?.1
                    }
                    both => types.starts_with(both).then_some("a, b")?,
                };
                Some(format!("FOREIGN KEY ({own}) REFERENCES {parent}"))
            });
            if self.rng.percent(97) {
                let place = self.rng.index(4);
                let first = sensible.next();
                let Some(found) = sensible.nth(place).or(first) else {
                    continue;
                };
                key = found;
            }
            // Several for one column can ask for opposite things.
            let own = key.split(['(', ')']).nth(1).unwrap_or_default();
            let own: Vec<_> = own.split(", ").map(str::to_owned).collect();
            if own.iter().any(|column| used.contains(column)) {
                continue;
            }
            used.extend(own);
            self.related = true;
            for event in ["DELETE", "UPDATE"] {
                if self.rng.percent(75) {
                    let act = self.one(&[
                        "CASCADE",
                        "CASCADE",
                        "SET NULL",
                        "SET DEFAULT",
                        "RESTRICT",
                        "NO ACTION",
                    ]);
                    key += &format!(" ON {event} {act}");
                }
            }
            key += self.one(&["", "", " DEFERRABLE INITIALLY DEFERRED"]);
            parts.push(key);
        }
        let options = match (keyed, strict) {
            (true, _) => " WITHOUT ROWID",
            (_, true) => " STRICT",
            _ => "",
        };
        let mut made = vec![format!(
            "CREATE TABLE {name}({}){options}",
            parts.join(", ")
        )];
        for number in 0..self.rng.below(3) {
            let unique = self.one(&["", "", "UNIQUE "]);
            let one = names[self.rng.index(names.len())].clone();
            let two = names[self.rng.index(names.len())].clone();
            let key = match self.rng.below(6) {
                0 => format!("{one} || {two}"),
                1 => format!("{one} DESC, {two}"),
                2 => format!("{one} COLLATE nocase"),
                3 => format!("{one}, {two}"),
                _ => one,
            };
            let filter = if self.rng.percent(25) {
                format!(" WHERE {}", self.condition(&names))
            } else {
                String::new()
            };
            made.push(format!(
                "CREATE {unique}INDEX {name}{number} ON {name}({key}){filter}"
            ));
        }
        self.tables.push((name.to_owned(), names));
        self.keys.extend(own_keys);
        made
    }

    /// The columns that this can be given for, mostly all.
    fn some(&mut self, columns: &[String]) -> Vec<String> {
        let mut some: Vec<_> = columns.to_vec();
        some.retain(|name| self.rng.percent(if name == "id" { 40 } else { 88 }));
        if some.is_empty() {
            some.push(columns[0].clone());
        }
        some
    }

    fn expression(&mut self, columns: &[String]) -> String {
        let column = columns[self.rng.index(columns.len())].clone();
        match self.rng.below(10) {
            0 => format!("{column} + 1"),
            1 => column,
            2 => format!("{column} || 'x'"),
            3 => format!("-{column}"),
            _ => self.value().to_owned(),
        }
    }

    fn insert(&mut self) -> String {
        let (table, columns) = self.tables[self.rng.index(self.tables.len())].clone();
        let or = self.or();
        let some = self.some(&columns);
        let list = some.join(", ");
        match self.rng.below(20) {
            0 => return format!("INSERT{or} INTO {table} DEFAULT VALUES"),
            1 | 2 => {
                let from = self.tables[self.rng.index(self.tables.len())].clone();
                let values: Vec<_> = some.iter().map(|_| self.expression(&from.1)).collect();
                let limit = 1 + self.rng.below(4);
                return format!(
                    "INSERT{or} INTO {table}({list}) SELECT {} FROM {} NOT INDEXED LIMIT {limit}",
                    values.join(", "),
                    from.0
                );
            }
            _ => {}
        }
        let rows = 1 + self.rng.below(3);
        let rows: Vec<_> = (0..rows)
            .map(|_| {
                let values: Vec<_> = some.iter().map(|_| self.value()).collect();
                format!("({})", values.join(", "))
            })
            .collect();
        format!("INSERT{or} INTO {table}({list}) VALUES {}", rows.join(", "))
    }

    fn or(&mut self) -> &'static str {
        let or = [
            " OR REPLACE",
            " OR IGNORE",
            " OR FAIL",
            " OR ABORT",
            " OR ROLLBACK",
        ];
        if self.rng.percent(55) {
            ""
        } else {
            self.one(&or)
        }
    }

    fn statement(&mut self) -> String {
        if self.rng.percent(50) {
            return self.insert();
        }
        let (table, mut columns) = self.tables[self.rng.index(self.tables.len())].clone();
        let filter = if self.rng.percent(80) {
            format!(" WHERE {}", self.condition(&columns))
        } else {
            String::new()
        };
        if self.rng.percent(35) {
            // What a foreign key deletes is not counted, so there the order matters.
            let how = if self.related { " NOT INDEXED" } else { "" };
            return format!("DELETE FROM {table}{how}{filter}");
        }
        let or = self.or();
        let all = columns.clone();
        let first = self.rng.index(columns.len());
        columns.rotate_left(first);
        columns.truncate(1 + self.rng.index(2));
        let set: Vec<_> = columns
            .iter()
            .map(|column| format!("{column} = {}", self.expression(&all)))
            .collect();
        format!(
            "UPDATE{or} {table} NOT INDEXED SET {}{filter}",
            set.join(", ")
        )
    }

    fn statements(&mut self, count: usize) -> Vec<String> {
        let mut all = Vec::with_capacity(count);
        let mut inside = false;
        for _ in 0..count {
            if self.rng.percent(12) {
                all.push(match (inside, self.rng.below(4)) {
                    (false, _) => "BEGIN".to_owned(),
                    (_, 0) => "ROLLBACK".to_owned(),
                    _ => "COMMIT".to_owned(),
                });
                inside = !inside;
            }
            all.push(self.statement());
        }
        all
    }
}

/// Compares the statements of one seed.
///
/// # Errors
///
/// When the database cannot be made.
pub fn round(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut writer = Writer {
        rng: Rng::new(seed),
        tables: Vec::new(),
        keys: Vec::new(),
        related: false,
    };
    let mut made = writer.table("p", &[]);
    if writer.rng.percent(70) {
        made.extend(writer.table("c", &["p".to_owned()]));
    }
    if writer.rng.percent(30) {
        made.extend(writer.table("g", &["p".to_owned(), "c".to_owned()]));
    }
    for _ in 0..12 {
        made.push(writer.insert());
    }
    let statements = writer.statements(30);
    let mut summary = Summary::default();
    let wrong = |error| format!("seed {seed}: {error}");
    let found = compare(directory, &made, &statements, &mut summary).map_err(wrong)?;
    if let Some((count, what)) = found {
        let shorter = shrink(directory, made, statements, count, what);
        summary.findings.push(shorter);
    }
    Ok(summary)
}

/// Leaves out what a difference does not need.
fn shrink(
    directory: &Path,
    mut made: Vec<String>,
    mut statements: Vec<String>,
    count: usize,
    mut what: String,
) -> (String, String) {
    statements.truncate(count);
    // Another difference is as good, but not one that SQLite has with itself.
    let still = |made: &[String], statements: &[String]| {
        compare(directory, made, statements, &mut Summary::default())
            .ok()
            .flatten()
    };
    for list in [true, false, true] {
        let mut place = if list { statements.len() } else { made.len() };
        while place > 0 {
            place -= 1;
            let from = if list { &mut statements } else { &mut made };
            if place >= from.len() {
                continue;
            }
            let line = from.remove(place);
            match still(&made, &statements) {
                Some((count, now)) => {
                    statements.truncate(count);
                    what = now;
                }
                None => {
                    let from = if list { &mut statements } else { &mut made };
                    from.insert(place, line);
                }
            }
        }
    }
    let script = format!("{};\n--\n{};", made.join(";\n"), statements.join(";\n"));
    (script, what)
}

/// Compares the statements of a script. Those before a line `--` make the database;
/// an empty line starts another one.
///
/// # Errors
///
/// When a database cannot be made.
pub fn these(directory: &Path, script: &str) -> Result<Summary, String> {
    std::fs::create_dir_all(directory).map_err(text)?;
    let mut summary = Summary::default();
    for part in script.split("\n\n").filter(|part| !part.trim().is_empty()) {
        let (made, statements) = part.split_once("\n--\n").ok_or("a part without `--`")?;
        let lines = |text: &str| {
            text.split(";\n")
                .map(|line| line.trim().trim_end_matches(';').to_owned())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
        };
        let before = summary.statements;
        let found = compare(directory, &lines(made), &lines(statements), &mut summary)?;
        let count = usize::try_from(summary.statements - before).map_err(text)?;
        // Chosen ones must be compared to the end.
        let early = (count < lines(statements).len())
            .then(|| (count, "the comparison ends here".to_owned()));
        if let Some((count, what)) = found.or(early) {
            let place = lines(statements).get(count - 1).cloned();
            let place = place.unwrap_or_default();
            summary.findings.push((format!("{made}\n-- {place}"), what));
        }
    }
    Ok(summary)
}

/// Compares random statements for a while.
///
/// # Errors
///
/// When a round cannot start.
///
/// # Panics
///
/// When a round did.
pub fn many(directory: &Path, first: u64, time: Duration, jobs: usize) -> Result<Summary, String> {
    let until = Instant::now() + time;
    let next = AtomicU64::new(first);
    let all = Mutex::new(Summary::default());
    let work = |job: usize| -> Result<(), String> {
        let directory = directory.join(job.to_string());
        std::fs::create_dir_all(&directory).map_err(text)?;
        while Instant::now() < until && all.lock().unwrap().findings.len() < 50 {
            let found = round(&directory, next.fetch_add(1, Ordering::Relaxed))?;
            let mut all = all.lock().unwrap();
            all.statements += found.statements;
            all.ran += found.ran;
            all.changed += found.changed;
            all.refused += found.refused;
            all.unsupported += found.unsupported;
            all.set_aside += found.set_aside;
            all.findings.extend(found.findings);
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let work = &work;
        let jobs: Vec<_> = (0..jobs.max(1))
            .map(|job| scope.spawn(move || work(job)))
            .collect();
        jobs.into_iter()
            .try_for_each(|job| job.join().map_err(|_| "a round panicked".to_owned())?)
    })?;
    Ok(all.into_inner().unwrap())
}

/// The summary as text, the shortest findings first.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut text = format!(
        "{} statements compared with SQLite, {} ran in both and changed {} rows, {} broke a \
         constraint in both, {} not supported yet, {} set aside, {} differences.",
        summary.statements,
        summary.ran,
        summary.changed,
        summary.refused,
        summary.unsupported,
        summary.set_aside,
        summary.findings.len()
    );
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(sql, _)| sql.len());
    for (sql, what) in findings.iter().take(20) {
        text += &format!("\n\n{sql}\n  {what}");
    }
    text
}
