//! Scans and seeks in files that SQLite wrote, compared with its answers.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::Path;

use otf_sqldb_format::{Collation, KeyPart, PageNumber, Record, Value};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Cursor, MemoryStorage, Reader, Result, Role, Storage};
use rusqlite::{Connection, params, types::Value as Sql};

mod common;
use common::{Row, TREES, build, columns, directory, select, sql, value};

type Database = Reader<MemoryStorage>;

fn open(bytes: &[u8]) -> Result<Database> {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, bytes)?;
    Ok(Reader::open(storage)?.expect("an empty database"))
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
fn entry(cursor: &Cursor<'_, MemoryStorage>, columns: usize) -> Result<Option<Row>> {
    let Some(record) = cursor.record()? else {
        return Ok(None);
    };
    let mut row: Row = cursor.rowid()?.map(Sql::Integer).into_iter().collect();
    row.extend(values(&record, columns)?);
    Ok(Some(row))
}

fn scan(cursor: &mut Cursor<'_, MemoryStorage>, forward: bool, columns: usize) -> Result<Vec<Row>> {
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
fn roots(database: &Database) -> Result<BTreeMap<String, PageNumber>> {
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

fn cursor<'d>(database: &'d Database, tree: &str, root: PageNumber) -> Cursor<'d, MemoryStorage> {
    if tree == "t" {
        database.table(root)
    } else {
        database.index(root)
    }
}

fn borrow(value: &Sql) -> Value<'_> {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(value) => Value::Integer(*value),
        Sql::Real(value) => Value::Real(*value),
        Sql::Text(text) => Value::Text(text.as_bytes()),
        Sql::Blob(bytes) => Value::Blob(bytes),
    }
}

fn part(value: &Sql, collation: Collation, descending: bool) -> KeyPart<'_> {
    KeyPart {
        value: borrow(value),
        collation,
        descending,
    }
}

fn binary(value: &Sql, descending: bool) -> [KeyPart<'_>; 1] {
    [part(value, Collation::Binary, descending)]
}

/// Both seeks, compared with how many entries SQLite counts before the key and
/// before the first one after it.
fn seeks(
    cursor: &mut Cursor<'_, MemoryStorage>,
    all: &[Row],
    key: &[KeyPart<'_>],
    ranks: (i64, i64),
) {
    let [first, after] = [ranks.0, ranks.1].map(|rank| usize::try_from(rank).unwrap());
    let found = cursor.seek_key(key).unwrap();
    assert_eq!(found, after > first, "{key:?}");
    assert!(
        entry(cursor, usize::MAX).unwrap().as_ref() == all.get(first),
        "{key:?}"
    );
    // From there on both ways.
    if first > 0 && first < all.len() {
        assert!(cursor.backward().unwrap());
        assert!(
            entry(cursor, usize::MAX).unwrap().as_ref() == all.get(first - 1),
            "{key:?}"
        );
    }
    assert_eq!(cursor.seek_after(key).unwrap(), after < all.len());
    assert!(
        entry(cursor, usize::MAX).unwrap().as_ref() == all.get(after),
        "{key:?}"
    );
}

fn agrees(name: &str, page_size: usize, reserved: u8) {
    let path = directory(name).join("a.db");
    let rows = if page_size > 4096 { 150 } else { 600 };
    let connection = build(&path, page_size, reserved, rows, false);
    let database = open(&std::fs::read(&path).unwrap()).unwrap();
    let roots = roots(&database).unwrap();
    let mut trees = BTreeMap::new();
    for (tree, query) in TREES {
        let mut expected = select(&connection, query);
        let mut cursor = cursor(&database, tree, roots[tree]);
        assert!(
            scan(&mut cursor, true, usize::MAX).unwrap() == expected,
            "{name}: {tree}"
        );
        trees.insert(tree, expected.clone());
        expected.reverse();
        assert!(
            scan(&mut cursor, false, usize::MAX).unwrap() == expected,
            "{name}: {tree} backward"
        );
    }

    let mut rng = Rng::new(5);
    let mut table = database.table(roots["t"]);
    let most = i64::try_from(rows).unwrap() * 2;
    let near = |rng: &mut Rng| i64::try_from(rng.below(most.unsigned_abs())).unwrap() - most / 2;
    for step in 0..400 {
        let row = match step {
            0 => i64::MIN,
            1 => i64::MAX,
            _ => near(&mut rng),
        };
        let mut query = connection
            .prepare_cached("SELECT min(rowid), (SELECT max(rowid) FROM t WHERE rowid < ?1) FROM t WHERE rowid >= ?1")
            .unwrap();
        let (at, before): (Option<i64>, Option<i64>) = query
            .query_row([row], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(table.seek_row(row).unwrap(), at == Some(row));
        assert_eq!(table.rowid().unwrap(), at, "{row}");
        if at.is_some() {
            assert_eq!(table.backward().unwrap(), before.is_some());
            assert_eq!(table.rowid().unwrap(), before, "{row}");
        }
    }

    let (mut ta, mut tb) = (database.index(roots["ta"]), database.index(roots["tb"]));
    let mut w = database.index(roots["w"]);
    let count = |sql: &str, key: &Sql| -> (i64, i64) {
        let mut query = connection.prepare_cached(sql).unwrap();
        query
            .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
    };
    for step in 0..300 {
        // Values that are there, and values that are not.
        let mut pick = |tree: &str, column: usize| {
            let rows = &trees[tree];
            let there = rows[rng.index(rows.len())][column].clone();
            if step % 2 == 0 {
                there
            } else {
                value(&mut rng, page_size)
            }
        };
        let key = pick("ta", 0);
        let ranks = if key == Sql::Null {
            count("SELECT 0, count(*) FROM t WHERE a IS NULL OR a = ?1", &key)
        } else {
            count(
                "SELECT sum(a IS NULL OR a < ?1), sum(a IS NULL OR a <= ?1) FROM t",
                &key,
            )
        };
        seeks(&mut ta, &trees["ta"], &binary(&key, false), ranks);
        let key = pick("tb", 0);
        let ranks = if key == Sql::Null {
            count("SELECT count(b), count(*) FROM t WHERE ?1 IS NULL", &key)
        } else {
            count(
                "SELECT count(iif(b > ?1, 1, NULL)), count(iif(b >= ?1, 1, NULL)) FROM t",
                &key,
            )
        };
        seeks(&mut tb, &trees["tb"], &binary(&key, true), ranks);
        // Two columns, to a single row.
        let row = trees["w"][rng.index(trees["w"].len())].clone();
        let ranks = connection
            .query_row(
                "SELECT count(*) FROM w WHERE (k, j) < (?1, ?2)",
                params![row[0], row[1]],
                |row| row.get(0),
            )
            .unwrap();
        let key = [binary(&row[0], false), binary(&row[1], false)].concat();
        seeks(&mut w, &trees["w"], &key, (ranks, ranks + 1));
    }
}

#[test]
fn small_pages() {
    agrees("cursor-512", 512, 0);
    agrees("cursor-1024", 1024, 0);
}

#[test]
fn usual_pages() {
    agrees("cursor-4096", 4096, 0);
    agrees("cursor-reserved", 4096, 28);
}

#[test]
fn large_pages() {
    agrees("cursor-16384", 16384, 0);
    agrees("cursor-65536", 65536, 0);
}

#[test]
fn collations() {
    let path = directory("cursor-collations").join("a.db");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "PRAGMA synchronous = OFF; PRAGMA page_size = 512; BEGIN;
             CREATE TABLE c(x TEXT);
             CREATE INDEX n ON c(x COLLATE NOCASE);
             CREATE INDEX r ON c(x COLLATE RTRIM DESC)",
        )
        .unwrap();
    let mut rng = Rng::new(8);
    let mut text = || -> String {
        let letters = [
            'a', 'A', 'b', 'B', 'z', 'Z', '_', '[', ' ', ' ', 'é', 'É', '\t',
        ];
        (0..rng.index(5))
            .map(|_| letters[rng.index(letters.len())])
            .collect()
    };
    for _ in 0..800 {
        connection
            .execute("INSERT INTO c VALUES (?)", [text()])
            .unwrap();
    }
    connection.execute_batch("COMMIT").unwrap();
    let database = open(&std::fs::read(&path).unwrap()).unwrap();
    let roots = roots(&database).unwrap();
    for (index, collation, name, descending) in [
        ("n", Collation::NoCase, "NOCASE", false),
        ("r", Collation::RTrim, "RTRIM", true),
    ] {
        let order = if descending { "DESC" } else { "ASC" };
        let all = select(
            &connection,
            &format!("SELECT x, rowid FROM c ORDER BY x COLLATE {name} {order}, rowid"),
        );
        let mut cursor = database.index(roots[index]);
        assert!(
            scan(&mut cursor, true, usize::MAX).unwrap() == all,
            "{name}"
        );
        let less = if descending { ">" } else { "<" };
        let sql = format!(
            "SELECT sum(x {less} ?1 COLLATE {name}), sum(x {less}= ?1 COLLATE {name}) FROM c"
        );
        for _ in 0..400 {
            let key = Sql::Text(text());
            let ranks = connection
                .query_row(&sql, [&key], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            seeks(
                &mut cursor,
                &all,
                &[part(&key, collation, descending)],
                ranks,
            );
        }
    }
}

/// Our comparison of any two values is SQLite's.
#[test]
fn values_compare_as_in_sqlite() {
    let connection = Connection::open_in_memory().unwrap();
    let mut statement = connection
        .prepare("SELECT CASE WHEN ?1 IS ?2 THEN 0 WHEN ?1 IS NULL THEN -1 WHEN ?2 IS NULL THEN 1 WHEN ?1 < ?2 THEN -1 WHEN ?1 > ?2 THEN 1 ELSE 0 END")
        .unwrap();
    let mut rng = Rng::new(1);
    let mut any = || match rng.index(6) {
        // Close to where integers and reals part ways.
        0 | 1 => {
            let near = 1_i64 << (50 + rng.index(13));
            let value = near + i64::try_from(rng.below(5)).unwrap() - 2;
            Sql::Integer(if rng.percent(50) { -value } else { value })
        }
        2 | 3 => {
            let near = (1_u64 << (50 + rng.index(14))) as f64;
            let bits = (near.to_bits() + rng.below(3)) - 1;
            let value = f64::from_bits(bits);
            Sql::Real(if rng.percent(50) { -value } else { value })
        }
        4 => Sql::Real([f64::INFINITY, f64::NEG_INFINITY, 0.5, -0.0][rng.index(4)]),
        _ => value(&mut rng, 20),
    };
    for _ in 0..100_000 {
        let (left, right) = (any(), any());
        let theirs: i64 = statement
            .query_row(params![left, right], |row| row.get(0))
            .unwrap();
        let ours = borrow(&left).compare(&borrow(&right), Collation::Binary);
        assert_eq!(ours, theirs.cmp(&0), "{left:?} {right:?}");
        assert_eq!(ours == Ordering::Equal, theirs == 0);
    }
}

/// Reads every tree both ways.
fn everything(bytes: &[u8]) -> Result<BTreeMap<String, Vec<Row>>> {
    let database = open(bytes)?;
    let mut trees = BTreeMap::new();
    for (tree, root) in roots(&database)? {
        let mut cursor = cursor(&database, &tree, root);
        let rows = scan(&mut cursor, true, columns(&tree))?;
        let mut back = scan(&mut cursor, false, columns(&tree))?;
        back.reverse();
        assert!(rows == back, "{tree} differs backward");
        trees.insert(tree, rows);
    }
    Ok(trees)
}

/// Where SQLite's own check finds nothing wrong, we read what it reads.
#[test]
fn refuses_only_what_sqlite_calls_damaged() {
    let path = directory("cursor-damaged").join("a.db");
    drop(build(&path, 512, 0, 60, false));
    let whole = std::fs::read(&path).unwrap();
    let mut rng = Rng::new(4);
    let (mut fine, mut caught) = (0, 0);
    for _ in 0..4000 {
        let mut bytes = whole.clone();
        let page = rng.index(bytes.len() / 512) * 512;
        let start = if page == 0 { 100 } else { 0 };
        let width = if rng.percent(70) { 40 } else { 512 - start };
        let at = page + start + rng.index(width);
        bytes[at] = bytes[at].wrapping_add(1 + u8::try_from(rng.below(255)).unwrap());
        let found = everything(&bytes);
        let (verdict, connection) = check(&path, &bytes);
        if !verdict {
            caught += usize::from(found.is_err());
            continue;
        }
        fine += 1;
        let found = found.unwrap_or_else(|error| panic!("byte {at}: {error}"));
        for (tree, query) in TREES {
            assert!(
                found[tree] == select(&connection, query),
                "byte {at}: {tree}"
            );
        }
    }
    assert!(fine > 200 && caught > 500, "{fine} fine, {caught} caught");
}

fn check(path: &Path, bytes: &[u8]) -> (bool, Connection) {
    std::fs::write(path, bytes).unwrap();
    let connection = Connection::open(path).unwrap();
    let verdict: rusqlite::Result<String> =
        connection.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0));
    (verdict.as_deref() == Ok("ok"), connection)
}
