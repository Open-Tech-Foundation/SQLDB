use std::fmt;

use otf_sqldb_format::{
    Cell, Error as FormatError, Header, Kind, Owner, Page, PageNumber, Payload, Record, Trunk,
    Value, lock_byte_page, overflow,
};

use crate::cache::PageRef;
use crate::cursor::{Cursor, DEPTH};
use crate::set::PageSet;
use crate::{Changes, Error, Reader, Result, Source, Storage};

/// Damage that [`Reader::check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The page it is in. Page 1 also stands for the file as a whole.
    pub page: u32,
    /// What is wrong there.
    pub what: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "page {}: {}", self.page, self.what)
    }
}

impl<S: Storage> Reader<S> {
    /// Checks how the file is built: that every page is whole and used exactly
    /// once, that rows are in the order of their numbers, that all leaves of a
    /// tree are at the same depth, and that the freelist and the pointer map
    /// are right. Gives the problems found, `limit` at most.
    ///
    /// It does not look at what the schema's SQL demands: the order of index
    /// entries, that indexes match their tables, or any constraint.
    ///
    /// # Errors
    ///
    /// When the storage fails. Damage is not an error here.
    pub fn check(&self, limit: usize) -> Result<Vec<Problem>> {
        self.check_with(None, limit, &|| false)
    }

    /// The same, or only of the trees with these roots, each with whether it is that of
    /// a table with row numbers. It asks `stop` before each page whether to end early,
    /// and then gives what it has found.
    ///
    /// # Errors
    ///
    /// As [`check`](Self::check).
    pub fn check_with(
        &self,
        only: Option<&[(PageNumber, bool)]>,
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<Problem>> {
        check(self, self.header(), only, limit, stop)
    }
}

impl<S: Storage> Changes<S> {
    /// As [`Reader::check`], of the database as the changes leave it.
    ///
    /// # Errors
    ///
    /// When the storage fails. Damage is not an error here.
    pub fn check(&self, limit: usize) -> Result<Vec<Problem>> {
        self.check_with(None, limit, &|| false)
    }

    /// The same, or only of the trees with these roots, each with whether it is that of
    /// a table with row numbers. It asks `stop` before each page whether to end early,
    /// and then gives what it has found.
    ///
    /// # Errors
    ///
    /// As [`check`](Self::check).
    pub fn check_with(
        &self,
        only: Option<&[(PageNumber, bool)]>,
        limit: usize,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<Problem>> {
        check(self, &self.header(), only, limit, stop)
    }
}

fn check<S: Source>(
    source: &S,
    header: &Header,
    only: Option<&[(PageNumber, bool)]>,
    limit: usize,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Problem>> {
    let mut check = Check {
        source,
        header,
        limit,
        stop,
        problems: Vec::new(),
        used: PageSet::default(),
        map: None,
    };
    if limit > 0 {
        let done = match only {
            Some(roots) => check.trees(roots),
            None => check.run(),
        };
        if let Err(Stop::Storage(error)) = done {
            return Err(error);
        }
    }
    Ok(check.problems)
}

/// Why a check ends early.
enum Stop {
    /// There are as many problems as were asked for, or someone wants it to end.
    Enough,
    Storage(Error),
}

type Step<T = ()> = std::result::Result<T, Stop>;

/// A page of a tree, still to be checked.
struct Visit {
    number: PageNumber,
    /// The pages above it.
    above: usize,
    /// Row numbers must be greater than this one, if any...
    low: Option<i64>,
    /// ...and no greater than this one.
    high: i64,
}

struct Check<'r, S> {
    source: &'r S,
    header: &'r Header,
    limit: usize,
    stop: &'r dyn Fn() -> bool,
    problems: Vec<Problem>,
    used: PageSet,
    /// The page of the pointer map read last.
    map: Option<(PageNumber, PageRef)>,
}

impl<S: Source> Check<'_, S> {
    fn trees(&mut self, roots: &[(PageNumber, bool)]) -> Step {
        for (root, table) in roots {
            if self.take(PageNumber::MIN, *root, Owner::Root)? {
                self.tree(*root, Some(*table))?;
            }
        }
        Ok(())
    }

    fn run(&mut self) -> Step {
        let header = self.header;
        self.tree(PageNumber::MIN, Some(true))?;
        let mut largest = PageNumber::MIN;
        for (root, table) in self.roots()? {
            largest = largest.max(root);
            if self.take(PageNumber::MIN, root, Owner::Root)? {
                self.tree(root, table)?;
            }
        }
        self.freelist()?;
        let what = if header.largest_root == 0 {
            header
                .incremental_vacuum
                .then(|| "incremental_vacuum without auto_vacuum".into())
        } else {
            (header.largest_root != largest.get()).then(|| {
                let claimed = header.largest_root;
                format!("the largest root page is {largest}, but the header says {claimed}")
            })
        };
        if let Some(what) = what {
            self.report(PageNumber::MIN, what)?;
        }
        // What damage hides from us would be reported as unused.
        if self.problems.is_empty() {
            self.unused()?;
        }
        Ok(())
    }

    fn report(&mut self, page: PageNumber, what: impl Into<String>) -> Step {
        self.problems.push(Problem {
            page: page.get(),
            what: what.into(),
        });
        if self.problems.len() >= self.limit {
            return Err(Stop::Enough);
        }
        Ok(())
    }

    /// The value, or `None` after reporting damage.
    fn sound<T>(&mut self, result: Result<T>) -> Step<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(Error::Page(page, error)) => {
                let page = PageNumber::new(page).unwrap_or(PageNumber::MIN);
                match error {
                    FormatError::Corrupt(what) => self.report(page, what)?,
                    other => self.report(page, other.to_string())?,
                }
                Ok(None)
            }
            Err(error) => Err(Stop::Storage(error)),
        }
    }

    /// The same, for what was read from this page.
    fn valid<T>(
        &mut self,
        page: PageNumber,
        result: otf_sqldb_format::Result<T>,
    ) -> Step<Option<T>> {
        self.sound(result.map_err(|error| Error::Page(page.get(), error)))
    }

    fn map_page(&self, number: PageNumber) -> Option<PageNumber> {
        let header = self.header;
        if header.largest_root == 0 {
            return None;
        }
        Owner::map_page(number, header.page_size, header.usable())
    }

    /// Marks a page that `from` refers to as used. `false` if that cannot be,
    /// so that no page is ever looked at twice.
    fn take(&mut self, from: PageNumber, number: PageNumber, owner: Owner) -> Step<bool> {
        if (self.stop)() {
            return Err(Stop::Enough);
        }
        let wrong = if number.get() > self.source.pages() {
            "past the end of the database"
        } else if lock_byte_page(self.header.page_size) == Some(number) {
            "which is kept free for locks"
        } else if self.map_page(number) == Some(number) {
            "which belongs to the pointer map"
        } else if !self.used.add(number) {
            "which is already in use"
        } else {
            self.mapped(number, owner)?;
            return Ok(true);
        };
        self.report(from, format!("refers to page {number}, {wrong}"))?;
        Ok(false)
    }

    /// Checks what the pointer map says of a page.
    fn mapped(&mut self, number: PageNumber, owner: Owner) -> Step {
        let Some(map) = self.map_page(number) else {
            return Ok(());
        };
        let bytes = match &self.map {
            Some((last, bytes)) if *last == map => bytes.clone(),
            _ => {
                let Some(bytes) = self.sound(self.source.page(map))? else {
                    return Ok(());
                };
                self.map = Some((map, bytes.clone()));
                bytes
            }
        };
        let found = Owner::read(map, &bytes, number);
        if found == Ok(owner) {
            return Ok(());
        }
        self.report(map, format!("the pointer map is wrong about page {number}"))
    }

    /// The root of every tree, and whether it must be that of a table, if the
    /// schema tells. Stops at damage, which was reported before.
    fn roots(&mut self) -> Step<Vec<(PageNumber, Option<bool>)>> {
        let source = self.source;
        let mut roots = Vec::new();
        let mut cursor = Cursor::on_table(source, PageNumber::MIN);
        let before = self.problems.len();
        let mut on = cursor.first();
        loop {
            let record = match on {
                Ok(true) => cursor.record(),
                Ok(false) => return Ok(roots),
                Err(error) => Err(error),
            };
            let record = match record {
                Ok(Some(record)) => record,
                Ok(None) => return Ok(roots),
                Err(Error::Page(..)) if before > 0 => return Ok(roots),
                Err(error) => {
                    self.sound::<()>(Err(error))?;
                    return Ok(roots);
                }
            };
            match self.valid(PageNumber::MIN, root(&record))? {
                Some(Some(root)) => roots.push(root),
                Some(None) => {}
                None => return Ok(roots),
            }
            on = cursor.forward();
        }
    }

    /// Checks the tree at `root`, which is in use already.
    fn tree(&mut self, root: PageNumber, table: Option<bool>) -> Step {
        self.used.add(root);
        let mut table = table;
        // How many pages are above each leaf.
        let mut leaves = None;
        let mut visits = vec![Visit {
            number: root,
            above: 0,
            low: None,
            high: i64::MAX,
        }];
        while let Some(visit) = visits.pop() {
            let number = visit.number;
            if visit.above >= DEPTH {
                self.report(number, "a tree that is too deep")?;
                continue;
            }
            let Some(bytes) = self.sound(self.source.page(number))? else {
                continue;
            };
            let Some(page) = self.valid(number, Page::parse(number, &bytes))? else {
                continue;
            };
            let kind = page.kind();
            let of_table = matches!(kind, Kind::TableLeaf | Kind::TableInterior);
            if *table.get_or_insert(of_table) != of_table {
                self.report(number, "a page of the other kind of tree")?;
                continue;
            }
            if page.right().is_none() && *leaves.get_or_insert(visit.above) != visit.above {
                self.report(number, "a leaf at another depth than the others")?;
            }
            // As a root, page 1 can be left with a single child.
            let may_be_empty = visit.above == 0 && (page.right().is_none() || number.get() == 1);
            if page.is_empty() && !may_be_empty {
                self.report(number, "an empty page inside a tree")?;
            }
            // Nothing in it can be relied on if this fails.
            let Some(stray) = self.valid(number, page.check())? else {
                continue;
            };
            if stray != page.fragments() {
                let claimed = page.fragments();
                let what = format!("{stray} bytes are in no cell, but it says {claimed}");
                self.report(number, what)?;
            }
            self.cells(&visit, page, &mut visits)?;
        }
        Ok(())
    }

    /// Checks the entries of a page, and adds the pages below to `visits`.
    fn cells(&mut self, visit: &Visit, page: Page<'_>, visits: &mut Vec<Visit>) -> Step {
        let number = visit.number;
        let above = visit.above.saturating_add(1);
        let mut low = visit.low;
        for index in 0..page.len() {
            let Some(cell) = self.valid(number, page.cell(index))? else {
                continue;
            };
            let (child, rowid, payload) = match cell {
                Cell::TableInterior { child, rowid } => (Some(child), Some(rowid), None),
                Cell::TableLeaf { rowid, payload } => (None, Some(rowid), Some(payload)),
                Cell::IndexInterior { child, payload } => (Some(child), None, Some(payload)),
                Cell::IndexLeaf { payload } => (None, None, Some(payload)),
            };
            let mut high = visit.high;
            let before = low;
            if let Some(rowid) = rowid {
                // Something must be left for the rightmost child.
                let most = child.is_none() || rowid < visit.high;
                if low.is_some_and(|low| rowid <= low) || rowid > visit.high || !most {
                    self.report(number, format!("row number {rowid} is out of order"))?;
                }
                low = Some(rowid);
                high = rowid;
            }
            if let Some(payload) = payload {
                self.payload(number, payload)?;
            }
            if let Some(child) = child
                && self.take(number, child, Owner::Tree(number))?
            {
                visits.push(Visit {
                    number: child,
                    above,
                    low: before,
                    high,
                });
            }
        }
        if let Some(right) = page.right()
            && self.take(number, right, Owner::Tree(number))?
        {
            visits.push(Visit {
                number: right,
                above,
                low,
                high: visit.high,
            });
        }
        Ok(())
    }

    /// Checks the start of a record, and that its overflow chain has exactly
    /// the pages it needs.
    fn payload(&mut self, page: PageNumber, payload: Payload<'_>) -> Step {
        // The size of its header, which counts itself. SQLite does not take a
        // record without values for sound.
        if payload.local.first().is_some_and(|size| *size < 2) {
            self.report(page, "a record without values")?;
        }
        let mut left = usize::try_from(payload.size)
            .unwrap_or(usize::MAX)
            .saturating_sub(payload.local.len());
        let (mut from, mut owner) = (page, Owner::Cell(page));
        let mut next = payload.overflow;
        while let Some(number) = next {
            if left == 0 {
                return self.report(from, "an overflow chain longer than its record");
            }
            if !self.take(from, number, owner)? {
                return Ok(());
            }
            let Some(bytes) = self.sound(self.source.page(number))? else {
                return Ok(());
            };
            let Some((after, content)) = self.valid(number, overflow(&bytes))? else {
                return Ok(());
            };
            left = left.saturating_sub(content.len());
            (from, owner, next) = (number, Owner::Overflow(number), after);
        }
        if left > 0 {
            self.report(from, "an overflow chain shorter than its record")?;
        }
        Ok(())
    }

    fn freelist(&mut self) -> Step {
        let header = self.header;
        let mut from = PageNumber::MIN;
        let mut next = PageNumber::new(header.first_trunk);
        let mut count = 0_u32;
        while let Some(number) = next {
            if !self.take(from, number, Owner::Free)? {
                return Ok(());
            }
            let Some(bytes) = self.sound(self.source.page(number))? else {
                return Ok(());
            };
            let Some(trunk) = self.valid(number, Trunk::parse(&bytes))? else {
                return Ok(());
            };
            count = count.saturating_add(1);
            for leaf in trunk.leaves() {
                if let Some(leaf) = self.valid(number, leaf)? {
                    // What a free page holds does not matter.
                    self.take(number, leaf, Owner::Free)?;
                }
                count = count.saturating_add(1);
            }
            (from, next) = (number, trunk.next);
        }
        if count != header.free_pages {
            let claimed = header.free_pages;
            let what = format!("{count} pages are free, but the header says {claimed}");
            self.report(PageNumber::MIN, what)?;
        }
        Ok(())
    }

    fn unused(&mut self) -> Step {
        let lock = lock_byte_page(self.header.page_size);
        for number in (1..=self.source.pages()).filter_map(PageNumber::new) {
            if !self.used.has(number)
                && lock != Some(number)
                && self.map_page(number) != Some(number)
            {
                self.report(number, "is not used by anything")?;
            }
        }
        Ok(())
    }
}

/// The root page that a row of the schema names, if any, and whether it must be
/// that of a table.
fn root(record: &[u8]) -> otf_sqldb_format::Result<Option<(PageNumber, Option<bool>)>> {
    let bad = FormatError::Corrupt("a row of the schema without a root page");
    let mut values = Record::parse(record)?.values();
    let kind = values.next().ok_or(bad)??;
    // A table WITHOUT ROWID has the tree of an index.
    let table = match kind {
        Value::Text(b"view" | b"trigger") => return Ok(None),
        Value::Text(b"index") => Some(false),
        _ => None,
    };
    match values.nth(2).ok_or(bad)?? {
        // A virtual table.
        Value::Null | Value::Integer(0) => Ok(None),
        Value::Integer(root) => {
            let root = u32::try_from(root).ok().and_then(PageNumber::new);
            Ok(Some((root.ok_or(bad)?, table)))
        }
        _ => Err(bad),
    }
}
