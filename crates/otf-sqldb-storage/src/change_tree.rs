//! Changing B-trees, their overflow chains and the freelist.
//!
//! A change to one entry of a leaf is made in place where it can be. Otherwise
//! the page is written anew as a whole. If its cells need more or much less than
//! a page, they are shared out again with those of up to two neighbours. That
//! changes the page above, which is treated the same way.

use std::ops::Range;

use otf_sqldb_format::{
    Error as FormatError, Header, Item, KeyPart, Kind, Page, PageNumber, Trunk, edit_page, local,
    overflow, write_page,
};

use crate::cache::PageRef;
use crate::cursor::{Level, payload};
use crate::log::to_u64;
use crate::set::PageSet;
use crate::{Changes, Error, Result, Source, Storage};

/// The largest row or index entry the format allows.
const MAX_RECORD: usize = 0x7fff_ffff;

fn corrupt(number: PageNumber, what: &'static str) -> Error {
    Error::Page(number.get(), FormatError::Corrupt(what))
}

/// What a page holds, or is to hold. It may be more than fits.
#[derive(Debug)]
struct Node<'a> {
    kind: Kind,
    items: Vec<Item<'a>>,
    right: Option<PageNumber>,
}

impl<'a> Node<'a> {
    fn read(number: PageNumber, bytes: &'a PageRef) -> Result<Self> {
        let wrong = |error| Error::Page(number.get(), error);
        let page = Page::parse(number, bytes).map_err(wrong)?;
        let items = (0..page.len()).map(|index| page.item(index));
        Ok(Self {
            kind: page.kind(),
            items: items
                .collect::<otf_sqldb_format::Result<_>>()
                .map_err(wrong)?,
            right: page.right(),
        })
    }

    fn space(&self) -> usize {
        let spaces = self.items.iter().map(Item::space);
        spaces.fold(0, usize::saturating_add)
    }

    fn child(&self, index: usize) -> Option<PageNumber> {
        self.items.get(index).map_or(self.right, |item| item.child)
    }
}

/// Why a tree changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// An entry was added.
    Added,
    /// An entry was added after all others. More are likely to follow, so the
    /// pages before it are left full.
    Appended,
    /// An entry was removed, or replaced by one of another size.
    Other,
}

/// Shares out cells that take `spaces` over pages with this much room. If
/// `divided`, the cell between two pages goes to the page above. If `even`, the
/// pages are filled about evenly, and otherwise from the first.
///
/// `None` when it cannot be done, which cells of a sound page never cause.
fn share_out(
    spaces: &[usize],
    room: usize,
    divided: bool,
    even: bool,
) -> Option<Vec<Range<usize>>> {
    let between = usize::from(divided);
    let mut parts: Vec<Range<usize>> = Vec::new();
    let (mut start, mut at, mut used) = (0_usize, 0_usize, 0_usize);
    while let Some(space) = spaces.get(at) {
        let more = used.checked_add(*space)?;
        if more <= room {
            (at, used) = (at.checked_add(1)?, more);
            continue;
        }
        if at == start {
            return None;
        }
        parts.push(start..at);
        at = at.checked_add(between)?;
        (start, used) = (at, 0);
    }
    parts.push(start..at);

    let sum =
        |part: &Range<usize>| -> Option<usize> { Some(spaces.get(part.clone())?.iter().sum()) };
    for index in (1..parts.len()).rev() {
        let [left, right] = parts.get_mut(index.checked_sub(1)?..=index)? else {
            return None;
        };
        let (mut before, mut after) = (sum(left)?, sum(right)?);
        loop {
            let last = left.end.checked_sub(1)?;
            let first = right.start.checked_sub(1)?;
            before = before.checked_sub(*spaces.get(last)?)?;
            after = after.checked_add(*spaces.get(first)?)?;
            let better = even && after <= before;
            if !(better || right.start >= right.end) {
                break;
            }
            if after > room || last <= left.start {
                return None;
            }
            (left.end, right.start) = (last, first);
        }
    }
    Some(parts)
}

/// As in SQLite: with less than a third in use, sharing out is worth it.
fn is_sparse(space: usize, usable: usize) -> bool {
    space.saturating_mul(3) < usable
}

impl<S: Storage> Changes<S> {
    /// Does something that would leave a tree half changed if it failed. If it
    /// does, nothing more can be done but to go back to a savepoint, or to drop
    /// the transaction.
    fn whole<T>(&mut self, act: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.sound()?;
        self.broken = true;
        let done = act(self)?;
        self.spill_if_large()?;
        self.broken = false;
        Ok(done)
    }

    pub(crate) fn sound(&self) -> Result<()> {
        if self.broken || self.lost {
            Err(Error::Broken)
        } else {
            Ok(())
        }
    }

    fn size(&self) -> usize {
        usize::try_from(self.usable()).unwrap_or(usize::MAX)
    }

    /// Adds a row to a table, or replaces the one with this number. Returns
    /// whether there was one.
    ///
    /// # Errors
    ///
    /// When a page is damaged or cannot be read, or the record or the database
    /// would be too large. If the change was then half done, all that follow
    /// fail with [`Error::Broken`].
    pub fn put_row(&mut self, root: PageNumber, rowid: i64, record: &[u8]) -> Result<bool> {
        self.sound()?;
        let (found, path) = self.table(root).place_row(rowid)?;
        self.put(path, found, Some(rowid), record)?;
        Ok(found)
    }

    /// Adds an entry to an index or a `WITHOUT ROWID` table, before the first
    /// that is not less than the key, or replaces that if it starts with the
    /// key. Returns whether it did. The record must start with the key too.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn put_entry(
        &mut self,
        root: PageNumber,
        key: &[KeyPart<'_>],
        record: &[u8],
    ) -> Result<bool> {
        self.sound()?;
        let (found, path) = self.index(root).place_key(key)?;
        self.put(path, found, None, record)?;
        Ok(found)
    }

    /// Removes a row from a table. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn remove_row(&mut self, root: PageNumber, rowid: i64) -> Result<bool> {
        self.sound()?;
        let (found, path) = self.table(root).place_row(rowid)?;
        if found {
            self.remove(path, None)?;
        }
        Ok(found)
    }

    /// Removes the first entry that starts with the key. Returns whether there
    /// was one.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn remove_entry(&mut self, root: PageNumber, key: &[KeyPart<'_>]) -> Result<bool> {
        self.sound()?;
        let mut cursor = self.index(root);
        let (found, path) = cursor.place_key(key)?;
        if !found {
            return Ok(false);
        }
        let place = path.len().saturating_sub(1);
        // An entry between two pages is replaced by the one before it, which is
        // always in a leaf.
        let longer = cursor.before(path)?;
        let between = (longer.len() > place.saturating_add(1)).then_some(place);
        self.remove(longer, between)?;
        Ok(true)
    }

    /// Makes an empty table, and returns its root.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn create_table(&mut self) -> Result<PageNumber> {
        self.create(Kind::TableLeaf)
    }

    /// Makes an empty index or `WITHOUT ROWID` table, and returns its root.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn create_index(&mut self) -> Result<PageNumber> {
        self.create(Kind::IndexLeaf)
    }

    fn create(&mut self, kind: Kind) -> Result<PageNumber> {
        self.whole(|changes| {
            let root = changes.allocate()?;
            changes.write(root, kind, &[], None)?;
            Ok(root)
        })
    }

    /// Removes everything in a table or index, which stays. Returns how many rows
    /// or entries that were.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn clear(&mut self, root: PageNumber) -> Result<u64> {
        self.sound()?;
        let (kind, pages, count) = self.tree_pages(root)?;
        self.whole(|changes| {
            for page in pages.iter().filter(|page| *page != root) {
                changes.free(page)?;
            }
            changes.write(root, kind, &[], None)
        })?;
        Ok(count)
    }

    /// Removes a table or index with everything in it.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row), and for page 1, the schema.
    pub fn drop_tree(&mut self, root: PageNumber) -> Result<()> {
        self.sound()?;
        if root == PageNumber::MIN {
            return Err(corrupt(root, "the schema cannot be removed"));
        }
        let (_, pages, _) = self.tree_pages(root)?;
        self.whole(|changes| pages.iter().try_for_each(|page| changes.free(page)))
    }

    /// Records in the header that the schema changed, so that every connection reads
    /// it again. To be called once for each statement that changes it.
    ///
    /// # Errors
    ///
    /// As [`put_row`](Self::put_row).
    pub fn schema_changed(&mut self) -> Result<()> {
        self.sound()?;
        Header::schema_changed(self.change(PageNumber::MIN)?).map_err(|error| Error::Page(1, error))
    }

    /// Records in the header what this transaction did to the database as a
    /// whole. To be called once, before the changed pages are written. Does
    /// nothing if there are none.
    ///
    /// # Errors
    ///
    /// When an earlier change was left half done, or page 1 cannot be read.
    pub fn seal(&mut self) -> Result<()> {
        self.sound()?;
        if self.is_unchanged() {
            return Ok(());
        }
        let (pages, free) = (self.pages(), self.free_pages);
        let trunk = self.first_trunk.map_or(0, PageNumber::get);
        Header::update(self.change(PageNumber::MIN)?, pages, trunk, free)
            .map_err(|error| Error::Page(1, error))
    }

    fn put(
        &mut self,
        mut path: Vec<Level>,
        found: bool,
        rowid: Option<i64>,
        record: &[u8],
    ) -> Result<()> {
        let size = u32::try_from(record.len())
            .ok()
            .filter(|_| record.len() <= MAX_RECORD)
            .ok_or(Error::TooLarge)?;
        let Some(level) = path.last() else {
            return Ok(());
        };
        let kind = level.page()?.kind();
        let old = if found {
            self.chain(level)?
        } else {
            Vec::new()
        };
        let at_end = |level: &Level| Ok::<_, Error>(level.index >= level.page()?.len());
        let mut change = Change::Other;
        if !found {
            change = Change::Appended;
            for level in &path {
                if !at_end(level)? {
                    change = Change::Added;
                }
            }
        }
        self.whole(|changes| {
            for page in old {
                changes.free(page)?;
            }
            let mut item = changes.entry(kind, rowid, size, record)?;
            if changes.edit_leaf(&mut path, found, Some(&item), change)? {
                return Ok(());
            }
            let Some((level, above)) = path.split_last() else {
                return Ok(());
            };
            let mut node = Node::read(level.number, &level.bytes)?;
            if !found {
                node.items.insert(level.index.min(node.items.len()), item);
            } else if let Some(place) = node.items.get_mut(level.index) {
                item.child = place.child;
                *place = item;
            }
            let mut nodes: Vec<_> = above.iter().map(|_| None).collect();
            nodes.push(Some(node));
            changes.settle(&path, nodes, change)
        })
    }

    /// Changes the leaf at the end of a path in place: takes the entry out if
    /// `replace`, and puts the item there. Returns `false`, and has done nothing,
    /// if that cannot be done or the pages should be shared out again.
    fn edit_leaf(
        &mut self,
        path: &mut Vec<Level>,
        replace: bool,
        item: Option<&Item<'_>>,
        change: Change,
    ) -> Result<bool> {
        let below_root = path.len() > 1;
        let Some(level) = path.last() else {
            return Ok(false);
        };
        let wrong = |error| Error::Page(level.number.get(), error);
        let page = level.page()?;
        if page.kind().is_interior() || !page.can_edit(level.index, replace, item).map_err(wrong)? {
            return Ok(false);
        }
        if below_root && change == Change::Other {
            let room = page.kind().room(level.number, self.size());
            let old = if replace {
                page.space(level.index).map_err(wrong)?
            } else {
                0
            };
            let left = room.saturating_sub(page.gap()).saturating_sub(old);
            if is_sparse(
                left.saturating_add(item.map_or(0, Item::space)),
                self.size(),
            ) {
                return Ok(false);
            }
        }
        let Some(level) = path.pop() else {
            return Ok(false);
        };
        path.clear();
        let (number, index) = (level.number, level.index);
        self.edit(number, level.bytes, |bytes| {
            edit_page(number, bytes, index, replace, item)
        })?;
        Ok(true)
    }

    /// Removes the entry at the end of the path. If `between`, that takes the
    /// place of the one at this depth, which is what goes.
    fn remove(&mut self, mut path: Vec<Level>, between: Option<usize>) -> Result<()> {
        let goes = match between {
            Some(depth) => path.get(depth),
            None => path.last(),
        };
        let Some(goes) = goes else {
            return Ok(());
        };
        let old = self.chain(goes)?;
        self.whole(|changes| {
            for page in old {
                changes.free(page)?;
            }
            if between.is_none() && changes.edit_leaf(&mut path, true, None, Change::Other)? {
                return Ok(());
            }
            let lost = |level: &Level| corrupt(level.number, "an entry that is not there");
            let Some(level) = path.last() else {
                return Ok(());
            };
            let mut nodes: Vec<Option<Node<'_>>> = path.iter().map(|_| None).collect();
            let mut node = Node::read(level.number, &level.bytes)?;
            if level.index >= node.items.len() {
                return Err(lost(level));
            }
            let taken = node.items.remove(level.index);
            if let Some(last) = nodes.last_mut() {
                *last = Some(node);
            }
            if let Some(depth) = between {
                let goes = path.get(depth).ok_or_else(|| lost(level))?;
                let mut node = Node::read(goes.number, &goes.bytes)?;
                let place = node.items.get_mut(goes.index).ok_or_else(|| lost(goes))?;
                place.body = taken.body;
                if let Some(slot) = nodes.get_mut(depth) {
                    *slot = Some(node);
                }
            }
            changes.settle(&path, nodes, Change::Other)
        })
    }

    /// Writes the changed pages of a path, from the lowest up. `nodes` has what
    /// each is to hold, or `None` for those that did not change so far.
    fn settle<'a>(
        &mut self,
        path: &'a [Level],
        mut nodes: Vec<Option<Node<'a>>>,
        change: Change,
    ) -> Result<()> {
        for level in path.iter().rev() {
            let Some(node) = nodes.pop().flatten() else {
                continue;
            };
            let above = nodes.len().checked_sub(1);
            let Some(above) = above.and_then(|depth| path.get(depth)) else {
                return self.settle_root(level.number, node, change);
            };
            let space = node.space();
            let fits = space <= node.kind.room(level.number, self.size());
            let sparse = change == Change::Other && is_sparse(space, self.size());
            if fits && !sparse {
                self.write(level.number, node.kind, &node.items, node.right)?;
                continue;
            }
            let Some(slot) = nodes.last_mut() else {
                continue;
            };
            let parent = match slot.take() {
                Some(parent) => parent,
                None => Node::read(above.number, &above.bytes)?,
            };
            *slot = Some(self.balance(parent, above, level.number, node, change)?);
        }
        Ok(())
    }

    /// Writes the root, which keeps its number: a tree gets higher and lower
    /// below it.
    fn settle_root(&mut self, number: PageNumber, node: Node<'_>, change: Change) -> Result<()> {
        if node.space() > node.kind.room(number, self.size()) {
            let child = self.allocate()?;
            let root = Node {
                kind: node.kind.above(),
                items: Vec::new(),
                right: Some(child),
            };
            let root = self.share(root, 0..=0, 0, child, node, change)?;
            return self.write(number, root.kind, &root.items, root.right);
        }
        if let (true, Some(child)) = (node.items.is_empty(), node.right) {
            let bytes = self.below(child, |kind| kind.above() == node.kind)?;
            let only = Node::read(child, &bytes)?;
            // Page 1 has less room, so it can be left with a single child.
            if only.space() <= only.kind.room(number, self.size()) {
                self.write(number, only.kind, &only.items, only.right)?;
                return self.free(child);
            }
        }
        self.write(number, node.kind, &node.items, node.right)
    }

    /// Shares out the cells of a page, now `node`, with its neighbours. Returns
    /// what the page above is then to hold.
    fn balance<'a>(
        &mut self,
        parent: Node<'a>,
        above: &Level,
        number: PageNumber,
        node: Node<'a>,
        change: Change,
    ) -> Result<Node<'a>> {
        let (index, last) = (above.index, parent.items.len());
        let window = if change == Change::Appended {
            index..=index
        } else {
            // The page and one on each side, or two on one if there are.
            let first = match index {
                0 => 0,
                _ if index >= last => last.saturating_sub(2),
                _ => index.saturating_sub(1),
            };
            first..=last.min(first.saturating_add(2))
        };
        self.share(parent, window, index, number, node, change)
    }

    fn share<'a>(
        &mut self,
        mut parent: Node<'a>,
        window: std::ops::RangeInclusive<usize>,
        index: usize,
        number: PageNumber,
        node: Node<'a>,
        change: Change,
    ) -> Result<Node<'a>> {
        let (first, end) = window.into_inner();
        let kind = node.kind;
        let divided = kind != Kind::TableLeaf;
        let mut pages = Vec::new();
        let mut contents = Vec::new();
        for at in first..=end {
            let child = parent.child(at);
            let child = child.ok_or_else(|| corrupt(number, "a page without a child"))?;
            if pages.contains(&child) || (at == index) != (child == number) {
                return Err(corrupt(child, "a page that is used twice"));
            }
            pages.push(child);
            contents.push(if at == index {
                None
            } else {
                Some(self.below(child, |other| other == kind)?)
            });
        }

        // All cells in order, with those that were between the pages.
        let mut node = Some(node);
        let mut items: Vec<Item<'_>> = Vec::new();
        let mut right = None;
        for (offset, (child, bytes)) in pages.iter().zip(&contents).enumerate() {
            let part = match bytes {
                Some(bytes) => Node::read(*child, bytes)?,
                None => node
                    .take()
                    .ok_or_else(|| corrupt(number, "a page that is used twice"))?,
            };
            let divider = first.saturating_add(offset).checked_sub(1);
            if let (true, true, Some(divider)) = (divided, offset > 0, divider) {
                let mut item = parent
                    .items
                    .get(divider)
                    .cloned()
                    .ok_or_else(|| corrupt(number, "an entry that is not there"))?;
                item.child = right;
                items.push(item);
            }
            items.extend(part.items);
            right = part.right;
        }

        let spaces: Vec<_> = items.iter().map(Item::space).collect();
        let room = kind.room(PageNumber::MAX, self.size());
        let parts = share_out(&spaces, room, divided, change != Change::Appended)
            .ok_or_else(|| corrupt(number, "cells that cannot be shared out"))?;
        while pages.len() < parts.len() {
            pages.push(self.allocate()?);
        }
        for page in pages.split_off(parts.len()) {
            self.free(page)?;
        }
        // So that a scan reads the file in rising order, where it can.
        pages.sort_unstable();

        let count = parts.len();
        let mut dividers = Vec::new();
        for (offset, (page, part)) in pages.iter().zip(parts).enumerate() {
            let lost = || corrupt(number, "an entry that is not there");
            let cells = items.get(part.clone()).ok_or_else(lost)?;
            if offset.saturating_add(1) == count {
                self.write(*page, kind, cells, right)?;
            } else if divided {
                let divider = items.get(part.end).ok_or_else(lost)?;
                self.write(*page, kind, cells, divider.child)?;
                let mut divider = divider.clone().into_owned();
                divider.child = Some(*page);
                dividers.push(divider);
            } else {
                self.write(*page, kind, cells, None)?;
                let largest = cells.last().ok_or_else(lost)?.rowid();
                let largest = largest.map_err(|error| Error::Page(number.get(), error))?;
                dividers.push(Item::separator(*page, largest));
            }
        }
        let place = first.saturating_add(dividers.len());
        parent.items.splice(first..end, dividers);
        let last = pages.last().copied();
        match parent.items.get_mut(place) {
            Some(item) => item.child = last,
            None => parent.right = last,
        }
        Ok(parent)
    }

    fn write(
        &mut self,
        number: PageNumber,
        kind: Kind,
        items: &[Item<'_>],
        right: Option<PageNumber>,
    ) -> Result<()> {
        write_page(number, self.change(number)?, kind, items, right)
            .map_err(|error| Error::Page(number.get(), error))
    }

    /// Reads a page below another one, and checks it in full.
    fn below(&self, number: PageNumber, expected: impl Fn(Kind) -> bool) -> Result<PageRef> {
        let wrong = |error| Error::Page(number.get(), error);
        let bytes = self.page(number)?;
        let page = Page::parse(number, &bytes).map_err(wrong)?;
        bytes.check_once(|| page.check().map(drop)).map_err(wrong)?;
        if number == PageNumber::MIN || !expected(page.kind()) {
            return Err(corrupt(number, "a page of another kind of tree"));
        }
        Ok(bytes)
    }

    /// Makes the cell of a record, and writes what does not fit in it to other
    /// pages.
    fn entry(
        &mut self,
        kind: Kind,
        rowid: Option<i64>,
        size: u32,
        record: &[u8],
    ) -> Result<Item<'static>> {
        let usable = self.size();
        let (kept, rest) = record
            .split_at_checked(local(kind, usable, record.len()))
            .unwrap_or((record, &[]));
        let mut next = None;
        // From the last to the first, as each has the number of the next.
        for part in rest.chunks(usable.saturating_sub(4).max(1)).rev() {
            let number = self.allocate()?;
            let page = self.change(number)?;
            let link = next.map_or(0, PageNumber::get).to_be_bytes();
            for (place, byte) in page.iter_mut().zip(link.iter().chain(part)) {
                *place = *byte;
            }
            next = Some(number);
        }
        Ok(Item::entry(rowid, size, kept, next))
    }

    /// The overflow pages of the entry a level is on.
    fn chain(&self, level: &Level) -> Result<Vec<PageNumber>> {
        let mut pages = Vec::new();
        self.add_chain(
            level.number,
            level.cell()?,
            &mut PageSet::default(),
            |page| {
                pages.push(page);
            },
        )?;
        Ok(pages)
    }

    /// Goes through the overflow pages of a cell of page `number`. Fails on any
    /// that is in `seen`, where they are added.
    fn add_chain(
        &self,
        number: PageNumber,
        cell: otf_sqldb_format::Cell<'_>,
        seen: &mut PageSet,
        mut found: impl FnMut(PageNumber),
    ) -> Result<()> {
        let Some(payload) = payload(cell) else {
            return Ok(());
        };
        let size = usize::try_from(payload.size).unwrap_or(usize::MAX);
        let mut left = size.saturating_sub(payload.local.len());
        let (mut at, mut next) = (number, payload.overflow);
        while let Some(page) = next {
            if left == 0 {
                return Err(corrupt(at, "an overflow chain that is too long"));
            }
            if page == PageNumber::MIN || !seen.add(page) {
                return Err(corrupt(page, "a page that is used twice"));
            }
            let bytes = self.page(page)?;
            let (after, part) = overflow(&bytes).map_err(|error| Error::Page(page.get(), error))?;
            left = left.saturating_sub(part.len());
            found(page);
            (at, next) = (page, after);
        }
        if left > 0 {
            return Err(corrupt(at, "an overflow chain that is too short"));
        }
        Ok(())
    }

    /// The kind of the leaves of a tree, all its pages with their overflow pages,
    /// and how many entries it has.
    fn tree_pages(&self, root: PageNumber) -> Result<(Kind, PageSet, u64)> {
        let mut pages = PageSet::default();
        let mut count = 0_u64;
        let mut waiting = vec![root];
        let mut leaves = None;
        while let Some(number) = waiting.pop() {
            if !pages.add(number) {
                return Err(corrupt(number, "a page that is used twice"));
            }
            let bytes = if number == root {
                self.page(root)?
            } else {
                self.below(number, |_| true)?
            };
            let wrong = |error| Error::Page(number.get(), error);
            let page = Page::parse(number, &bytes).map_err(wrong)?;
            bytes.check_once(|| page.check().map(drop)).map_err(wrong)?;
            let leaf = match page.kind() {
                Kind::TableInterior | Kind::TableLeaf => Kind::TableLeaf,
                Kind::IndexInterior | Kind::IndexLeaf => Kind::IndexLeaf,
            };
            if *leaves.get_or_insert(leaf) != leaf {
                return Err(corrupt(number, "a page of another kind of tree"));
            }
            waiting.extend(page.right());
            if page.kind() != Kind::TableInterior {
                count = count.saturating_add(to_u64(page.len()));
            }
            for index in 0..page.len() {
                waiting.extend(page.item(index).map_err(wrong)?.child);
                let cell = page.cell(index).map_err(wrong)?;
                self.add_chain(number, cell, &mut pages, |_| {})?;
            }
        }
        Ok((leaves.unwrap_or(Kind::TableLeaf), pages, count))
    }

    /// A trunk page of the freelist: the next one, and the free pages it lists.
    fn trunk(&self, number: PageNumber) -> Result<(Option<PageNumber>, Vec<PageNumber>)> {
        let bytes = self.page(number)?;
        Trunk::parse(&bytes)
            .and_then(|trunk| {
                Ok((
                    trunk.next,
                    trunk.leaves().collect::<otf_sqldb_format::Result<_>>()?,
                ))
            })
            .map_err(|error| Error::Page(number.get(), error))
    }

    fn write_trunk(
        &mut self,
        number: PageNumber,
        next: Option<PageNumber>,
        leaves: &[PageNumber],
    ) -> Result<()> {
        Trunk::write(self.change(number)?, next, leaves)
            .map_err(|error| Error::Page(number.get(), error))
    }

    /// Takes a page from the freelist, or adds one. It is all zeros.
    fn allocate(&mut self) -> Result<PageNumber> {
        let Some(first) = self.first_trunk else {
            return self.add();
        };
        let (next, mut leaves) = self.trunk(first)?;
        let number = if let Some(leaf) = leaves.pop() {
            self.write_trunk(first, next, &leaves)?;
            leaf
        } else {
            self.first_trunk = next;
            first
        };
        let left = self.free_pages.checked_sub(1);
        self.free_pages = left.ok_or_else(|| corrupt(first, "a freelist longer than its size"))?;
        if number == PageNumber::MIN {
            return Err(corrupt(first, "page 1 is in the freelist"));
        }
        self.renew(number)?;
        Ok(number)
    }

    /// Adds a page to the freelist.
    fn free(&mut self, number: PageNumber) -> Result<()> {
        if number == PageNumber::MIN {
            return Err(corrupt(number, "page 1 cannot be free"));
        }
        self.free_pages = self.free_pages.saturating_add(1);
        if let Some(first) = self.first_trunk {
            let (next, mut leaves) = self.trunk(first)?;
            if leaves.len() < Trunk::most(self.size()) {
                leaves.push(number);
                self.write_trunk(first, next, &leaves)?;
                return self.forget(number);
            }
        }
        let next = self.first_trunk.replace(number);
        self.renew(number)?;
        self.write_trunk(number, next, &[])
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects, clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_shared_out() {
        // Filled from the first, or evenly.
        assert_eq!(
            share_out(&[3; 7], 10, false, false),
            Some(vec![0..3, 3..6, 6..7])
        );
        assert_eq!(
            share_out(&[3; 7], 10, false, true),
            Some(vec![0..3, 3..5, 5..7])
        );
        // The cells in between are in no part, and no page is left without any.
        assert_eq!(share_out(&[3; 7], 10, true, false), Some(vec![0..3, 4..7]));
        assert_eq!(share_out(&[3; 4], 10, true, false), Some(vec![0..2, 3..4]));
        assert_eq!(share_out(&[], 10, true, true), Some(vec![0..0]));
        assert_eq!(
            share_out(&[10, 10], 10, false, true),
            Some(vec![0..1, 1..2])
        );
        assert_eq!(share_out(&[11], 10, false, true), None);
        assert_eq!(share_out(&[10, 10], 10, true, true), None);
    }

    #[test]
    fn whatever_the_sizes() {
        let mut next = 7_u32;
        for _ in 0..5000 {
            let mut random = |below: u32| {
                next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((next >> 16) % below) as usize
            };
            let (divided, even) = (random(2) == 0, random(2) == 0);
            // Four cells between two pages always fit in one.
            let largest = if divided { 25 } else { 100 };
            let spaces: Vec<_> = (0..random(60)).map(|_| 1 + random(largest)).collect();
            let parts = share_out(&spaces, 100, divided, even).unwrap();
            let mut at = 0;
            for part in &parts {
                assert_eq!(part.start, at);
                assert!(!part.is_empty() || spaces.is_empty());
                assert!(spaces[part.clone()].iter().sum::<usize>() <= 100);
                at = part.end + usize::from(divided);
            }
            assert_eq!(parts.last().unwrap().end, spaces.len());
        }
    }
}
