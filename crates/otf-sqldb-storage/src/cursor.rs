use std::borrow::Cow;
use std::cmp::Ordering;

use otf_sqldb_format::{
    Cell, Error as FormatError, KeyPart, Kind, Page, PageNumber, Payload, Record, overflow,
};

use crate::cache::PageRef;
use crate::{Error, Result, Source};

/// As in SQLite. A tree of real pages is never this deep: each level has at
/// least twice the pages of the one above.
pub(crate) const DEPTH: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tree {
    Table,
    Index,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Backward,
}

/// A place in a B-tree: on one of its entries, or on none.
///
/// A new cursor is on none. So is one that moved past either end, or failed.
///
/// In a damaged file any page can refer to any other. Two rules make every scan
/// end all the same. A tree has a greatest depth. And as a scan in one direction
/// loads each page once, one that loads more than there are is in a loop.
#[derive(Debug)]
pub struct Cursor<'r, S> {
    source: &'r S,
    root: PageNumber,
    tree: Tree,
    /// From the root to the current entry. Above the last level, `index` is
    /// that of the child gone into, which is the number of cells for the
    /// rightmost. Only in an index can the last level be an interior page.
    path: Vec<Level>,
    direction: Direction,
    /// Pages loaded since the last seek or change of direction.
    loads: u32,
    /// The number of the current row, once it was read.
    row: Option<i64>,
}

/// A [`Cursor`] without its database, so that this can be changed meanwhile. The
/// place is only good in a tree that did not change.
#[derive(Debug)]
pub struct Resting {
    root: PageNumber,
    tree: Tree,
    path: Vec<Level>,
    direction: Direction,
    loads: u32,
    row: Option<i64>,
}

impl Resting {
    /// Puts it back where it was.
    pub fn on<S: Source>(self, source: &S) -> Cursor<'_, S> {
        let Self {
            root,
            tree,
            path,
            direction,
            loads,
            row,
        } = self;
        Cursor {
            source,
            root,
            tree,
            path,
            direction,
            loads,
            row,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Level {
    pub(crate) number: PageNumber,
    pub(crate) bytes: PageRef,
    pub(crate) index: usize,
    /// How many cells the page had when it was loaded, if it is a leaf.
    leaf: Option<usize>,
}

impl Level {
    pub(crate) fn page(&self) -> Result<Page<'_>> {
        Page::parse(self.number, &self.bytes).map_err(|error| Error::Page(self.number.get(), error))
    }

    pub(crate) fn cell(&self) -> Result<Cell<'_>> {
        self.page()?
            .cell(self.index)
            .map_err(|error| Error::Page(self.number.get(), error))
    }

    fn corrupt(&self, what: &'static str) -> Error {
        Error::Page(self.number.get(), FormatError::Corrupt(what))
    }

    /// The page below at `index`, or `None` in a leaf.
    fn child(&self) -> Result<Option<PageNumber>> {
        let page = self.page()?;
        if self.index >= page.len() {
            return Ok(page.right());
        }
        Ok(match self.cell()? {
            Cell::TableInterior { child, .. } | Cell::IndexInterior { child, .. } => Some(child),
            Cell::TableLeaf { .. } | Cell::IndexLeaf { .. } => None,
        })
    }
}

impl<'r, S: Source> Cursor<'r, S> {
    /// A cursor on the table whose tree starts at `root`. Page 1 is that of the
    /// schema.
    pub fn on_table(source: &'r S, root: PageNumber) -> Self {
        Self::new(source, root, Tree::Table)
    }

    /// A cursor on the index, or the `WITHOUT ROWID` table, at `root`.
    pub fn on_index(source: &'r S, root: PageNumber) -> Self {
        Self::new(source, root, Tree::Index)
    }

    fn new(source: &'r S, root: PageNumber, tree: Tree) -> Self {
        Self {
            source,
            root,
            tree,
            path: Vec::new(),
            direction: Direction::Forward,
            loads: 0,
            row: None,
        }
    }

    /// Lets go of the database.
    #[must_use]
    pub fn rest(self) -> Resting {
        let Self {
            root,
            tree,
            path,
            direction,
            loads,
            row,
            ..
        } = self;
        Resting {
            root,
            tree,
            path,
            direction,
            loads,
            row,
        }
    }

    /// Whether it is on an entry.
    #[must_use]
    pub fn is_on_entry(&self) -> bool {
        !self.path.is_empty()
    }

    /// Moves to the first entry. Returns whether there is one.
    ///
    /// # Errors
    ///
    /// When a page cannot be read or is damaged, here and in every other move.
    pub fn first(&mut self) -> Result<bool> {
        self.restart(Direction::Forward);
        self.moving(|cursor| cursor.descend(cursor.root))
    }

    /// Moves to the last entry. Returns whether there is one.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first).
    pub fn last(&mut self) -> Result<bool> {
        self.restart(Direction::Backward);
        self.moving(|cursor| cursor.descend(cursor.root))
    }

    /// Moves to the next entry. Returns whether there is one.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first).
    pub fn forward(&mut self) -> Result<bool> {
        self.step(Direction::Forward)
    }

    /// Moves to the entry before. Returns whether there is one.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first).
    pub fn backward(&mut self) -> Result<bool> {
        self.step(Direction::Backward)
    }

    /// Moves to the row with this number, or to the first above it. Returns
    /// whether it is the row itself.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first), and for an index, which has no row numbers.
    pub fn seek_row(&mut self, rowid: i64) -> Result<bool> {
        self.seek(by_row(rowid))
    }

    /// The path to the row with this number, and whether there is one. If not,
    /// to where it belongs in its leaf.
    pub(crate) fn place_row(&mut self, rowid: i64) -> Result<(bool, Vec<Level>)> {
        self.place(by_row(rowid))
    }

    /// The same for the first index entry that is not before the key, and
    /// whether it starts with it.
    pub(crate) fn place_key(&mut self, key: &[KeyPart<'_>]) -> Result<(bool, Vec<Level>)> {
        self.place(|cursor, cell| cursor.compare(cell, key))
    }

    fn place(
        &mut self,
        compare: impl Fn(&Self, Cell<'_>) -> Result<Ordering>,
    ) -> Result<(bool, Vec<Level>)> {
        self.restart(Direction::Forward);
        self.find_leaf(&compare)?;
        let leaf = self.path.clone();
        self.leave_end()?;
        let found = match self.path.last() {
            Some(level) => compare(self, level.cell()?)?.is_eq(),
            None => false,
        };
        let path = std::mem::take(&mut self.path);
        Ok((found, if found { path } else { leaf }))
    }

    /// The path on to the last entry before the one it leads to, if that is
    /// between two pages. If it is in a leaf, the same path.
    pub(crate) fn before(&mut self, path: Vec<Level>) -> Result<Vec<Level>> {
        self.restart(Direction::Backward);
        self.path = path;
        if let Some(child) = self.path.last().map(Level::child).transpose()?.flatten() {
            self.descend(child)?;
        }
        Ok(std::mem::take(&mut self.path))
    }

    /// Moves to the first index entry that is not before the key. Returns
    /// whether it starts with the key.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first), and for a table, which has no keys.
    pub fn seek_key(&mut self, key: &[KeyPart<'_>]) -> Result<bool> {
        self.seek(|cursor, cell| cursor.compare(cell, key))
    }

    /// Moves to the first index entry after all those that start with the key.
    /// Returns whether there is one.
    ///
    /// # Errors
    ///
    /// As [`seek_key`](Self::seek_key).
    pub fn seek_after(&mut self, key: &[KeyPart<'_>]) -> Result<bool> {
        self.seek(|cursor, cell| Ok(cursor.compare(cell, key)?.then(Ordering::Less)))?;
        Ok(self.is_on_entry())
    }

    /// The number of the current row. `None` on no entry, and in an index.
    ///
    /// # Errors
    ///
    /// When the page is damaged.
    pub fn rowid(&self) -> Result<Option<i64>> {
        if self.row.is_some() {
            return Ok(self.row);
        }
        let Some(level) = self.path.last() else {
            return Ok(None);
        };
        Ok(match level.cell()? {
            Cell::TableLeaf { rowid, .. } | Cell::TableInterior { rowid, .. } => Some(rowid),
            Cell::IndexLeaf { .. } | Cell::IndexInterior { .. } => None,
        })
    }

    /// The size of the current record in bytes, so that a limit can be applied
    /// before [`record`](Self::record) reads it. 0 on no entry.
    ///
    /// # Errors
    ///
    /// When the page is damaged.
    pub fn record_size(&self) -> Result<u32> {
        let Some(level) = self.path.last() else {
            return Ok(0);
        };
        Ok(payload(level.cell()?).map_or(0, |payload| payload.size))
    }

    /// The bytes of the current record. `None` on no entry.
    ///
    /// # Errors
    ///
    /// When a page is damaged or cannot be read.
    pub fn record(&self) -> Result<Option<Cow<'_, [u8]>>> {
        let Some(level) = self.path.last() else {
            return Ok(None);
        };
        payload(level.cell()?)
            .map(|payload| self.whole(level.number, payload))
            .transpose()
    }

    /// Puts the bytes of the current record in place of what is in `into`, and gives
    /// their number. If that is above `most` it does not read them. `None` on no entry.
    ///
    /// # Errors
    ///
    /// As [`record`](Self::record).
    pub fn read_record(&self, into: &mut Vec<u8>, most: usize) -> Result<Option<u32>> {
        into.clear();
        let Some(level) = self.path.last() else {
            return Ok(None);
        };
        let Some(payload) = payload(level.cell()?) else {
            return Ok(None);
        };
        if payload.size as usize <= most {
            into.extend_from_slice(&self.whole(level.number, payload)?);
        }
        Ok(Some(payload.size))
    }

    /// Moves forward past all entries of the current page that follow each other, and
    /// says how many these are. 0 on no entry.
    ///
    /// # Errors
    ///
    /// As [`first`](Self::first).
    pub fn pass_page(&mut self) -> Result<u64> {
        let Some(level) = self.path.last() else {
            return Ok(0);
        };
        let leaf = level.leaf.map(|count| count.saturating_sub(level.index));
        self.row = None;
        self.moving(|cursor| match leaf {
            Some(_) => cursor.climb(),
            None => cursor.advance(),
        })?;
        Ok(leaf.map_or(1, |count| count as u64))
    }

    fn restart(&mut self, direction: Direction) {
        self.row = None;
        self.path.clear();
        self.direction = direction;
        self.loads = 0;
    }

    /// Does a move. If it fails the cursor is on no entry.
    fn moving(&mut self, go: impl FnOnce(&mut Self) -> Result<()>) -> Result<bool> {
        let result = go(self);
        if result.is_err() {
            self.path.clear();
        }
        result.map(|()| self.is_on_entry())
    }

    /// Loads a page below the current ones and checks it in full.
    fn enter(&mut self, number: PageNumber) -> Result<()> {
        let corrupt = |what| Error::Page(number.get(), FormatError::Corrupt(what));
        if self.path.len() >= DEPTH {
            return Err(corrupt("a tree that is too deep"));
        }
        if self.loads >= self.source.pages() {
            return Err(corrupt("a tree that uses a page twice"));
        }
        self.loads = self.loads.saturating_add(1);
        let mut level = Level {
            number,
            bytes: self.source.page(number)?,
            index: 0,
            leaf: None,
        };
        let page = level.page()?;
        level
            .bytes
            .check_once(|| page.check().map(drop))
            .map_err(|error| Error::Page(number.get(), error))?;
        let tree = match page.kind() {
            Kind::TableInterior | Kind::TableLeaf => Tree::Table,
            Kind::IndexInterior | Kind::IndexLeaf => Tree::Index,
        };
        if tree != self.tree {
            return Err(corrupt("a page of another kind of tree"));
        }
        // The root of an empty tree has no entry. Page 1 has less room than
        // others, so as a root it can be left with a single child.
        let may_be_empty = self.path.is_empty() && (page.right().is_none() || number.get() == 1);
        if page.is_empty() && !may_be_empty {
            return Err(corrupt("a page without entries inside a tree"));
        }
        level.leaf = page.right().is_none().then(|| page.len());
        self.path.push(level);
        Ok(())
    }

    /// Goes from a page to the nearest entry below it in the direction of the
    /// scan: its first or its last.
    fn descend(&mut self, from: PageNumber) -> Result<()> {
        let mut next = Some(from);
        while let Some(number) = next {
            self.enter(number)?;
            let backward = self.direction == Direction::Backward;
            let Some(level) = self.path.last_mut() else {
                break;
            };
            let page = level.page()?;
            let (count, leaf) = (page.len(), page.right().is_none());
            if leaf && count == 0 {
                self.path.clear();
                break;
            }
            if backward {
                level.index = if leaf { count.saturating_sub(1) } else { count };
            }
            next = level.child()?;
        }
        Ok(())
    }

    fn step(&mut self, direction: Direction) -> Result<bool> {
        if self.direction != direction {
            self.direction = direction;
            self.loads = 0;
        }
        let before = self.rowid()?;
        self.row = None;
        let found = self.moving(|cursor| cursor.advance())?;
        if self.tree == Tree::Index {
            return Ok(found);
        }
        self.row = self.rowid()?;
        // Binary searches rely on the order, so a file that breaks it would
        // give different answers to the same question.
        if let (true, Some(before), Some(after)) = (found, before, self.row) {
            let ordered = match direction {
                Direction::Forward => before < after,
                Direction::Backward => before > after,
            };
            if !ordered {
                let error = self
                    .path
                    .last()
                    .map(|level| level.corrupt("rows out of order"));
                self.path.clear();
                self.row = None;
                return error.map_or(Ok(false), Err);
            }
        }
        Ok(found)
    }

    /// Moves by one entry in the current direction.
    fn advance(&mut self) -> Result<()> {
        let Some(level) = self.path.last_mut() else {
            return Ok(());
        };
        let Some(count) = level.leaf else {
            // On an entry between two children: the nearest is below.
            if self.direction == Direction::Forward {
                level.index = level.index.saturating_add(1);
            }
            return match level.child()? {
                Some(child) => self.descend(child),
                None => Ok(()),
            };
        };
        match self.direction {
            Direction::Forward => {
                level.index = level.index.saturating_add(1);
                if level.index < count {
                    return Ok(());
                }
            }
            Direction::Backward => {
                if let Some(index) = level.index.checked_sub(1) {
                    level.index = index;
                    return Ok(());
                }
            }
        }
        self.climb()
    }

    /// Leaves a page that has no more entries in the current direction, for the
    /// nearest one elsewhere. On none, if there is no other.
    fn climb(&mut self) -> Result<()> {
        self.path.pop();
        while let Some(level) = self.path.last_mut() {
            let count = level.page()?.len();
            let index = match self.direction {
                Direction::Forward if level.index < count => Some(level.index),
                Direction::Forward => None,
                Direction::Backward => level.index.checked_sub(1),
            };
            let Some(index) = index else {
                self.path.pop();
                continue;
            };
            level.index = index;
            if self.tree == Tree::Index {
                return Ok(());
            }
            // In a table this cell only separates two children.
            if self.direction == Direction::Forward {
                level.index = index.saturating_add(1);
            }
            return match level.child()? {
                Some(child) => self.descend(child),
                None => Err(level.corrupt("a page without a child")),
            };
        }
        Ok(())
    }

    /// Moves to the first entry that `compare` does not call less than what is
    /// looked for. Returns whether it calls that one equal.
    fn seek(&mut self, compare: impl Fn(&Self, Cell<'_>) -> Result<Ordering>) -> Result<bool> {
        self.restart(Direction::Forward);
        self.moving(|cursor| {
            cursor.find_leaf(&compare)?;
            cursor.leave_end()
        })?;
        match self.path.last() {
            Some(level) => {
                let order = level.cell().and_then(|cell| compare(self, cell));
                if order.is_err() {
                    self.path.clear();
                }
                order.map(Ordering::is_eq)
            }
            None => Ok(false),
        }
    }

    /// Goes down to the leaf where what is looked for belongs, and to the first
    /// entry there that is not less, or past the last.
    fn find_leaf(&mut self, compare: &impl Fn(&Self, Cell<'_>) -> Result<Ordering>) -> Result<()> {
        let mut next = Some(self.root);
        while let Some(number) = next {
            self.enter(number)?;
            let index = self.search(compare)?;
            let Some(level) = self.path.last_mut() else {
                break;
            };
            level.index = index;
            next = level.child()?;
        }
        Ok(())
    }

    /// From past the last entry of a leaf, moves on to the next one. Everything
    /// in the leaf can be less than what is looked for, but not that.
    fn leave_end(&mut self) -> Result<()> {
        match self.path.last() {
            Some(level) if level.index >= level.page()?.len() => self.climb(),
            _ => Ok(()),
        }
    }

    /// In the last page of the path, the first cell not less than what is
    /// looked for, or their number.
    fn search(&self, compare: &impl Fn(&Self, Cell<'_>) -> Result<Ordering>) -> Result<usize> {
        let Some(level) = self.path.last() else {
            return Ok(0);
        };
        let page = level.page()?;
        let (mut low, mut high) = (0, page.len());
        while low < high {
            let middle = low.midpoint(high);
            let cell = page
                .cell(middle)
                .map_err(|error| Error::Page(level.number.get(), error))?;
            if compare(self, cell)?.is_lt() {
                low = middle.saturating_add(1);
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    fn compare(&self, cell: Cell<'_>, key: &[KeyPart<'_>]) -> Result<Ordering> {
        let (Cell::IndexLeaf { payload } | Cell::IndexInterior { payload, .. }) = cell else {
            return Err(Error::Unsupported("keys in a table"));
        };
        let number = self.path.last().map_or(self.root, |level| level.number);
        let bytes = self.whole(number, payload)?;
        Record::parse(&bytes)
            .and_then(|record| record.compare(key))
            .map_err(|error| Error::Page(number.get(), error))
    }

    /// Joins a payload with its overflow pages. `number` is its cell's page.
    fn whole<'a>(&self, number: PageNumber, payload: Payload<'a>) -> Result<Cow<'a, [u8]>> {
        let Some(first) = payload.overflow else {
            return Ok(Cow::Borrowed(payload.local));
        };
        let corrupt =
            |number: PageNumber, what| Error::Page(number.get(), FormatError::Corrupt(what));
        let database =
            u64::from(self.source.pages()).saturating_mul(u64::from(self.source.usable()));
        let size = usize::try_from(payload.size)
            .ok()
            .filter(|_| u64::from(payload.size) <= database)
            .ok_or_else(|| corrupt(number, "a record larger than the database"))?;
        // Each page adds to it, so a chain in a loop ends too.
        let mut bytes = Vec::with_capacity(size);
        bytes.extend_from_slice(payload.local);
        let (mut at, mut next) = (number, Some(first));
        while let Some(number) = next {
            let left = size.saturating_sub(bytes.len());
            if left == 0 {
                return Err(corrupt(at, "an overflow chain that is too long"));
            }
            let page = self.source.page(number)?;
            let (after, part) =
                overflow(&page).map_err(|error| Error::Page(number.get(), error))?;
            bytes.extend_from_slice(part.get(..left).unwrap_or(part));
            (at, next) = (number, after);
        }
        if bytes.len() < size {
            return Err(corrupt(at, "an overflow chain that is too short"));
        }
        Ok(Cow::Owned(bytes))
    }
}

pub(crate) fn payload(cell: Cell<'_>) -> Option<Payload<'_>> {
    match cell {
        Cell::TableLeaf { payload, .. }
        | Cell::IndexLeaf { payload }
        | Cell::IndexInterior { payload, .. } => Some(payload),
        Cell::TableInterior { .. } => None,
    }
}

/// Compares the rows of a table with a row number.
fn by_row<C>(rowid: i64) -> impl Fn(&C, Cell<'_>) -> Result<Ordering> {
    move |_, cell| match cell {
        Cell::TableInterior { rowid: found, .. } | Cell::TableLeaf { rowid: found, .. } => {
            Ok(found.cmp(&rowid))
        }
        Cell::IndexInterior { .. } | Cell::IndexLeaf { .. } => {
            Err(Error::Unsupported("row numbers in an index"))
        }
    }
}
