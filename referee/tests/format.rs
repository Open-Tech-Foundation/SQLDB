//! Reads files that SQLite wrote with `otf-sqldb-format` alone, and compares
//! every row, index entry and page with what SQLite says.

use std::collections::{BTreeMap, BTreeSet};

use otf_sqldb_format::{
    Cell, Header, Page, PageNumber, Payload, Record, Trunk, WalHeader, overflow,
};
use otf_sqldb_sim::Rng;
use rusqlite::{Connection, types::Value as Sql};

mod common;
use common::{Row, TREES, build, columns, directory, select, sql};

/// The pages of a database, with those of its WAL in place.
struct Pages {
    header: Header,
    pages: BTreeMap<u32, Vec<u8>>,
    seen: BTreeSet<u32>,
    /// How many values to read from each record.
    columns: usize,
}

impl Pages {
    fn read(database: &[u8], wal: &[u8]) -> Result<Self, String> {
        let header = Header::parse(database).map_err(|error| error.to_string())?;
        let size = header.page_size as usize;
        let mut pages: BTreeMap<u32, Vec<u8>> = (1..)
            .zip(database.chunks(size).map(<[u8]>::to_vec))
            .collect();
        if let Some(start) = WalHeader::parse(wal).unwrap() {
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
            columns: columns("schema"),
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
            .take(self.columns)
            .map(|value| value.map(sql).map_err(|error| error.to_string()))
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

/// Reads every tree and accounts for every page.
fn read(database: &[u8], wal: &[u8]) -> Result<BTreeMap<String, Vec<Row>>, String> {
    let mut pages = Pages::read(database, wal)?;
    let mut trees = BTreeMap::new();
    for row in pages.tree(PageNumber::MIN)? {
        let [_, _, Sql::Text(name), _, Sql::Integer(root), _] = &row[..] else {
            return Err("an odd schema row".into());
        };
        let root = u32::try_from(*root).ok().and_then(PageNumber::new);
        pages.columns = columns(name);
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
    for (tree, query) in TREES {
        let expected = select(&connection, query);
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
        for (tree, query) in TREES {
            assert!(
                found[tree] == select(&connection, query),
                "byte {at} + {change}: {tree}"
            );
        }
    }
    assert!(fine > 200 && caught > 500, "{fine} fine, {caught} caught");
}
