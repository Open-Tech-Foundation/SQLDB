//! Statements that write, beside SQLite's: random tables with constraints and
//! foreign keys, and the same statements for both. They must fail alike, change as
//! many rows, and leave the same rows in a file that SQLite finds sound.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb::{Connection as Own, Database, ErrorKind, MemoryStorage, Options, Role, Storage};
use otf_sqldb_sim::Rng;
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
    /// The same with those that foreign keys and triggers changed.
    pub changed_in_all: u64,
    /// The rows that `RETURNING` gave.
    pub returned: u64,
    /// That both refused for a constraint.
    pub refused: u64,
    /// That we do not run yet.
    pub unsupported: u64,
    /// Where the two differ as `SPEC.md` says.
    pub set_aside: u64,
    /// The statements up to a difference, and what it is.
    pub findings: Vec<(String, String)>,
}

/// What a statement did, or the error.
type Done = Result<Did, Failed>;

#[derive(Debug, Clone, PartialEq, Default)]
struct Did {
    /// How many rows it changed.
    changed: u64,
    /// With those of foreign keys and triggers.
    in_all: u64,
    /// The last row number.
    rowid: Option<i64>,
    /// What `RETURNING` gave, in any order, and the names.
    rows: Vec<String>,
}

/// Whether a statement gives rows.
fn returns(sql: &str) -> bool {
    is_counted(sql) && sql.contains(" RETURNING ")
}

#[derive(Debug, Clone, PartialEq)]
struct Failed {
    constraint: bool,
    message: String,
}

fn failed(error: &otf_sqldb::Error) -> Failed {
    Failed {
        constraint: matches!(
            error.kind,
            ErrorKind::Constraint(_) | ErrorKind::Raised { .. }
        ),
        message: error.to_string(),
    }
}

/// Whether this inserts into a table with row numbers.
fn is_numbered(connection: &Connection, sql: &str) -> Result<bool, String> {
    let Some((_, table)) = sql
        .split_once(" INTO ")
        .filter(|_| sql.starts_with("INSERT"))
    else {
        return Ok(false);
    };
    let name = table.split([' ', '(']).next().unwrap_or_default();
    let tables = tables(connection).map_err(text)?;
    Ok(tables.iter().any(|(own, keyed)| own == name && !keyed))
}

/// Whether a statement changes rows, and not the schema or a transaction.
fn is_counted(sql: &str) -> bool {
    ["INSERT", "UPDATE", "DELETE", "WITH"]
        .iter()
        .any(|verb| sql.starts_with(verb))
}

fn theirs(connection: &Connection, sql: &str) -> Done {
    let before = connection.total_changes();
    let run = || -> rusqlite::Result<Did> {
        let rows = if returns(sql) {
            let mut rows = their_lines(connection, sql)?;
            rows.sort();
            rows.push(
                connection
                    .prepare(sql)?
                    .column_names()
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            rows
        } else {
            connection.execute(sql, [])?;
            Vec::new()
        };
        Ok(Did {
            changed: connection.changes(),
            in_all: connection.total_changes() - before,
            rowid: Some(connection.last_insert_rowid()),
            rows,
        })
    };
    run().map_err(|error| Failed {
        constraint: error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation),
        message: match &error {
            rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
            _ => error.to_string(),
        },
    })
}

/// The tables, and whether each has no row numbers.
fn tables(connection: &Connection) -> rusqlite::Result<Vec<(String, bool)>> {
    let names = "SELECT name, (SELECT wr FROM pragma_table_list(s.name)) FROM sqlite_schema s
        WHERE type = 'table' ORDER BY name";
    let mut tables = connection.prepare(names)?;
    let found = tables.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    found.collect()
}

fn all_of((name, keyed): &(String, bool)) -> String {
    if name == "sqlite_sequence" {
        // SQLite can leave out a 0 if it sees that nothing can be inserted.
        return "SELECT * FROM sqlite_sequence WHERE seq IS NOT 0 ORDER BY name".to_owned();
    }
    let rowid = if *keyed { "" } else { "rowid, " };
    format!("SELECT {rowid}* FROM \"{name}\" NOT INDEXED")
}

/// What there is. `DROP` and `CREATE` do not put it in the same order as SQLite.
const OBJECTS: &str = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name";

/// The definition of an object without quotes and spaces, which differ where a query
/// makes a table.
fn plain(line: String) -> String {
    let mut line = line.replace("\\n", "");
    line.retain(|letter| !letter.is_whitespace() && !matches!(letter, '"' | '\\'));
    line
}

/// The rows that a statement gives, as text.
fn their_lines(connection: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut rows = connection.prepare(sql)?;
    let width = rows.column_count();
    let mut rows = rows.raw_query();
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let mut line = String::new();
        for column in 0..width {
            line = line + " " + &their_text(row.get_ref(column)?);
        }
        found.push(line);
    }
    Ok(found)
}

/// The same for us, and the names.
fn our_lines(
    own: &mut Own<'_, MemoryStorage>,
    sql: &str,
) -> Result<(Vec<String>, String), otf_sqldb::Error> {
    let mut rows = own.query(sql, &[])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        let mut line = String::new();
        for value in row.values() {
            line = line + " " + &our_text(value);
        }
        found.push(line);
    }
    Ok((found, rows.names().join(" ")))
}

/// Runs a statement of ours.
fn ours(own: &mut Own<'_, MemoryStorage>, sql: &str) -> Result<Did, otf_sqldb::Error> {
    let before = own.total_changes();
    let (changed, rows) = if returns(sql) {
        let (mut rows, names) = our_lines(own, sql)?;
        rows.sort();
        rows.push(names);
        (own.changes(), rows)
    } else {
        (own.execute(sql, &[])?, Vec::new())
    };
    Ok(Did {
        changed,
        in_all: own.total_changes() - before,
        rowid: Some(own.last_insert_rowid()),
        rows,
    })
}

/// The rows of each table, as text.
fn their_rows(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut found = Vec::new();
    let read = |sql: &str| their_lines(connection, sql);
    found.extend(read(OBJECTS)?.into_iter().map(plain));
    for table in tables(connection)? {
        let rows = read(&all_of(&table))?;
        found.extend(rows.into_iter().map(|row| table.0.clone() + &row));
    }
    Ok(found)
}

fn our_rows(
    own: &mut Own<'_, MemoryStorage>,
    tables: &[(String, bool)],
) -> Result<Vec<String>, otf_sqldb::Error> {
    let mut read = |sql: &str| our_lines(own, sql).map(|found| found.0);
    let mut found: Vec<_> = read(OBJECTS)?.into_iter().map(plain).collect();
    for table in tables {
        let rows = read(&all_of(table))?;
        found.extend(rows.into_iter().map(|row| table.0.clone() + &row));
    }
    Ok(found)
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// Rows without their order, and without the numbers that they got by it.
fn unordered(rows: &[String]) -> Vec<String> {
    let is_other = |word: &&str| word.parse::<i64>().is_err();
    let rows = rows.iter();
    let mut rows: Vec<_> = rows
        .map(|row| {
            row.split(' ')
                .filter(is_other)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    rows.sort();
    rows
}

fn first_difference(ours: &[String], theirs: &[String]) -> Option<String> {
    let longest = ours.len().max(theirs.len());
    (0..longest).find_map(|place| {
        let (one, other) = (ours.get(place), theirs.get(place));
        (one != other).then(|| format!("a row of ours is {one:?}, of SQLite {other:?}"))
    })
}

/// Whether they differ as `SPEC.md` says they do.
fn is_set_aside(sql: &str, ours: &Done, theirs: &Done) -> bool {
    // A foreign key that makes no sense is an error where it matters. SQLite has it
    // matter in more places, and with `REPLACE` in fewer.
    let senseless = |done: &Done| {
        let message = done.as_ref().err().map_or("", |error| &error.message);
        message.starts_with("no such table: ") || message.starts_with("foreign key mismatch")
    };
    let alike = |one: &Failed, other: &Failed| one.constraint == other.constraint;
    let same = match (ours, theirs) {
        (Err(ours), Err(theirs)) => alike(ours, theirs),
        _ => false,
    };
    if (senseless(ours) || senseless(theirs)) && !same {
        return true;
    }
    // SQLite refuses this as well where no row refers to the key.
    let by_key = |error: &Failed| {
        let message = &error.message;
        message.starts_with("cannot UPDATE generated column")
            || message.starts_with("a foreign key cannot change the generated column")
    };
    if theirs.as_ref().is_err_and(by_key) && !sql.contains(" SET g")
        || ours.as_ref().is_err_and(by_key)
    {
        return true;
    }
    // SQLite takes this and does nothing.
    // Or reads a trigger with such a statement only once rows can set it off.
    let no_trigger = |error: &Failed| {
        error.message.contains("because it is a view")
            && (error.message.contains("in the trigger")
                || (theirs.is_ok() && sql.contains(" RETURNING ")))
    };
    if ours.as_ref().is_err_and(no_trigger) {
        return true;
    }
    // SQLite reads a trigger only where rows can set it off: not one for rows that a
    // conflict replaces or updates if nothing given can conflict.
    let in_trigger = |error: &Failed| {
        error
            .message
            .starts_with("cannot INSERT into generated column")
            && error.message.contains("in the trigger")
    };
    if ours.as_ref().is_err_and(in_trigger) {
        return true;
    }
    // SQLite makes such a table, and refuses rows for it.
    let loops = |error: &Failed| error.message.contains("generated column loop");
    if ours.as_ref().is_err_and(loops) {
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
    // A trigger may not delete from a table while SQLite replaces one of its rows.
    // And a foreign key of a row to itself can make it lose its place.
    let altered = sql.starts_with("ALTER TABLE");
    // What we refuse to alter, and SQLite does not: `NOT NULL` of a primary key, a table
    // with keys that wait, and a column that a trigger gives values for.
    let stricter = |error: &Failed| {
        let is_kept = error
            .message
            .ends_with("is in the primary key, which cannot be NULL");
        let used = error.message.starts_with("cannot drop column ")
            && error.message.contains(" as it is used in the trigger ");
        let broken = error.message.contains(" does not work as it is: cannot ")
            && error.message.contains(" generated column ");
        altered && (is_kept || used || broken || error.message.ends_with("is yet to be checked"))
    };
    let refuses = |error: &Failed| error.message == "constraint failed";
    if ours.as_ref().is_err_and(stricter) && theirs.as_ref().err().is_none_or(refuses) {
        return true;
    }
    // What an index asks for is calculated before we look whether the row number is
    // taken. There, this is an error of `abs()`.
    let overflows = |error: &Failed| error.message == "integer overflow";
    if ours.as_ref().is_err_and(overflows) && theirs.as_ref().is_err_and(|own| own.constraint) {
        return true;
    }
    let busy = |error: &Failed| {
        (error.message == "constraint failed" && !altered)
            || error.message == "database disk image is malformed"
    };
    theirs.as_ref().is_err_and(busy) || (ours != theirs && ours.as_ref().is_err_and(wrong_type))
}

/// Whether SQLite says only this much of a column that is added.
fn is_vague(ours: &Failed, theirs: &Failed) -> bool {
    (theirs.message == "NOT NULL constraint failed" && ours.message.starts_with(&theirs.message))
        || (theirs.message == "constraint failed" && ours.message.starts_with("a value of "))
}

/// Whether they name the same check that starts with a name in quotes. SQLite then says
/// that name only.
fn is_unquoted(ours: &str, theirs: &str) -> bool {
    let check = |message: &str| {
        let check = message.strip_prefix("CHECK constraint failed: ");
        check.map(str::to_owned)
    };
    let quoted = check(ours).filter(|check| check.starts_with('"'));
    let name = quoted.and_then(|check| check.split('"').nth(1).map(str::to_owned));
    name.is_some() && name == check(theirs)
}

/// Whether SQLite says of its own database that it is damaged, or that a foreign key is
/// broken where it can be no more.
fn is_broken(connection: &Connection) -> Result<bool, String> {
    let one = |sql: &str| connection.query_row(sql, [], |row| row.get::<_, String>(0));
    if one("PRAGMA integrity_check(1)").map_err(text)? != "ok" {
        return Ok(true);
    }
    Ok(connection.is_autocommit() && has_orphans(connection))
}

/// Whether rows refer to nothing.
fn has_orphans(connection: &Connection) -> bool {
    // A key that makes no sense cannot be checked.
    let keys = connection.prepare("PRAGMA foreign_key_check");
    keys.and_then(|mut keys| keys.exists([])).unwrap_or(false)
}

/// Whether there are very high row numbers. After the last of all, both have to guess
/// a free one.
fn guesses(connection: &Connection) -> Result<bool, String> {
    let rows = their_rows(connection).map_err(text)?;
    let high = |word: &str| word.parse().is_ok_and(|number: i64| number > 1 << 40);
    Ok(rows.iter().any(|row| row.split(' ').any(high)))
}

/// Has SQLite do what we did. It makes tables as we wrote them down, with `NOT NULL` in
/// their keys, but it must take the statement as it was too.
fn follow(
    connection: &Connection,
    own: &mut Own<'_, MemoryStorage>,
    sql: &str,
    done: bool,
) -> Done {
    let made = sql.strip_prefix("CREATE TABLE ").filter(|rest| {
        done && !rest
            .split('(')
            .next()
            .is_some_and(|name| name.contains(" AS "))
    });
    let Some(rest) = made else {
        return theirs(connection, sql);
    };
    let name = rest.split('(').next().unwrap_or_default().trim();
    let stored = format!("SELECT sql FROM sqlite_schema WHERE name = '{name}'");
    let read = || -> Result<String, otf_sqldb::Error> {
        let mut rows = own.query(&stored, &[])?;
        let row = rows.next()?;
        row.map_or(Ok(String::new()), |row| row.get(0))
    };
    let mut read = read;
    let stored = read().map_err(|error| failed(&error))?;
    for sql in ["SAVEPOINT own", sql, "ROLLBACK TO own", "RELEASE own"] {
        if let Err(error) = theirs(connection, sql) {
            let _ = connection.execute_batch("ROLLBACK TO own; RELEASE own");
            return Err(error);
        }
    }
    theirs(connection, &stored)
}

fn opened(path: &Path) -> Result<Connection, String> {
    let connection = Connection::open(path).map_err(text)?;
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; PRAGMA foreign_keys = ON;
             PRAGMA cell_size_check = ON",
        )
        .map_err(text)?;
    for config in [
        DbConfig::SQLITE_DBCONFIG_DQS_DML,
        DbConfig::SQLITE_DBCONFIG_DQS_DDL,
    ] {
        connection.set_db_config(config, false).map_err(text)?;
    }
    Ok(connection)
}

/// Whether SQLite calculates with what is put into a view before it has the type that
/// it is shown with (`SPEC.md` §2.4).
fn is_untyped(sql: &str) -> bool {
    let shown = sql.split_once(" RETURNING ").map_or("", |(_, shown)| shown);
    let calculated = |sign| shown.contains(sign);
    sql.starts_with("INSERT")
        && sql.contains(" INTO w(")
        && ["(", "||", " + ", "-"].into_iter().any(calculated)
}

/// Triggers of random statements can take turns for very long.
const MOST_STEPS: Option<u64> = Some(3_000_000);

/// Runs statements in both, and compares what they do. `made` come first, and with
/// `given` they are SQLite's alone, whose file we then open. Returns how many of the
/// others ran before a difference, and that.
///
/// # Errors
///
/// When the database cannot be made.
fn compare(
    directory: &Path,
    made: &[String],
    statements: &[String],
    given: bool,
    steps: Option<u64>,
    summary: &mut Summary,
) -> Result<Option<(usize, String)>, String> {
    let path = directory.join("writes.db");
    let _ = std::fs::remove_file(&path);
    let mut connection = opened(&path)?;
    let storage = MemoryStorage::new();
    if given {
        for sql in made {
            let _ = connection.execute_batch(sql);
        }
        // It counts changes, and we were not there.
        connection = opened(&path)?;
        let bytes = std::fs::read(&path).map_err(text)?;
        storage.write(Role::Database, 0, &bytes).map_err(text)?;
    }
    let mut options = Options::default();
    options.running.steps = steps;
    let database = Database::open(storage.another(), options).map_err(text)?;
    let mut own = database.connect();
    let first = if given { &[][..] } else { made };
    let all = first
        .iter()
        .map(|sql| (0, sql))
        .chain((1..).zip(statements));
    for (place, sql) in all {
        summary.statements += 1;
        let differs = |what: String| Ok(Some((place, what)));
        let before = [own.last_insert_rowid(), connection.last_insert_rowid()];
        let our = ours(&mut own, sql);
        if let Err(error) = &our
            && matches!(error.kind, ErrorKind::Unsupported(_))
        {
            summary.unsupported += 1;
            return Ok(None);
        }
        // SQLite lets triggers run ten times as deep.
        if let Err(error) = &our
            && matches!(error.kind, ErrorKind::Limit(_))
        {
            summary.set_aside += 1;
            return Ok(None);
        }
        let our = our.map_err(|error| failed(&error));
        let their = follow(&connection, &mut own, sql, our.is_ok());
        // `RESEARCH.md` §1.8: SQLite can damage its own database.
        let same = match (&our, &their) {
            (Ok(our), Ok(their)) => {
                !is_counted(sql)
                    || ((our.changed, our.in_all) == (their.changed, their.in_all)
                        && our.rows == their.rows)
            }
            (Err(our), Err(their)) => our.constraint == their.constraint || is_vague(our, their),
            _ => false,
        };
        // A broken key that SQLite did not see. Only a deferred one may wait.
        // One that a trigger does not let go is overwritten all the same, if the
        // conflict is about the key that the table is stored by.
        let kept = |sql: &String| sql.contains(" DELETE ON ") && sql.contains("RAISE(IGNORE)");
        let overwritten = matches!((&our, &their), (Err(our), Ok(_)) if our.message.starts_with("UNIQUE"))
            && made.iter().chain(statements).any(kept);
        // SQLite counts broken keys, and miscounts if a trigger changes the row that is
        // about to be changed or deleted.
        // Rows that a trigger adds, as `REPLACE` deletes others, to the table that is read.
        let deletes = |sql: &String| sql.starts_with("CREATE TRIGGER") && sql.contains("DELETE ON");
        let read_late = matches!((&our, &their), (Ok(our), Ok(their)) if our.changed < their.changed)
            && sql.starts_with("INSERT OR REPLACE")
            && sql.contains(") SELECT ")
            && made.iter().chain(statements).any(deletes);
        // Of a column that is not there.
        let of_nothing = matches!((&our, &their), (Err(our), Ok(_)) if our.message.starts_with("no such column"))
            && sql.starts_with("CREATE TRIGGER")
            && sql.contains(" UPDATE OF ");
        let early = |sql: &String| sql.starts_with("CREATE TRIGGER") && !sql.contains(" AFTER ");
        // `RESEARCH.md` §1.11: or if it looks for them in an index with a generated column.
        let is_indexed = |sql: &String| sql.contains("INDEX ") && sql.contains("g");
        let miscounted = matches!((&our, &their), (Ok(_), Err(their)) if their.message.starts_with("FOREIGN KEY"))
            && made
                .iter()
                .chain(statements)
                .any(|sql| early(sql) || is_indexed(sql))
            // One that makes no sense says nothing of the others.
            && our_lines(&mut own, "PRAGMA foreign_key_check").map_or(true, |rows| rows.0.is_empty());
        let unseen = matches!((&our, &their), (Err(our), Ok(_)) if our.message.starts_with("FOREIGN KEY"))
            && has_orphans(&connection)
            && !made.iter().any(|sql| sql.contains("DEFERRABLE"));
        // SQLite checks no names after `DO UPDATE` where nothing can conflict: without a
        // target, for a row number that is not given, or for the second of two.
        let unread = matches!(&our, Err(our) if our.message.starts_with("no such column"))
            && !matches!(&their, Err(their) if their.message.starts_with("no such"))
            && (["ON CONFLICT DO UPDATE", "id) DO UPDATE"]
                .iter()
                .any(|text| sql.contains(text))
                || sql.matches("ON CONFLICT(").count() > 1);
        if miscounted
            || unread
            || read_late
            || of_nothing
            || is_set_aside(sql, &our, &their)
            || unseen
            || overwritten
            || (!same && is_broken(&connection)?)
        {
            summary.set_aside += 1;
            return Ok(None);
        }
        match (&our, &their) {
            (Ok(our), Ok(their)) => {
                summary.ran += 1;
                if is_counted(sql) {
                    summary.changed += our.changed;
                    summary.changed_in_all += our.in_all;
                    let both = [our, their].map(|did| (did.changed, did.in_all));
                    if both[0] != both[1] {
                        let what = both.map(|(own, all)| format!("{own} ({all} in all)"));
                        return differs(format!("we changed {} rows, SQLite {}", what[0], what[1]));
                    }
                }
                // An upsert can change rows and insert none. Then both keep what was
                // inserted before, which for SQLite can be by a statement that failed.
                let inserted = [our.rowid, their.rowid] != before.map(Some);
                if our.changed > 0
                    && our.rowid != their.rowid
                    && inserted
                    && is_numbered(&connection, sql)?
                {
                    let far = |row: Option<i64>| row.is_some_and(|row| row > 1 << 40);
                    if guesses(&connection)? || (far(our.rowid) && far(their.rowid)) {
                        summary.set_aside += 1;
                        return Ok(None);
                    }
                    return differs(format!(
                        "we inserted row {:?}, SQLite {:?}",
                        our.rowid, their.rowid
                    ));
                }
                summary.returned += our.rows.len().saturating_sub(1) as u64;
                if let Some(what) = first_difference(&our.rows, &their.rows) {
                    if guesses(&connection)? || is_untyped(sql) {
                        summary.set_aside += 1;
                        return Ok(None);
                    }
                    return differs(format!("of RETURNING, {what}"));
                }
            }
            (Err(our), Err(their)) => {
                summary.refused += u64::from(their.constraint);
                // Foreign keys are independent of all else that can be wrong, so
                // either may be found first.
                let foreign = |error: &Failed| error.message.starts_with("FOREIGN KEY");
                if foreign(our) || foreign(their) || is_vague(our, their) {
                } else if our.constraint != their.constraint
                    || (our.constraint
                        && our.message != their.message
                        && !is_unquoted(&our.message, &their.message)
                        // SQLite does not say which.
                        && !sql.starts_with("ALTER TABLE"))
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
        if own.in_transaction() == connection.is_autocommit() {
            return differs("only one of us is in a transaction".to_owned());
        }
        if sql.starts_with("DROP TABLE") {
            // In SQLite `changes()` can be the rows that others referred to.
            let none = "DELETE FROM log WHERE 0";
            let _ = (ours(&mut own, none), theirs(&connection, none));
        }
        let known = tables(&connection).map_err(text)?;
        let rows = match our_rows(&mut own, &known) {
            // We do not read what cannot be calculated either.
            Err(error) if error.to_string().contains("generated column loop") => {
                summary.set_aside += 1;
                return Ok(None);
            }
            rows => rows.map_err(text)?,
        };
        let their = their_rows(&connection).map_err(text)?;
        if let Some(what) = first_difference(&rows, &their) {
            // Triggers can see in which order a foreign key acts on rows.
            let has = |what: &str| made.iter().chain(statements).any(|sql| sql.contains(what));
            let only_order = has("CREATE TRIGGER")
                && (has(" CASCADE") || has(" SET NULL") || has(" SET DEFAULT"))
                && unordered(&rows) == unordered(&their);
            if only_order || guesses(&connection)? || is_broken(&connection)? {
                summary.set_aside += 1;
                return Ok(None);
            }
            return differs(what);
        }
    }
    let end = statements.len();
    // Of our own database we must say what SQLite says of the file. A foreign key can
    // be broken until the transaction ends.
    let mut ours = own.query("PRAGMA integrity_check", &[]).map_err(text)?;
    let row = ours.next().map_err(text)?.ok_or("no answer")?;
    let found: String = row.get(0).map_err(text)?;
    if found != "ok" {
        return Ok(Some((end, format!("our check says: {found}"))));
    }
    drop(ours);
    drop(own);
    if !connection.is_autocommit() {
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
    let sound = |connection: &Connection| -> Result<String, String> {
        let problems = connection.query_row("PRAGMA integrity_check(5)", [], |row| row.get(0));
        problems.map_err(text)
    };
    let problems = sound(&ours)?;
    if problems != "ok" {
        return Ok(Some((end, format!("our file is damaged: {problems}"))));
    }
    if sound(&connection)? != "ok" {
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

/// Generated columns are known by their names. Another that is given fails in both.
fn is_generated(column: &str) -> bool {
    let rest = column.strip_prefix('g');
    rest.is_some_and(|rest| rest.parse::<u8>().is_ok())
}

struct Writer {
    rng: Rng,
    /// Tables with their columns. Those that `is_generated` cannot be given.
    tables: Vec<(String, Vec<String>)>,
    /// What a foreign key can refer to, each with the types of the columns.
    keys: Vec<(Vec<String>, String)>,
    /// Whether there are foreign keys or triggers.
    related: bool,
    /// Whether there may be triggers.
    triggers: bool,
    /// What made the tables and indexes, to make them again.
    made: Vec<String>,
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
        match self.rng.below(9) {
            0 => format!("{column} IS NOT NULL"),
            7 => format!("length({column}) < 3"),
            8 => format!("coalesce(date({column}), abs({column})) > 0"),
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
        if self.rng.percent(35) {
            for name in ["g1", "g2"].iter().take(1 + self.rng.index(2)) {
                let kind = if strict {
                    self.one(&["ANY", "TEXT", "INT", "REAL"])
                } else {
                    self.one(&["", "INT", "TEXT", "REAL", "NUMERIC"])
                };
                let part = self.generated(name, kind, &names);
                let place = self.rng.index(types.len());
                parts.insert(place, part);
                names.push((*name).to_owned());
            }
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
            // Mostly of the same types.
            let mixed = self.rng.percent(25);
            let mut sensible = sensible.iter().filter_map(|(kinds, parent)| {
                let own = match kinds.as_slice() {
                    [one] => {
                        let mut pairs = types.iter().zip(["a", "b", "c", "d"]);
                        pairs.find(|(kind, _)| mixed || *kind == one)?.1
                    }
                    both => (mixed || types.starts_with(both)).then_some("a, b")?,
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
        self.made.extend(made.iter().cloned());
        made
    }

    /// The definition of a generated column.
    fn generated(&mut self, name: &str, kind: &str, columns: &[String]) -> String {
        let mut others = columns.to_vec();
        if self.rng.percent(5) {
            // Perhaps one that comes later, or itself.
            others.push(self.one(&["g1", "g2"]).to_owned());
        }
        let one = others[self.rng.index(others.len())].clone();
        let two = others[self.rng.index(others.len())].clone();
        let value = match self.rng.below(8) {
            0 => format!("coalesce({one}, {two})"),
            1 => format!("{one} || {two}"),
            2 => format!("{one} + {two}"),
            3 | 4 => one,
            5 => format!("CASE WHEN {one} < {two} THEN {one} END"),
            6 => format!("length({one})"),
            _ => self.expression(&[one]),
        };
        let mut part = format!("{name} {kind}{} AS ({value})", self.collation());
        part += self.one(&["", " STORED", " STORED", " VIRTUAL"]);
        if self.rng.percent(15) {
            part += &format!(" NOT NULL{}", self.conflict(35));
        }
        if self.rng.percent(15) {
            part += &format!(" CHECK ({})", self.condition(&[name.to_owned()]));
        }
        part
    }

    /// A trigger, with what its rows can say in a table that logs them.
    fn trigger(&mut self) -> String {
        let place = self.rng.index(self.tables.len());
        self.trigger_on(place)
    }

    /// A view of one table, that can be written to once it has triggers.
    fn view(&mut self) -> String {
        let (table, columns) = self.tables[self.rng.index(self.tables.len())].clone();
        let shown: Vec<_> = (0..2 + self.rng.below(3))
            .map(|place| {
                let value = if self.rng.percent(60) {
                    columns[self.rng.index(columns.len())].clone()
                } else {
                    self.expression(&columns)
                };
                format!("{value} AS v{place}")
            })
            .collect();
        let names = (0..shown.len()).map(|place| format!("v{place}")).collect();
        self.tables.push(("w".to_owned(), names));
        let distinct = self.one(&["", "", "", "DISTINCT "]);
        let filter = if self.rng.percent(30) {
            format!(" WHERE {}", self.condition(&columns))
        } else {
            String::new()
        };
        let limit = self.one(&["", "", "", " LIMIT 4"]);
        let shown = shown.join(", ");
        format!("CREATE VIEW w AS SELECT {distinct}{shown} FROM {table} NOT INDEXED{filter}{limit}")
    }

    fn trigger_on(&mut self, place: usize) -> String {
        let (table, columns) = self.tables[place].clone();
        // What it does is seen, so the order of rows is too.
        self.related = true;
        let name = format!("r{}", self.rng.below(5));
        let time = if (table == "w") == self.rng.percent(98) {
            "INSTEAD OF "
        } else {
            self.one(&["BEFORE ", "AFTER ", "AFTER ", ""])
        };
        let (event, rows) = match self.rng.below(4) {
            0 | 1 => ("INSERT".to_owned(), &["new"][..]),
            2 => ("DELETE".to_owned(), &["old"][..]),
            _ if self.rng.percent(30) => {
                let of = columns[self.rng.index(columns.len())].clone();
                (format!("UPDATE OF {of}"), &["old", "new"][..])
            }
            _ => ("UPDATE".to_owned(), &["old", "new"][..]),
        };
        let seen: Vec<_> = rows
            .iter()
            .flat_map(|row| columns.iter().map(move |column| format!("{row}.{column}")))
            .collect();
        let when = if self.rng.percent(35) {
            let (one, two) = (self.seen(&seen), self.seen(&seen));
            let compare = self.one(&["IS NOT", "=", "<", "IS"]);
            format!(" WHEN {one} {compare} {two}")
        } else {
            String::new()
        };
        let there = self.one(&["", "", "IF NOT EXISTS "]);
        let steps: Vec<_> = (0..1 + self.rng.below(3))
            .map(|_| self.step(&name, &seen))
            .collect();
        format!(
            "CREATE TRIGGER {there}{name} {time}{event} ON {table}{when} BEGIN {}; END",
            steps.join("; ")
        )
    }

    /// Mostly a value of a row that a trigger sees.
    fn seen(&mut self, seen: &[String]) -> String {
        if self.rng.percent(30) {
            return self.value().to_owned();
        }
        let one = seen[self.rng.index(seen.len())].clone();
        self.expression(&[one])
    }

    fn step(&mut self, name: &str, seen: &[String]) -> String {
        let (table, columns) = self.tables[self.rng.index(self.tables.len())].clone();
        let column = columns[self.rng.index(columns.len())].clone();
        let (one, two) = (self.seen(seen), self.seen(seen));
        // SQLite may go through an index here, and nothing can be said against it. So no
        // condition that one is good for.
        let given = columns.iter().find(|name| !is_generated(name));
        let given = given.unwrap_or(&column).clone();
        let set = if is_generated(&column) {
            &given
        } else {
            &column
        };
        let filter = format!("WHERE +{column} = {two}");
        let or = self.or();
        match self.rng.below(16) {
            0..=4 => format!("INSERT INTO log(what, x, y) VALUES ('{name}', {one}, {two})"),
            5 => format!(
                "INSERT INTO log(what, x, y) SELECT '{name}', changes(), count(*) FROM {table}"
            ),
            6 | 7 => {
                let some = self.some(&columns);
                let values: Vec<_> = some.iter().map(|_| self.seen(seen)).collect();
                let list = some.join(", ");
                format!(
                    "INSERT{or} INTO {table}({list}) VALUES ({})",
                    values.join(", ")
                )
            }
            8..=10 => format!("UPDATE{or} {table} SET {set} = {one} {filter}"),
            11 | 12 => format!("DELETE FROM {table} {filter}"),
            13 => {
                let how = self.one(&["ABORT", "FAIL", "ROLLBACK"]);
                format!("SELECT RAISE({how}, 'stop ' || {one}) WHERE {one} = {two}")
            }
            14 => format!("SELECT CASE WHEN {one} < {two} THEN RAISE(IGNORE) END"),
            _ => format!("SELECT {column}, {one} FROM {table}"),
        }
    }

    /// The columns that this can be given for, mostly all.
    fn some(&mut self, columns: &[String]) -> Vec<String> {
        let mut some: Vec<_> = columns.to_vec();
        some.retain(|name| {
            self.rng.percent(match name.as_str() {
                "id" => 40,
                name if is_generated(name) => 1,
                _ => 88,
            })
        });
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

    /// `ON CONFLICT …` for an insert, which can also name no constraint of the table.
    fn upsert(&mut self, table: &str, columns: &[String]) -> String {
        let mut text = String::new();
        let clauses = 1 + self.rng.index(2);
        for clause in 1..=clauses {
            let bare = clause == clauses && self.rng.percent(40);
            if !bare {
                let mut on = columns.to_vec();
                let first = self.rng.index(on.len());
                on.rotate_left(first);
                on.truncate(1 + self.rng.index(2));
                text += &format!(" ON CONFLICT({})", on.join(", "));
            } else {
                text += " ON CONFLICT";
            }
            if self.rng.percent(25) {
                text += " DO NOTHING";
                continue;
            }
            let set: Vec<_> = (0..1 + self.rng.index(2))
                .map(|_| {
                    let mut column = &columns[self.rng.index(columns.len())];
                    if is_generated(column) {
                        column = &columns[0];
                    }
                    let other = &columns[self.rng.index(columns.len())];
                    let value = match self.rng.below(6) {
                        0..=2 => format!("excluded.{other}"),
                        3 => format!("{table}.{other}"),
                        4 => self.value().to_owned(),
                        _ => format!("{table}.{column} || excluded.{other}"),
                    };
                    format!("{column} = {value}")
                })
                .collect();
            text += &format!(" DO UPDATE SET {}", set.join(", "));
            if self.rng.percent(25) {
                let one = &columns[self.rng.index(columns.len())];
                let sign = self.one(&["<>", "<", "IS NOT"]);
                text += &format!(" WHERE {table}.{one} {sign} excluded.{one}");
            }
        }
        text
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
        let upsert = if self.rng.percent(35) {
            self.upsert(&table, &columns)
        } else {
            String::new()
        };
        format!(
            "INSERT{or} INTO {table}({list}) VALUES {}{upsert}",
            rows.join(", ")
        )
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
        if self.rng.percent(97) {
            columns.retain(|column| !is_generated(column));
        }
        if columns.is_empty() {
            columns.clone_from(&all);
        }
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

    /// The same with `RETURNING`.
    fn returning(&mut self, sql: String) -> String {
        let is = |name: &str| {
            let word = |word: &str| word.split('(').next() == Some(name);
            sql.split(' ').take(5).any(word)
        };
        let Some((table, columns)) = self.tables.iter().find(|(name, _)| is(name)).cloned() else {
            return sql;
        };
        let shown: Vec<_> = (0..1 + self.rng.index(3))
            .map(|_| {
                let one = columns[self.rng.index(columns.len())].clone();
                // SQLite may look at another table once, or each time that a foreign key
                // has changed it, as its indexes have it.
                let (other, others) = if self.related {
                    (table.clone(), columns.clone())
                } else {
                    self.tables[self.rng.index(self.tables.len())].clone()
                };
                let two = others[self.rng.index(others.len())].clone();
                match self.rng.below(14) {
                    0..=2 => "*".to_owned(),
                    3 => "rowid".to_owned(),
                    4 => format!("{table}.{one} AS x"),
                    5 | 6 => self.expression(&columns),
                    7 => format!("(SELECT count(*) FROM {table})"),
                    8 => format!("(SELECT count({two}) FROM {other} NOT INDEXED)"),
                    9 => {
                        format!("EXISTS (SELECT 1 FROM {other} AS o WHERE o.{two} = {table}.{one})")
                    }
                    10 => format!("(SELECT count(y) FROM (SELECT {one} AS y FROM {table}))"),
                    11 => format!("{one} IN (SELECT {two} FROM {other})"),
                    _ => one,
                }
            })
            .collect();
        // Which row comes first is seen by what the others are then.
        let sql = if sql.starts_with("DELETE") && !sql.contains("NOT INDEXED") {
            sql.replacen(
                &format!("FROM {table}"),
                &format!("FROM {table} NOT INDEXED"),
                1,
            )
        } else {
            sql
        };
        format!("{sql} RETURNING {}", shown.join(", "))
    }

    /// One that alters a table. What comes later mostly takes it as done.
    fn alter(&mut self) -> String {
        let place = self.rng.index(self.tables.len());
        let (table, columns) = self.tables[place].clone();
        let at = self.rng.index(columns.len());
        let column = columns[at].clone();
        let new = self.one(&["a", "e", "f", "\"g g\"", "\"select\"", "h"]);
        let done = self.rng.percent(90);
        let free = done && !columns.iter().any(|column| column == new);
        match self.rng.below(12) {
            0 | 1 => {
                let to = self.one(&["w", "\"w w\"", "t0", "t1"]);
                if done && !self.tables.iter().any(|(name, _)| name == to) {
                    to.clone_into(&mut self.tables[place].0);
                }
                format!("ALTER TABLE {table} RENAME TO {to}")
            }
            2..=4 => {
                if free {
                    new.clone_into(&mut self.tables[place].1[at]);
                }
                format!("ALTER TABLE {table} RENAME COLUMN {column} TO {new}")
            }
            5 if self.rng.percent(50) => {
                let new = self.one(&["g1", "g3", "g4"]);
                let kind = self.one(&["", "", "INT", "TEXT", "REAL", "ANY"]);
                let made = self.generated(new, kind, &columns);
                if done && !made.contains("STORED") && !columns.iter().any(|own| own == new) {
                    self.tables[place].1.push(new.to_owned());
                }
                format!("ALTER TABLE {table} ADD COLUMN {made}")
            }
            5 | 6 => {
                let kind = self.one(&["", "", "INT", "TEXT", "REAL", "ANY"]);
                let mut sql = format!("ALTER TABLE {table} ADD COLUMN {new} {kind}");
                sql += self.collation();
                if self.rng.percent(60) {
                    sql += &format!(" DEFAULT {}", self.value());
                }
                if self.rng.percent(20) {
                    sql += &format!(" NOT NULL{}", self.conflict(35));
                }
                if self.rng.percent(20) {
                    sql += &format!(" CHECK ({})", self.condition(&[new.to_owned()]));
                }
                if self.rng.percent(10) {
                    sql += &format!(" REFERENCES {table}(id)");
                    self.related = true;
                }
                if free {
                    self.tables[place].1.push(new.to_owned());
                }
                sql
            }
            7 | 8 => {
                if done && columns.len() > 1 && column != "id" {
                    self.tables[place].1.remove(at);
                }
                format!("ALTER TABLE {table} DROP COLUMN {column}")
            }
            9 => format!("ALTER TABLE {table} DROP CONSTRAINT small"),
            10 => {
                let conflict = self.conflict(35);
                let how = if self.rng.percent(50) {
                    "DROP NOT NULL".to_owned()
                } else {
                    format!("SET NOT NULL{conflict}")
                };
                format!("ALTER TABLE {table} ALTER COLUMN {column} {how}")
            }
            _ => {
                let name = self.one(&["", "CONSTRAINT small ", "CONSTRAINT other "]);
                let check = self.condition(&columns);
                format!("ALTER TABLE {table} ADD {name}CHECK ({check})")
            }
        }
    }

    /// One that changes the schema.
    fn change(&mut self) -> String {
        if self.rng.percent(35) {
            return self.alter();
        }
        let (table, columns) = self.tables[self.rng.index(self.tables.len())].clone();
        let number = self.rng.below(4);
        let allowed = |own: &mut Self, what| if own.rng.percent(30) { what } else { "" };
        match self.rng.below(15) {
            12 | 13 if self.triggers => self.trigger(),
            14 if self.triggers => format!("DROP TRIGGER r{number}"),
            0 | 1 => format!("DROP TABLE {table}"),
            2 => "DROP TABLE x".to_owned(),
            3 => format!("DROP INDEX {}{table}{number}", allowed(self, "IF EXISTS ")),
            4 | 5 => {
                let unique = self.one(&["", "UNIQUE "]);
                let filter = if self.rng.percent(25) {
                    format!(" WHERE {}", self.condition(&columns))
                } else {
                    String::new()
                };
                let key = self.expression(&columns);
                let there = allowed(self, "IF NOT EXISTS ");
                let key = if key.contains(' ') {
                    format!("({key})")
                } else {
                    key
                };
                format!("CREATE {unique}INDEX {there}{table}{number} ON {table}({key}){filter}")
            }
            6 => {
                let one = self.expression(&columns);
                let two = columns[self.rng.index(columns.len())].clone();
                format!("CREATE TABLE x AS SELECT {two}, {one}, {two} FROM {table} NOT INDEXED")
            }
            7 => format!("CREATE VIEW v AS SELECT * FROM {table}"),
            8 => "DROP VIEW v".to_owned(),
            _ => self.made[self.rng.index(self.made.len())].clone(),
        }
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
            if self.rng.percent(8) {
                let name = self.one(&["s", "t"]);
                let what = self.one(&["SAVEPOINT", "SAVEPOINT", "ROLLBACK TO", "RELEASE"]);
                all.push(format!("{what} {name}"));
            }
            let next = if self.rng.percent(8) {
                self.change()
            } else {
                let next = self.statement();
                if self.rng.percent(30) {
                    self.returning(next)
                } else {
                    next
                }
            };
            all.push(next);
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
        triggers: false,
        made: Vec::new(),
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
    let mut before = Vec::new();
    if writer.rng.percent(50) {
        writer.triggers = true;
        made.push("CREATE TABLE log(n INTEGER PRIMARY KEY, what, x, y)".to_owned());
        let view = writer.rng.percent(35);
        if view {
            let view = writer.view();
            writer.made.push(view.clone());
            made.push(view);
        }
        for number in 0..1 + writer.rng.below(4) {
            let trigger = if view && number < 2 {
                writer.trigger_on(writer.tables.len() - 1)
            } else {
                writer.trigger()
            };
            writer.made.push(trigger.clone());
            made.push(trigger);
        }
        if writer.rng.percent(40) {
            before.push("PRAGMA recursive_triggers = ON".to_owned());
        }
    }
    let mut statements = writer.statements(30);
    statements.splice(0..0, before);
    let mut summary = Summary::default();
    let wrong = |error| format!("seed {seed}: {error}");
    let given = seed.is_multiple_of(2);
    let found = compare(
        directory,
        &made,
        &statements,
        given,
        MOST_STEPS,
        &mut summary,
    )
    .map_err(wrong)?;
    if let Some((count, what)) = found {
        let shorter = shrink(directory, made, statements, given, count, what);
        summary.findings.push(shorter);
    }
    Ok(summary)
}

/// Leaves out what a difference does not need.
fn shrink(
    directory: &Path,
    mut made: Vec<String>,
    mut statements: Vec<String>,
    given: bool,
    count: usize,
    mut what: String,
) -> (String, String) {
    statements.truncate(count);
    // Another difference is as good, but not one that SQLite has with itself.
    let still = |made: &[String], statements: &[String]| {
        compare(
            directory,
            made,
            statements,
            given,
            MOST_STEPS,
            &mut Summary::default(),
        )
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
        for given in [true, false] {
            let before = summary.statements;
            let (first, then) = (lines(made), lines(statements));
            let found = compare(directory, &first, &then, given, None, &mut summary)?;
            let count = usize::try_from(summary.statements - before).map_err(text)?;
            let first = if given { 0 } else { first.len() };
            // Chosen ones must be compared to the end.
            let early = (count < first + then.len()).then(|| {
                let place = count.saturating_sub(first);
                (place, "the comparison ends here".to_owned())
            });
            if let Some((count, what)) = found.or(early) {
                let place = count.checked_sub(1).and_then(|place| then.get(place));
                let place = place.cloned().unwrap_or_default();
                summary.findings.push((format!("{made}\n-- {place}"), what));
            }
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
            all.changed_in_all += found.changed_in_all;
            all.refused += found.refused;
            all.returned += found.returned;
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
        "{} statements compared with SQLite, {} ran in both, changed {} rows, {} with \
         those of foreign keys and triggers, and \
         returned {}, {} broke a \
         constraint in both, {} not supported yet, {} set aside, {} differences.",
        summary.statements,
        summary.ran,
        summary.changed,
        summary.changed_in_all,
        summary.returned,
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
