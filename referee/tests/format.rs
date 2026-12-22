//! Reads files that SQLite wrote with `otf-sqldb-format` alone, and compares
//! every row, index entry and page with what SQLite says.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use otf_sqldb_format::{
    Cell, Header, Page, PageNumber, Payload, Record, Trunk, WalHeader, overflow,
};
use otf_sqldb_sim::Rng;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params_from_iter, types::Value as Sql};

type Row = Vec<Sql>;

/// The pages of a database, with those of its WAL in place.
struct Pages {
    header: Header,
    pages: BTreeMap<u32, Vec<u8>>,
    seen: BTreeSet<u32>,
}

impl Pages {
    fn read(database: &[u8], wal: &[u8]) -> Result<Self, String> {
        let header = Header::parse(database).map_err(|error| error.to_string())?;
        let size = header.page_size as usize;
        let mut pages: BTreeMap<u32, Vec<u8>> = (1..)
            .zip(database.chunks(size).map(<[u8]>::to_vec))
            .collect();
        if let Some(start) = WalHeader::parse(wal) {
            assert_eq!(start.page_size, header.page_size);
            let (mut checksum, mut waiting) = (start.checksum, Vec::new());
            for bytes in wal[WalHeader::SIZE..].chunks(size + 24) {
                let Some(frame) = start.frame(checksum, bytes) else {
                    break;
                };
                checksum = frame.checksum;
                waiting.push((frame.page.get(), bytes[24..].to_vec()));
                if let Some(count) = frame.commit {
                    pages.extend(waiting.drain(..));
                    pages.retain(|number, _| *number <= count.get());
                }
            }
        }
        let header = Header::parse(&pages[&1]).map_err(|error| error.to_string())?;
        let seen = BTreeSet::new();
        Ok(Self {
            header,
            pages,
            seen,
        })
    }

    /// The usable bytes of a page not read before.
    fn page(&mut self, number: PageNumber) -> Result<Vec<u8>, String> {
        if !self.seen.insert(number.get()) {
            return Err(format!("page {number} is used twice"));
        }
        let page = self.pages.get(&number.get());
        let page = page.ok_or_else(|| format!("page {number} does not exist"))?;
        let usable = self.header.usable() as usize;
        Ok(page.get(..usable).ok_or("a page cut short")?.to_vec())
    }

    fn record(&mut self, payload: Payload<'_>) -> Result<Row, String> {
        let mut bytes = payload.local.to_vec();
        let mut next = payload.overflow;
        while let Some(number) = next {
            let page = self.page(number)?;
            let (after, part) = overflow(&page).map_err(|error| error.to_string())?;
            let left = payload.size as usize - bytes.len();
            bytes.extend(&part[..left.min(part.len())]);
            next = after;
            if bytes.len() == payload.size as usize && next.is_some() {
                return Err("an overflow chain that is too long".into());
            }
        }
        if bytes.len() != payload.size as usize {
            return Err("an overflow chain that is too short".into());
        }
        let record = Record::parse(&bytes).map_err(|error| error.to_string())?;
        record
            .values()
            .map(|value| {
                use otf_sqldb_format::Value;
                Ok(match value.map_err(|error| error.to_string())? {
                    Value::Null => Sql::Null,
                    Value::Integer(value) => Sql::Integer(value),
                    Value::Real(value) => Sql::Real(value),
                    Value::Text(text) => Sql::Text(String::from_utf8_lossy(text).into_owned()),
                    Value::Blob(bytes) => Sql::Blob(bytes.to_vec()),
                })
            })
            .collect()
    }

    /// Every entry of a tree in its order; a row starts with its number.
    fn tree(&mut self, root: PageNumber) -> Result<Vec<Row>, String> {
        enum Step {
            Visit(PageNumber),
            Row(Row),
        }
        let mut steps = vec![Step::Visit(root)];
        let mut rows = Vec::new();
        while let Some(step) = steps.pop() {
            let number = match step {
                Step::Row(row) => {
                    rows.push(row);
                    continue;
                }
                Step::Visit(number) => number,
            };
            let bytes = self.page(number)?;
            let page = Page::parse(number, &bytes).map_err(|error| error.to_string())?;
            page.check().map_err(|error| error.to_string())?;
            let mut below = Vec::new();
            for index in 0..page.len() {
                match page.cell(index).map_err(|error| error.to_string())? {
                    Cell::TableInterior { child, .. } => below.push(Step::Visit(child)),
                    Cell::TableLeaf { rowid, payload } => {
                        let mut row = vec![Sql::Integer(rowid)];
                        row.extend(self.record(payload)?);
                        rows.push(row);
                    }
                    Cell::IndexInterior { child, payload } => {
                        below.push(Step::Visit(child));
                        below.push(Step::Row(self.record(payload)?));
                    }
                    Cell::IndexLeaf { payload } => rows.push(self.record(payload)?),
                }
            }
            below.extend(page.right().map(Step::Visit));
            steps.extend(below.into_iter().rev());
        }
        Ok(rows)
    }

    /// Marks the pages of the freelist, and counts them.
    fn freelist(&mut self) -> Result<u32, String> {
        let (mut next, mut count) = (PageNumber::new(self.header.first_trunk), 0);
        while let Some(number) = next {
            let bytes = self.page(number)?;
            let trunk = Trunk::parse(&bytes).map_err(|error| error.to_string())?;
            count += 1;
            for leaf in trunk.leaves() {
                self.page(leaf.map_err(|error| error.to_string())?)?;
                count += 1;
            }
            next = trunk.next;
        }
        Ok(count)
    }
}

fn select(connection: &Connection, sql: &str) -> Vec<Row> {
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
    rows.unwrap().collect::<Result<_, _>>().unwrap()
}

/// How SQLite orders each kind of tree: by row number, or by key.
const TREES: [(&str, &str); 4] = [
    ("t", "SELECT rowid, a, b, c FROM t ORDER BY rowid"),
    ("w", "SELECT k, j, v FROM w ORDER BY k, j"),
    ("ta", "SELECT a, rowid FROM t ORDER BY a, rowid"),
    ("tb", "SELECT b, c, rowid FROM t ORDER BY b DESC, c, rowid"),
];

/// Reads every tree and accounts for every page.
fn read(database: &[u8], wal: &[u8]) -> Result<BTreeMap<String, Vec<Row>>, String> {
    let mut pages = Pages::read(database, wal)?;
    let mut trees = BTreeMap::new();
    for row in pages.tree(PageNumber::MIN)? {
        let [_, _, Sql::Text(name), _, Sql::Integer(root), _] = &row[..] else {
            return Err("an odd schema row".into());
        };
        let root = u32::try_from(*root).ok().and_then(PageNumber::new);
        let rows = pages.tree(root.ok_or("no root page")?)?;
        trees.insert(name.clone(), rows);
    }
    if pages.freelist()? != pages.header.free_pages {
        return Err("another number of free pages".into());
    }
    if pages.seen.len() != pages.pages.len() {
        return Err("a page nobody uses".into());
    }
    Ok(trees)
}

fn value(rng: &mut Rng, page_size: usize) -> Sql {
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

fn directory(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// A database with rows of every size and holes from those removed.
fn build(path: &Path, page_size: usize, reserved: u8, rows: usize, wal: bool) -> Connection {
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

fn agrees(name: &str, page_size: usize, reserved: u8, wal: bool) {
    let path = directory(name).join("a.db");
    let rows = if page_size > 4096 { 150 } else { 600 };
    let connection = build(&path, page_size, reserved, rows, wal);
    let database = std::fs::read(&path).unwrap();
    let log = std::fs::read(path.with_extension("db-wal")).unwrap_or_default();
    assert_eq!(!log.is_empty(), wal);
    if reserved > 0 {
        assert_eq!(Header::parse(&database).unwrap().reserved, reserved);
    }
    let found = read(&database, &log).unwrap();
    assert_eq!(found.len(), TREES.len());
    for (tree, sql) in TREES {
        let expected = select(&connection, sql);
        assert!(expected.len() > 50, "{tree}");
        assert!(found[tree] == expected, "{name}: {tree} differs");
    }
}

#[test]
fn reads_every_page_size() {
    for size in [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536] {
        agrees(&format!("size-{size}"), size, 0, false);
    }
}

#[test]
fn reads_pages_with_reserved_bytes() {
    agrees("reserved-512", 512, 32, false);
    agrees("reserved-4096", 4096, 28, false);
    agrees("reserved-1024", 1024, 255, true);
}

#[test]
fn reads_what_is_only_in_the_wal() {
    agrees("wal-512", 512, 0, true);
    agrees("wal-4096", 4096, 0, true);
    agrees("wal-65536", 65536, 0, true);
}

/// Where SQLite's own check finds nothing wrong, neither may ours.
#[test]
fn refuses_only_what_sqlite_calls_damaged() {
    let path = directory("damaged").join("a.db");
    drop(build(&path, 512, 0, 60, false));
    let whole = std::fs::read(&path).unwrap();
    let mut rng = Rng::new(3);
    let (mut fine, mut caught) = (0, 0);
    for _ in 0..4000 {
        let mut bytes = whole.clone();
        // Mostly where the structure is.
        let page = rng.index(bytes.len() / 512) * 512;
        let start = if page == 0 { 100 } else { 0 };
        let width = if rng.percent(70) { 40 } else { 512 - start };
        let at = page + start + rng.index(width);
        let change = 1 + u8::try_from(rng.below(255)).unwrap();
        bytes[at] = bytes[at].wrapping_add(change);
        std::fs::write(&path, &bytes).unwrap();
        let connection = Connection::open(&path).unwrap();
        let sql = "PRAGMA integrity_check(1)";
        let verdict: Result<String, _> = connection.query_row(sql, [], |row| row.get(0));
        let found = read(&bytes, &[]);
        if verdict.as_deref() != Ok("ok") {
            caught += usize::from(found.is_err());
            continue;
        }
        fine += 1;
        let found = found.unwrap_or_else(|error| panic!("byte {at} + {change}: {error}"));
        for (tree, sql) in TREES {
            assert!(
                found[tree] == select(&connection, sql),
                "byte {at} + {change}: {tree}"
            );
        }
    }
    assert!(fine > 200 && caught > 500, "{fine} fine, {caught} caught");
}
