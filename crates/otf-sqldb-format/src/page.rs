use std::borrow::Cow;
use std::num::NonZeroU32;

use crate::bytes::{put_u16, put_u32, split, u8_at, u16_at, u32_at};
use crate::error::{Error, Result};
use crate::varint;

/// The number of a page. The first is 1.
pub type PageNumber = NonZeroU32;

/// The largest row or index entry SQLite allows.
const MAX_PAYLOAD: u64 = 0x7fff_ffff;

/// The bytes a cell takes at least.
const LEAST: usize = 4;

/// What kind of B-tree page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Row numbers and the pages below them.
    TableInterior,
    /// Rows.
    TableLeaf,
    /// Index entries and the pages between them.
    IndexInterior,
    /// Index entries.
    IndexLeaf,
}

/// One entry of a B-tree page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cell<'a> {
    /// `child` holds the rows up to and including `rowid`.
    TableInterior {
        /// The page below.
        child: PageNumber,
        /// The largest row number there.
        rowid: i64,
    },
    /// A row.
    TableLeaf {
        /// Its number.
        rowid: i64,
        /// Its record.
        payload: Payload<'a>,
    },
    /// `child` holds the entries before this one.
    IndexInterior {
        /// The page below.
        child: PageNumber,
        /// The entry's record.
        payload: Payload<'a>,
    },
    /// An index entry.
    IndexLeaf {
        /// Its record.
        payload: Payload<'a>,
    },
}

/// A record as a cell holds it: whole, or its start and where the rest is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payload<'a> {
    /// The size of the whole, at most 2³¹ − 1. A damaged file can claim any
    /// size, so check it before allocating.
    pub size: u32,
    /// The part in this page.
    pub local: &'a [u8],
    /// The first overflow page. `None` when `local` is everything.
    pub overflow: Option<PageNumber>,
}

/// A B-tree page.
///
/// [`parse`](Self::parse) looks at its header only. Every other method checks
/// what it reads, but only [`check`](Self::check) finds cells that overlap.
#[derive(Debug, Clone, Copy)]
pub struct Page<'a> {
    bytes: &'a [u8],
    /// Where the page's header starts: 100 on page 1.
    start: usize,
    kind: Kind,
    cells: u16,
    content: usize,
    right: Option<PageNumber>,
}

impl<'a> Page<'a> {
    /// Reads page `number`. `usable` is the page without its reserved bytes.
    ///
    /// # Errors
    ///
    /// When the header is not that of a B-tree page.
    #[inline]
    pub fn parse(number: PageNumber, usable: &'a [u8]) -> Result<Self> {
        if !(480..=65536).contains(&usable.len()) {
            return Err(Error::Corrupt("impossible size of a page"));
        }
        let start = if number.get() == 1 { 100_usize } else { 0 };
        let short = Error::Corrupt("a page shorter than its header");
        let kind = match u8_at(usable, start).ok_or(short)? {
            2 => Kind::IndexInterior,
            5 => Kind::TableInterior,
            10 => Kind::IndexLeaf,
            13 => Kind::TableLeaf,
            _ => return Err(Error::Corrupt("not a B-tree page")),
        };
        let field = |offset| u16_at(usable, start.saturating_add(offset)).ok_or(short);
        let cells = field(3)?;
        let content = match field(5)? {
            0 => 65536,
            content => usize::from(content),
        };
        let right = match kind {
            Kind::TableInterior | Kind::IndexInterior => {
                let raw = u32_at(usable, start.saturating_add(8)).ok_or(short)?;
                Some(child(raw)?)
            }
            Kind::TableLeaf | Kind::IndexLeaf => None,
        };
        let page = Self {
            bytes: usable,
            start,
            kind,
            cells,
            content,
            right,
        };
        if content > usable.len() || page.pointers_end() > content {
            return Err(Error::Corrupt("impossible start of a page's content"));
        }
        Ok(page)
    }

    /// What kind of page.
    #[must_use]
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// How many cells it has.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        usize::from(self.cells)
    }

    /// Whether it has none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells == 0
    }

    /// The page below that holds everything after the last cell. `None` in a
    /// leaf.
    #[must_use]
    pub fn right(&self) -> Option<PageNumber> {
        self.right
    }

    /// Reads one cell. The first is 0.
    ///
    /// # Errors
    ///
    /// When there is no such cell, or it breaks the format.
    #[inline]
    pub fn cell(&self, index: usize) -> Result<Cell<'a>> {
        self.cell_at(self.pointer(index)?).map(|(cell, _)| cell)
    }

    /// How many bytes between its cells and free blocks the page says are of no
    /// use, being too few for a free block.
    #[must_use]
    pub fn fragments(&self) -> usize {
        u8_at(self.bytes, self.start.saturating_add(7)).map_or(0, usize::from)
    }

    /// One cell to be written again, here or in another page.
    ///
    /// # Errors
    ///
    /// As [`cell`](Self::cell).
    pub fn item(&self, index: usize) -> Result<Item<'a>> {
        let short = Error::Corrupt("a cell past the end of its page");
        let at = self.pointer(index)?;
        let (cell, size) = self.cell_at(at)?;
        let whole = self.bytes.get(at..).ok_or(short)?;
        let (whole, _) = split(whole, size).ok_or(short)?;
        let (child, body) = match cell {
            Cell::TableInterior { child, .. } | Cell::IndexInterior { child, .. } => {
                (Some(child), split(whole, 4).ok_or(short)?.1)
            }
            Cell::TableLeaf { .. } | Cell::IndexLeaf { .. } => (None, whole),
        };
        Ok(Item {
            child,
            body: Cow::Borrowed(body),
        })
    }

    /// Checks the page in full: that every cell is whole, that none overlaps
    /// another or a free block, and that the free blocks are in order. The
    /// order of the keys is not looked at.
    ///
    /// Gives how many bytes of the content belong to none of them. That should
    /// be the number of [`fragments`](Self::fragments), but a page can be read
    /// all the same if it is not.
    ///
    /// # Errors
    ///
    /// Names the first rule the page breaks.
    pub fn check(&self) -> Result<usize> {
        let mut used = Vec::with_capacity(self.len());
        for index in 0..self.len() {
            let at = self.pointer(index)?;
            let (_, size) = self.cell_at(at)?;
            // Freed, a cell must have room for a free block.
            let size = size.max(LEAST);
            used.push((at, at.saturating_add(size)));
        }
        self.free_blocks(&mut used)?;
        used.sort_unstable();
        let mut end = self.content;
        let mut stray = 0_usize;
        for (from, to) in used {
            if from < end {
                return Err(Error::Corrupt("overlapping content in a page"));
            }
            stray = stray.saturating_add(from.saturating_sub(end));
            end = to;
        }
        let after = self.bytes.len().checked_sub(end);
        let after = after.ok_or(Error::Corrupt("content past the end of a page"))?;
        Ok(stray.saturating_add(after))
    }

    /// Adds the free blocks to `used`. They are in rising order, and two of
    /// them are at least 4 bytes apart, or they would be one. So this ends.
    fn free_blocks(&self, used: &mut Vec<(usize, usize)>) -> Result<()> {
        let short = Error::Corrupt("a free block outside its page");
        let mut at = usize::from(u16_at(self.bytes, self.start.saturating_add(1)).ok_or(short)?);
        while at != 0 {
            let next = usize::from(u16_at(self.bytes, at).ok_or(short)?);
            let size = usize::from(u16_at(self.bytes, at.saturating_add(2)).ok_or(short)?);
            let end = at.saturating_add(size);
            if size < 4 || end > self.bytes.len() {
                return Err(Error::Corrupt("impossible size of a free block"));
            }
            if next != 0 && next < end.saturating_add(4) {
                return Err(Error::Corrupt("free blocks out of order"));
            }
            used.push((at, end));
            at = next;
        }
        Ok(())
    }

    /// The bytes between its pointers and its content. There may be more that are
    /// free, in between its cells.
    #[must_use]
    pub fn gap(&self) -> usize {
        self.content.saturating_sub(self.pointers_end())
    }

    /// The bytes a cell takes, with its pointer: its [`Item::space`].
    ///
    /// # Errors
    ///
    /// As [`cell`](Self::cell).
    pub fn space(&self, index: usize) -> Result<usize> {
        let (_, size) = self.cell_at(self.pointer(index)?)?;
        Ok(size.max(LEAST).saturating_add(2))
    }

    /// Whether [`edit_page`] can do this.
    ///
    /// # Errors
    ///
    /// When the cell to be replaced breaks the format.
    pub fn can_edit(&self, index: usize, replace: bool, item: Option<&Item<'_>>) -> Result<bool> {
        let new = item.map_or(0, Item::space);
        let mut room = self.gap();
        if replace {
            let old = self.space(index)?;
            if old == new {
                return Ok(true);
            }
            if u16_at(self.bytes, self.start.saturating_add(1)) != Some(0) {
                // Moving cells would run over the free blocks.
                return Ok(false);
            }
            room = room.saturating_add(old);
        }
        Ok(new <= room && index <= self.len())
    }

    #[inline]
    fn header_size(&self) -> usize {
        if self.right.is_some() { 12 } else { 8 }
    }

    #[inline]
    fn pointers_end(&self) -> usize {
        self.start
            .saturating_add(self.header_size())
            .saturating_add(self.len().saturating_mul(2))
    }

    /// Where a cell starts.
    #[inline]
    fn pointer(&self, index: usize) -> Result<usize> {
        if index >= self.len() {
            return Err(Error::Corrupt("no such cell"));
        }
        let at = self
            .start
            .saturating_add(self.header_size())
            .saturating_add(index.saturating_mul(2));
        let pointer = u16_at(self.bytes, at).map_or(0, usize::from);
        if pointer < self.content {
            return Err(Error::Corrupt("a cell before its page's content"));
        }
        Ok(pointer)
    }

    /// The cell at an offset, and the size of its content.
    #[inline]
    fn cell_at(&self, at: usize) -> Result<(Cell<'a>, usize)> {
        let short = Error::Corrupt("a cell past the end of its page");
        let whole = self.bytes.get(at..).ok_or(short)?;
        let mut rest = whole;
        let mut below = || -> Result<PageNumber> {
            let (_, after) = split(rest, 4).ok_or(short)?;
            let raw = u32_at(rest, 0).ok_or(short)?;
            rest = after;
            child(raw)
        };
        let cell = match self.kind {
            Kind::TableInterior => Cell::TableInterior {
                child: below()?,
                rowid: number(&mut rest)?.cast_signed(),
            },
            Kind::TableLeaf => {
                let size = number(&mut rest)?;
                Cell::TableLeaf {
                    rowid: number(&mut rest)?.cast_signed(),
                    payload: self.payload(size, &mut rest)?,
                }
            }
            Kind::IndexInterior => {
                let child = below()?;
                let size = number(&mut rest)?;
                let payload = self.payload(size, &mut rest)?;
                Cell::IndexInterior { child, payload }
            }
            Kind::IndexLeaf => {
                let size = number(&mut rest)?;
                let payload = self.payload(size, &mut rest)?;
                Cell::IndexLeaf { payload }
            }
        };
        if whole.len() < LEAST {
            return Err(short);
        }
        Ok((cell, whole.len().saturating_sub(rest.len())))
    }

    /// Takes a payload of `size` bytes off `rest`, with its overflow page.
    #[inline]
    fn payload(&self, size: u64, rest: &mut &'a [u8]) -> Result<Payload<'a>> {
        let short = Error::Corrupt("a cell past the end of its page");
        if size > MAX_PAYLOAD {
            return Err(Error::Corrupt("a payload larger than the format allows"));
        }
        let size = u32::try_from(size).map_err(|_| short)?;
        let whole = usize::try_from(size).map_err(|_| short)?;
        let kept = local(self.kind, self.bytes.len(), whole);
        let (local, after) = split(rest, kept).ok_or(short)?;
        *rest = after;
        let mut overflow = None;
        if kept < whole {
            let raw = u32_at(after, 0).ok_or(short)?;
            overflow = Some(child(raw)?);
            *rest = split(after, 4).ok_or(short)?.1;
        }
        Ok(Payload {
            size,
            local,
            overflow,
        })
    }
}

impl Kind {
    /// Whether pages of this kind have others below them.
    #[must_use]
    pub fn is_interior(self) -> bool {
        matches!(self, Self::TableInterior | Self::IndexInterior)
    }

    /// The kind above pages of this kind.
    #[must_use]
    pub fn above(self) -> Self {
        match self {
            Self::TableInterior | Self::TableLeaf => Self::TableInterior,
            Self::IndexInterior | Self::IndexLeaf => Self::IndexInterior,
        }
    }

    /// The bytes that page `number` has for the [`Item::space`] of its cells.
    #[must_use]
    pub fn room(self, number: PageNumber, usable: usize) -> usize {
        let file = if number.get() == 1 { 100 } else { 0 };
        let header = if self.is_interior() { 12 } else { 8 };
        usable.saturating_sub(file).saturating_sub(header)
    }
}

/// A cell to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item<'a> {
    /// The page below. Only in an interior page.
    pub child: Option<PageNumber>,
    /// Everything after that.
    pub body: Cow<'a, [u8]>,
}

impl Item<'_> {
    /// A cell of a table's interior page.
    #[must_use]
    pub fn separator(child: PageNumber, rowid: i64) -> Self {
        let mut body = Vec::new();
        varint::write(rowid.cast_unsigned(), &mut body);
        Self {
            child: Some(child),
            body: Cow::Owned(body),
        }
    }

    /// A cell with a record, given its size and the part kept in the page,
    /// which is as long as [`local`] says, and the page with the rest. `rowid`
    /// is for a row, and absent for an index entry.
    #[must_use]
    pub fn entry(
        rowid: Option<i64>,
        size: u32,
        local: &[u8],
        overflow: Option<PageNumber>,
    ) -> Self {
        let mut body = Vec::with_capacity(local.len().saturating_add(18));
        varint::write(size.into(), &mut body);
        if let Some(rowid) = rowid {
            varint::write(rowid.cast_unsigned(), &mut body);
        }
        body.extend_from_slice(local);
        if let Some(page) = overflow {
            body.extend(page.get().to_be_bytes());
        }
        Self {
            child: None,
            body: Cow::Owned(body),
        }
    }

    /// The bytes it takes in a page, with its pointer.
    #[must_use]
    pub fn space(&self) -> usize {
        self.size().saturating_add(2)
    }

    fn size(&self) -> usize {
        let child = if self.child.is_some() { 4 } else { 0 };
        self.body.len().saturating_add(child).max(LEAST)
    }

    /// Writes it at an offset. `None` when it does not fit there.
    fn write(&self, page: &mut [u8], at: usize) -> Option<()> {
        let mut rest = page.get_mut(at..)?.get_mut(..self.size())?;
        if let Some(child) = self.child {
            let (first, after) = rest.split_first_chunk_mut()?;
            *first = child.get().to_be_bytes();
            rest = after;
        }
        let (body, spare) = rest.split_at_mut_checked(self.body.len())?;
        body.copy_from_slice(&self.body);
        spare.fill(0);
        Some(())
    }

    /// The row number in a cell of a table's leaf.
    ///
    /// # Errors
    ///
    /// When it has none.
    pub fn rowid(&self) -> Result<i64> {
        let mut rest = &self.body[..];
        number(&mut rest)?;
        Ok(number(&mut rest)?.cast_signed())
    }

    /// The same cell, keeping nothing borrowed.
    #[must_use]
    pub fn into_owned(self) -> Item<'static> {
        Item {
            child: self.child,
            body: Cow::Owned(self.body.into_owned()),
        }
    }
}

/// Writes page `number` anew, without gaps. On page 1 the file's header is kept.
///
/// # Errors
///
/// When the cells do not fit or are not of this kind. The page is then as it
/// was, or partly written.
pub fn write_page(
    number: PageNumber,
    usable: &mut [u8],
    kind: Kind,
    items: &[Item<'_>],
    right: Option<PageNumber>,
) -> Result<()> {
    let full = Error::Corrupt("more cells than fit in a page");
    let interior = kind.is_interior();
    if right.is_some() != interior || items.iter().any(|item| item.child.is_some() != interior) {
        return Err(Error::Corrupt("cells of another kind of page"));
    }
    let space = items
        .iter()
        .fold(0_usize, |sum, item| sum.saturating_add(item.space()));
    if space > kind.room(number, usable.len()) {
        return Err(full);
    }
    let start = if number.get() == 1 { 100 } else { 0 };
    let page = usable.get_mut(start..).ok_or(full)?;
    page.fill(0);
    let mut end = page.len();
    let mut pointer = if interior { 12_usize } else { 8 };
    for item in items {
        end = end.checked_sub(item.size()).ok_or(full)?;
        item.write(page, end).ok_or(full)?;
        put_u16(page, pointer, end.saturating_add(start)).ok_or(full)?;
        pointer = pointer.saturating_add(2);
    }
    *page.first_mut().ok_or(full)? = match kind {
        Kind::IndexInterior => 2,
        Kind::TableInterior => 5,
        Kind::IndexLeaf => 10,
        Kind::TableLeaf => 13,
    };
    put_u16(page, 3, items.len()).ok_or(full)?;
    put_u16(page, 5, end.saturating_add(start)).ok_or(full)?;
    if let Some(right) = right {
        put_u32(page, 8, right.get()).ok_or(full)?;
    }
    Ok(())
}

/// Changes one cell of page `number` and leaves the others: takes out the one at
/// `index` if `replace`, and puts `item` there if there is one. A page that was
/// sound stays so.
///
/// # Errors
///
/// When [`Page::can_edit`] says no, the item is not of this kind, or the page is
/// damaged. It may then be partly changed.
pub fn edit_page(
    number: PageNumber,
    usable: &mut [u8],
    index: usize,
    replace: bool,
    item: Option<&Item<'_>>,
) -> Result<()> {
    let full = Error::Corrupt("more cells than fit in a page");
    let page = Page::parse(number, usable)?;
    if item.is_some_and(|item| item.child.is_some() != page.kind.is_interior()) {
        return Err(Error::Corrupt("cells of another kind of page"));
    }
    if !page.can_edit(index, replace, item)? {
        return Err(full);
    }
    let start = page.start;
    let pointers = start.saturating_add(page.header_size());
    let place = pointers.saturating_add(index.saturating_mul(2));
    let (mut count, mut content) = (page.len(), page.content);
    let mut end = page.pointers_end();
    if replace {
        let at = page.pointer(index)?;
        let size = page.space(index)?.saturating_sub(2);
        if let Some(item) = item
            && item.size() == size
        {
            return item.write(usable, at).ok_or(full);
        }
        // Closes the hole, by moving what is before it.
        let after = content.saturating_add(size);
        usable.copy_within(content..at, after);
        usable.get_mut(content..after).ok_or(full)?.fill(0);
        for pointer in usable
            .get_mut(pointers..end)
            .ok_or(full)?
            .as_chunks_mut::<2>()
            .0
        {
            let old = usize::from(u16::from_be_bytes(*pointer));
            if old < at {
                put_u16(pointer, 0, old.saturating_add(size)).ok_or(full)?;
            }
        }
        usable.copy_within(place.saturating_add(2)..end, place);
        end = end.saturating_sub(2);
        put_u16(usable, end, 0).ok_or(full)?;
        count = count.saturating_sub(1);
        content = after;
    }
    if let Some(item) = item {
        content = content.checked_sub(item.size()).ok_or(full)?;
        item.write(usable, content).ok_or(full)?;
        usable.copy_within(place..end, place.saturating_add(2));
        put_u16(usable, place, content).ok_or(full)?;
        count = count.saturating_add(1);
    }
    put_u16(usable, start.saturating_add(3), count).ok_or(full)?;
    put_u16(usable, start.saturating_add(5), content).ok_or(full)
}

/// How many bytes of a payload stay in the page. The numbers are the format's.
#[must_use]
pub fn local(kind: Kind, usable: usize, size: usize) -> usize {
    let part = |of: usize| {
        let scaled = usable.saturating_sub(12).saturating_mul(of);
        (scaled / 255).saturating_sub(23)
    };
    let most = match kind {
        Kind::TableLeaf | Kind::TableInterior => usable.saturating_sub(35),
        Kind::IndexLeaf | Kind::IndexInterior => part(64),
    };
    if size <= most {
        return size;
    }
    // Fill the last overflow page, if that leaves no more than `most` here.
    let least = part(32);
    let odd = size
        .saturating_sub(least)
        .checked_rem(usable.saturating_sub(4))
        .unwrap_or(0);
    let filled = least.saturating_add(odd);
    if filled <= most { filled } else { least }
}

fn number(rest: &mut &[u8]) -> Result<u64> {
    let short = Error::Corrupt("a cell past the end of its page");
    let (value, length) = varint::read(rest).ok_or(short)?;
    *rest = split(rest, length).ok_or(short)?.1;
    Ok(value)
}

/// A page that another refers to, which page 1 never is.
fn child(raw: u32) -> Result<PageNumber> {
    if raw < 2 {
        return Err(Error::Corrupt("a reference to an impossible page"));
    }
    PageNumber::new(raw).ok_or(Error::Corrupt("a reference to an impossible page"))
}

fn link(raw: u32) -> Result<Option<PageNumber>> {
    if raw == 0 {
        Ok(None)
    } else {
        child(raw).map(Some)
    }
}

/// Reads an overflow page: the next one, and the bytes of the payload here,
/// of which the last page uses only as many as it needs.
///
/// # Errors
///
/// When it refers to a page that cannot be.
pub fn overflow(usable: &[u8]) -> Result<(Option<PageNumber>, &[u8])> {
    let short = Error::Corrupt("impossible size of a page");
    let next = link(u32_at(usable, 0).ok_or(short)?)?;
    Ok((next, split(usable, 4).ok_or(short)?.1))
}

/// A page of the freelist that lists other free pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trunk<'a> {
    /// The next such page.
    pub next: Option<PageNumber>,
    leaves: &'a [u8],
}

impl<'a> Trunk<'a> {
    /// Reads one. `usable` is the page without its reserved bytes.
    ///
    /// # Errors
    ///
    /// When it claims more pages than fit.
    pub fn parse(usable: &'a [u8]) -> Result<Self> {
        let short = Error::Corrupt("impossible size of a page");
        let next = link(u32_at(usable, 0).ok_or(short)?)?;
        let count = u32_at(usable, 4).ok_or(short)?;
        let leaves = usize::try_from(count)
            .ok()
            .and_then(|count| count.checked_mul(4)?.checked_add(8))
            .and_then(|end| usable.get(8..end))
            .ok_or(Error::Corrupt("a freelist page with too many entries"))?;
        Ok(Self { next, leaves })
    }

    /// How many pages one should list at most. There is room for six more, which
    /// old versions of SQLite do not accept.
    #[must_use]
    pub fn most(usable: usize) -> usize {
        usable.checked_div(4).unwrap_or(0).saturating_sub(8)
    }

    /// Writes one with these leaves.
    ///
    /// # Errors
    ///
    /// When they do not fit.
    pub fn write(usable: &mut [u8], next: Option<PageNumber>, leaves: &[PageNumber]) -> Result<()> {
        let full = Error::Corrupt("a freelist page with too many entries");
        usable.fill(0);
        let count = u32::try_from(leaves.len()).map_err(|_| full)?;
        let numbers = leaves.iter().map(|leaf| leaf.get());
        let all = [next.map_or(0, PageNumber::get), count]
            .into_iter()
            .chain(numbers);
        if leaves.len().saturating_add(2) > usable.len().checked_div(4).unwrap_or(0) {
            return Err(full);
        }
        for (place, number) in usable.as_chunks_mut::<4>().0.iter_mut().zip(all) {
            *place = number.to_be_bytes();
        }
        Ok(())
    }

    /// The free pages it lists.
    pub fn leaves(&self) -> impl ExactSizeIterator<Item = Result<PageNumber>> + use<'a> {
        let (numbers, _) = self.leaves.as_chunks::<4>();
        numbers
            .iter()
            .map(|bytes| child(u32::from_be_bytes(*bytes)))
    }
}

/// The page at 1 GiB, which older systems lock and which therefore holds
/// nothing. `page_size` must not be 0.
#[must_use]
pub fn lock_byte_page(page_size: u32) -> Option<PageNumber> {
    let before = 0x4000_0000_u32.checked_div(page_size)?;
    PageNumber::new(before.checked_add(1)?)
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;

    const TWO: PageNumber = PageNumber::new(2).unwrap();
    const ONE: PageNumber = PageNumber::MIN;

    /// A page of 512 bytes with these cells, at these offsets.
    fn page(flag: u8, cells: &[(u16, &[u8])]) -> Vec<u8> {
        let mut bytes = vec![0; 512];
        let start = cells.iter().map(|(at, _)| *at).min().unwrap_or(512);
        bytes[0] = flag;
        bytes[3..5].copy_from_slice(&u16::try_from(cells.len()).unwrap().to_be_bytes());
        bytes[5..7].copy_from_slice(&start.to_be_bytes());
        let header = if flag < 8 { 12 } else { 8 };
        if flag < 8 {
            bytes[8..12].copy_from_slice(&9_u32.to_be_bytes());
        }
        for (index, (at, cell)) in cells.iter().enumerate() {
            let pointer = header + index * 2;
            bytes[pointer..pointer + 2].copy_from_slice(&at.to_be_bytes());
            let at = usize::from(*at);
            bytes[at..at + cell.len()].copy_from_slice(cell);
        }
        bytes
    }

    fn check(bytes: &[u8]) -> Result<()> {
        Page::parse(TWO, bytes)?.check().map(drop)
    }

    #[track_caller]
    fn damaged(bytes: &[u8], why: &'static str) {
        assert_eq!(check(bytes), Err(Error::Corrupt(why)));
    }

    #[test]
    fn a_leaf_with_rows() {
        let bytes = page(
            13,
            &[(500, &[2, 1, b'a', b'b']), (506, &[1, 0x81, 0, b'c'])],
        );
        let page = Page::parse(TWO, &bytes).unwrap();
        page.check().unwrap();
        assert_eq!((page.len(), page.right()), (2, None));
        let rowid = |index| match page.cell(index) {
            Ok(Cell::TableLeaf { rowid, payload }) => (rowid, payload.local, payload.overflow),
            other => panic!("{other:?}"),
        };
        assert_eq!(rowid(0), (1, &b"ab"[..], None));
        assert_eq!(rowid(1), (128, &b"c"[..], None));
        assert_eq!(page.cell(2), Err(Error::Corrupt("no such cell")));
    }

    #[test]
    fn written_pages_read_the_same() {
        let nine = PageNumber::new(9).unwrap();
        let entry = |rowid, text: &'static [u8]| {
            Item::entry(rowid, u32::try_from(text.len()).unwrap(), text, None)
        };
        let mut above = entry(None, b"middle");
        above.child = Some(nine);
        for (kind, items, right) in [
            (
                Kind::TableLeaf,
                vec![entry(Some(-5), b"one"), entry(Some(3), b"")],
                None,
            ),
            (
                Kind::IndexLeaf,
                vec![entry(None, b""), entry(None, b"b"), entry(None, b"long")],
                None,
            ),
            (
                Kind::TableInterior,
                vec![Item::separator(nine, i64::MIN)],
                Some(TWO),
            ),
            (Kind::IndexInterior, vec![above], Some(TWO)),
            (Kind::TableLeaf, vec![], None),
        ] {
            for number in [ONE, TWO] {
                let mut bytes = vec![0xee; 512];
                write_page(number, &mut bytes, kind, &items, right).unwrap();
                let page = Page::parse(number, &bytes).unwrap();
                assert_eq!((page.check(), page.fragments()), (Ok(0), 0));
                assert_eq!((page.kind(), page.right()), (kind, right));
                let found: Vec<_> = (0..page.len()).map(|at| page.item(at).unwrap()).collect();
                assert_eq!(found, items);
                let kept = if number == ONE { 100 } else { 0 };
                assert_eq!(bytes[..kept], vec![0xee; kept]);
            }
        }
        let rowid = entry(Some(-5), b"one").rowid();
        assert_eq!(rowid, Ok(-5));
    }

    #[test]
    fn a_page_is_filled_to_the_last_byte() {
        for number in [ONE, TWO] {
            let room = Kind::IndexLeaf.room(number, 512);
            let item = |space: usize| Item {
                child: None,
                body: vec![b'x'; space - 2].into(),
            };
            let mut bytes = vec![0; 512];
            let mut write = |last| {
                let items = [item(100), item(last)];
                write_page(number, &mut bytes, Kind::IndexLeaf, &items, None)
            };
            assert_eq!(write(room - 100), Ok(()));
            assert!(write(room - 99).is_err());
        }
        // 65536 is written as 0.
        let mut bytes = vec![1; 65536];
        write_page(TWO, &mut bytes, Kind::TableLeaf, &[], None).unwrap();
        assert_eq!(bytes[..9], [13, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(write_page(TWO, &mut bytes, Kind::TableLeaf, &[], Some(TWO)).is_err());
        let separator = [Item::separator(TWO, 1)];
        assert!(write_page(TWO, &mut bytes, Kind::TableLeaf, &separator, None).is_err());
    }

    #[test]
    fn written_trunks() {
        let mut bytes = vec![7; 512];
        let leaves: Vec<_> = (2..128).map(|n| PageNumber::new(n).unwrap()).collect();
        Trunk::write(&mut bytes, Some(TWO), &leaves).unwrap();
        let trunk = Trunk::parse(&bytes).unwrap();
        assert_eq!(trunk.next, Some(TWO));
        assert_eq!(trunk.leaves().collect::<Result<Vec<_>>>().unwrap(), leaves);
        let more = [&leaves[..], &[TWO]].concat();
        assert!(Trunk::write(&mut bytes, None, &more).is_err());
        assert_eq!(Trunk::most(512), 120);
    }

    #[test]
    fn stray_bytes() {
        // Before, between and after two cells, and a free block.
        let mut bytes = page(
            13,
            &[(400, &[2, 1, b'a', b'b']), (410, &[2, 2, b'c', b'd'])],
        );
        bytes[1..3].copy_from_slice(&420_u16.to_be_bytes());
        bytes[5..7].copy_from_slice(&398_u16.to_be_bytes());
        bytes[7] = 14;
        bytes[420..424].copy_from_slice(&[0, 0, 0, 90]);
        let page = Page::parse(TWO, &bytes).unwrap();
        assert_eq!(page.check(), Ok(2 + 6 + 6 + 2));
        assert_eq!(page.fragments(), 14);
    }

    #[test]
    fn interior_pages() {
        let bytes = page(
            5,
            &[(
                500,
                &[0, 0, 0, 7, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            )],
        );
        damaged(&bytes, "a cell past the end of its page");
        let mut cell = vec![0, 0, 0, 7];
        cell.extend([0xff; 9]);
        let bytes = page(5, &[(499, &cell)]);
        let table = Page::parse(TWO, &bytes).unwrap();
        table.check().unwrap();
        assert_eq!(table.right().unwrap().get(), 9);
        let child = PageNumber::new(7).unwrap();
        assert_eq!(table.cell(0), Ok(Cell::TableInterior { child, rowid: -1 }));

        let bytes = page(2, &[(500, &[0, 0, 0, 7, 1, b'x'])]);
        let index = Page::parse(TWO, &bytes).unwrap();
        let payload = Payload {
            size: 1,
            local: b"x",
            overflow: None,
        };
        assert_eq!(index.cell(0), Ok(Cell::IndexInterior { child, payload }));
    }

    #[test]
    fn page_1_starts_after_the_file_header() {
        let mut bytes = vec![0xee; 512];
        bytes[100..108].copy_from_slice(&[13, 0, 0, 0, 0, 2, 0, 0]);
        let page = Page::parse(ONE, &bytes).unwrap();
        assert!(page.is_empty() && page.check().is_ok());
        assert!(Page::parse(TWO, &bytes).is_err());
    }

    #[test]
    fn a_content_start_of_0_means_65536() {
        let mut bytes = vec![0; 65536];
        bytes[0] = 10;
        assert_eq!(check(&bytes), Ok(()));
        bytes.pop();
        damaged(&bytes, "impossible start of a page's content");
    }

    #[test]
    fn local_sizes_from_the_format() {
        // By hand from "The B-tree page format", for 4096 usable bytes:
        // X = 4061 and 1002, M = 489.
        for (kind, size, expected) in [
            (Kind::TableLeaf, 4061, 4061),
            (Kind::TableLeaf, 4062, 489),
            (Kind::TableLeaf, 4581, 489),
            (Kind::TableLeaf, 4582, 490),
            (Kind::IndexLeaf, 1002, 1002),
            (Kind::IndexLeaf, 1003, 489),
            (Kind::IndexInterior, 4581 + 513, 1002),
            (Kind::IndexInterior, 4581 + 514, 489),
        ] {
            assert_eq!(local(kind, 4096, size), expected, "{kind:?} {size}");
        }
    }

    #[test]
    fn a_payload_with_overflow() {
        // 512 usable bytes: at most 477 here, at least 39.
        let mut cell = vec![0x83, 0x5e, 1];
        cell.extend([b'z'; 39]);
        cell.extend([0, 0, 0, 5]);
        let bytes = page(13, &[(400, &cell)]);
        check(&bytes).unwrap();
        let Ok(Cell::TableLeaf { payload, .. }) = Page::parse(TWO, &bytes).unwrap().cell(0) else {
            panic!();
        };
        assert_eq!((payload.size, payload.local.len()), (478, 39));
        assert_eq!(payload.overflow, PageNumber::new(5));
        for impossible in [0, 1] {
            *cell.last_mut().unwrap() = impossible;
            let bytes = page(13, &[(400, &cell)]);
            damaged(&bytes, "a reference to an impossible page");
        }
    }

    #[test]
    fn damaged_headers() {
        for size in [0, 7, 479, 65537] {
            damaged(&vec![13; size], "impossible size of a page");
        }
        damaged(&page(0, &[]), "not a B-tree page");
        let mut bytes = page(13, &[]);
        bytes[5..7].copy_from_slice(&513_u16.to_be_bytes());
        damaged(&bytes, "impossible start of a page's content");
        // More cells than fit before the content.
        let mut bytes = page(13, &[(500, &[1, 1, 1])]);
        bytes[4] = 255;
        damaged(&bytes, "impossible start of a page's content");
        let mut bytes = page(5, &[]);
        bytes[11] = 0;
        damaged(&bytes, "a reference to an impossible page");
    }

    #[test]
    fn damaged_cells() {
        let mut bytes = page(13, &[(500, &[1, 1, 1])]);
        bytes[8..10].copy_from_slice(&499_u16.to_be_bytes());
        damaged(&bytes, "a cell before its page's content");
        bytes[8..10].copy_from_slice(&600_u16.to_be_bytes());
        damaged(&bytes, "a cell past the end of its page");
        // Its bytes fit, but not the 4 every cell takes.
        damaged(
            &page(13, &[(509, &[1, 1, 1])]),
            "a cell past the end of its page",
        );
        damaged(
            &page(13, &[(500, &[60, 1])]),
            "a cell past the end of its page",
        );
        damaged(
            &page(13, &[(500, &[0x88, 0x80, 0x80, 0x80, 0, 1])]),
            "a payload larger than the format allows",
        );
        damaged(
            &page(13, &[(500, &[3, 1, 9, 9, 9]), (504, &[1, 1, 9])]),
            "overlapping content in a page",
        );
        // The same cell twice.
        damaged(
            &page(13, &[(500, &[1, 1, 9]), (500, &[1, 1, 9])]),
            "overlapping content in a page",
        );
    }

    #[test]
    fn free_blocks() {
        let with = |first: u16, blocks: &[(u16, u16, u16)]| {
            let mut bytes = page(13, &[(400, &[1, 1, 1])]);
            bytes[1..3].copy_from_slice(&first.to_be_bytes());
            for (at, next, size) in blocks {
                let at = usize::from(*at);
                bytes[at..at + 2].copy_from_slice(&next.to_be_bytes());
                bytes[at + 2..at + 4].copy_from_slice(&size.to_be_bytes());
            }
            bytes
        };
        check(&with(404, &[(404, 420, 10), (420, 0, 92)])).unwrap();
        damaged(&with(511, &[]), "a free block outside its page");
        damaged(
            &with(404, &[(404, 0, 3)]),
            "impossible size of a free block",
        );
        damaged(
            &with(404, &[(404, 0, 109)]),
            "impossible size of a free block",
        );
        let order = "free blocks out of order";
        damaged(&with(404, &[(404, 404, 4)]), order);
        damaged(&with(420, &[(420, 404, 4), (404, 420, 4)]), order);
        damaged(&with(404, &[(404, 411, 4), (411, 0, 4)]), order);
        damaged(&with(402, &[(402, 0, 8)]), "overlapping content in a page");
        // In front of the content.
        damaged(&with(300, &[(300, 0, 8)]), "overlapping content in a page");
    }

    #[test]
    fn overflow_and_freelist_pages() {
        let mut bytes = vec![0; 512];
        assert_eq!(overflow(&bytes), Ok((None, &[0; 508][..])));
        bytes[3] = 8;
        bytes[7] = 2;
        bytes[11] = 4;
        assert_eq!(overflow(&bytes).unwrap().0, PageNumber::new(8));
        let trunk = Trunk::parse(&bytes).unwrap();
        assert_eq!(trunk.next, PageNumber::new(8));
        let leaves: Vec<_> = trunk.leaves().collect();
        assert_eq!(leaves[0].unwrap().get(), 4);
        assert!(leaves[1].is_err() && leaves.len() == 2);
        bytes[7] = 126;
        assert_eq!(Trunk::parse(&bytes).unwrap().leaves().len(), 126);
        bytes[7] = 127;
        assert!(Trunk::parse(&bytes).is_err());
        bytes[4] = 0xff;
        assert!(Trunk::parse(&bytes).is_err());
        bytes[3] = 1;
        assert!(overflow(&bytes).is_err() && overflow(&[1]).is_err());
    }

    #[test]
    fn the_lock_byte_page() {
        assert_eq!(lock_byte_page(4096), PageNumber::new(262_145));
        assert_eq!(lock_byte_page(65536), PageNumber::new(16385));
        assert_eq!(lock_byte_page(0), None);
    }

    /// The cells of a page, and that it is sound and has no gaps but the one.
    fn contents(number: PageNumber, bytes: &[u8], tidy: bool) -> Vec<Item<'static>> {
        let page = Page::parse(number, bytes).unwrap();
        let stray = page.check().unwrap();
        assert!(!tidy || stray == 0);
        let items: Vec<_> = (0..page.len())
            .map(|index| page.item(index).unwrap().into_owned())
            .collect();
        if tidy {
            let used: usize = items.iter().map(Item::space).sum();
            assert_eq!(page.gap() + used, page.kind().room(number, bytes.len()));
            // Nothing is left of what was removed.
            let gap = &bytes[page.pointers_end()..page.content];
            assert!(gap.iter().all(|byte| *byte == 0));
            for (index, item) in items.iter().enumerate() {
                assert_eq!(page.space(index).unwrap(), item.space());
            }
        }
        items
    }

    #[test]
    fn one_cell_changed_in_place() {
        let mut next = 5_u32;
        let mut random = |below: usize| {
            next = next.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (next >> 16) as usize % below
        };
        let (mut done, mut refused) = (0, 0);
        for (number, size, kind) in [
            (1, 512, Kind::TableLeaf),
            (2, 512, Kind::TableLeaf),
            (2, 4096, Kind::IndexLeaf),
            (2, 512, Kind::IndexInterior),
            (3, 65536, Kind::TableLeaf),
        ] {
            let number = PageNumber::new(number).unwrap();
            let interior = kind.is_interior();
            let right = interior.then_some(PageNumber::new(9).unwrap());
            let mut bytes = vec![0; size];
            write_page(number, &mut bytes, kind, &[], right).unwrap();
            let file = bytes[..if number.get() == 1 { 100 } else { 0 }].to_vec();
            let mut model: Vec<Item<'static>> = Vec::new();
            for _ in 0..3000 {
                let replace = !model.is_empty() && random(2) == 0;
                let index = random(model.len() + usize::from(!replace));
                let item = (!replace || random(2) == 0).then(|| {
                    // Some so short that they are filled up.
                    let most = if random(4) == 0 { 2 } else { 60 };
                    let local = vec![u8::try_from(random(256)).unwrap(); random(most)];
                    let rowid =
                        (kind == Kind::TableLeaf).then_some(i64::try_from(random(300)).unwrap());
                    let mut item =
                        Item::entry(rowid, u32::try_from(local.len()).unwrap(), &local, None);
                    item.child = interior.then_some(PageNumber::new(7).unwrap());
                    item
                });
                let page = Page::parse(number, &bytes).unwrap();
                if !page.can_edit(index, replace, item.as_ref()).unwrap() {
                    let old = if replace { model[index].space() } else { 0 };
                    assert!(item.as_ref().unwrap().space() > page.gap() + old);
                    let before = bytes.clone();
                    assert!(edit_page(number, &mut bytes, index, replace, item.as_ref()).is_err());
                    assert_eq!(bytes, before);
                    refused += 1;
                    continue;
                }
                edit_page(number, &mut bytes, index, replace, item.as_ref()).unwrap();
                model.splice(index..index + usize::from(replace), item);
                assert_eq!(contents(number, &bytes, true), model);
                assert_eq!(Page::parse(number, &bytes).unwrap().right(), right);
                assert_eq!(&bytes[..file.len()], file);
                done += 1;
            }
        }
        assert!(done > 5000 && refused > 500, "{done} {refused}");
    }

    #[test]
    fn what_fills_up_a_short_cell_is_zero() {
        let number = PageNumber::new(2).unwrap();
        let mut bytes = vec![0; 512];
        let long = Item::entry(None, 3, &[7; 3], None);
        let short = Item::entry(None, 1, &[8], None);
        assert_eq!(long.space(), short.space());
        write_page(number, &mut bytes, Kind::IndexLeaf, &[long], None).unwrap();
        edit_page(number, &mut bytes, 0, true, Some(&short)).unwrap();
        assert_eq!(bytes[508..], [1, 8, 0, 0]);
    }

    #[test]
    fn free_blocks_are_not_run_over() {
        let number = PageNumber::new(2).unwrap();
        let row = |id, size| Item::entry(Some(id), size, &vec![1; size as usize], None);
        let mut bytes = vec![0; 512];
        let rows = [row(1, 20), row(2, 20), row(3, 20)];
        write_page(number, &mut bytes, Kind::TableLeaf, &rows, None).unwrap();
        // As SQLite removes the second: its 22 bytes are now a free block.
        let at = 512 - 44;
        bytes[at..at + 4].copy_from_slice(&[0, 0, 0, 22]);
        bytes.copy_within(12..14, 10);
        bytes[4] = 2;
        put_u16(&mut bytes, 1, at).unwrap();
        assert_eq!(contents(number, &bytes, false).len(), 2);
        let page = Page::parse(number, &bytes).unwrap();
        assert!(!page.can_edit(0, true, None).unwrap());
        assert!(!page.can_edit(0, true, Some(&row(1, 5))).unwrap());
        assert!(
            !page.can_edit(3, false, Some(&row(1, 5))).unwrap(),
            "no such place"
        );
        assert!(page.can_edit(9, true, None).is_err());
        // Adding one is safe, and so is another of the same size.
        edit_page(number, &mut bytes, 2, false, Some(&row(4, 5))).unwrap();
        edit_page(number, &mut bytes, 1, true, Some(&row(9, 20))).unwrap();
        assert_eq!(
            contents(number, &bytes, false),
            [row(1, 20), row(9, 20), row(4, 5)]
        );
        let wrong = Item::separator(PageNumber::new(5).unwrap(), 1);
        assert!(edit_page(number, &mut bytes, 0, false, Some(&wrong)).is_err());
    }
}
