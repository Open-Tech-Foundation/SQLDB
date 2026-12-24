use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use otf_sqldb_format::{Error as FormatError, Frame, Header, PageNumber, lock_byte_page};

use crate::cache::{Cache, PageRef};
use crate::cursor::Cursor;
use crate::database::{Shared, Tail};
use crate::log::to_u64;
use crate::reader::in_pages;
use crate::savepoint::Layer;
use crate::set::PageSet;
use crate::{Error, Reader, Result, Role, Source, Storage};

/// The largest page number SQLite allows.
const LAST_PAGE: u32 = u32::MAX - 1;

/// What a write transaction changes: copies of pages that only it sees, over the
/// state it began with. Dropping it undoes everything.
///
/// In a [`Transaction`](crate::Transaction), changes that need too much memory
/// are moved to the WAL, where without a commit they do not count.
///
/// It remembers which pages it read, so that a transaction that overlapped with
/// others can tell whether it acted on something they changed.
#[derive(Debug)]
pub struct Changes<S> {
    base: Reader<S>,
    pub(crate) changed: BTreeMap<PageNumber, PageRef>,
    /// The size of the database in pages, with those added.
    pub(crate) pages: u32,
    /// Pages of `base` whose content was looked at.
    read: RefCell<PageSet>,
    /// The freelist, as page 1 is to say it in the end.
    pub(crate) first_trunk: Option<PageNumber>,
    pub(crate) free_pages: u32,
    /// Whether a change was left half done.
    pub(crate) broken: bool,
    /// Whether changes got lost on their way to the WAL, so that no savepoint
    /// helps.
    pub(crate) lost: bool,
    pub(crate) spill: Option<Spill>,
    /// The savepoints, the latest last.
    pub(crate) layers: Vec<Layer>,
}

/// Where the changes of a transaction go when there are too many, and in the
/// end.
#[derive(Debug)]
pub(crate) struct Spill {
    shared: Arc<Shared>,
    /// How many changed pages to keep in memory.
    limit: usize,
    /// After the last frame written. `None` before the first.
    pub(crate) tail: Option<Tail>,
    /// Before the first frame written.
    pub(crate) start: Option<Tail>,
    /// Whether any was written over, so that the checksums are wrong.
    pub(crate) overwritten: bool,
    /// Where the newest version of each page that was written is.
    pub(crate) written: BTreeMap<PageNumber, u64>,
    /// Pages that were written, or read back.
    cache: Cache,
}

/// How many bytes to write at once.
const BATCH: usize = 1 << 18;

impl Tail {
    /// Appends whole frames, and moves on past them.
    fn write(&mut self, storage: &impl Storage, bytes: &mut Vec<u8>) -> Result<()> {
        if !bytes.is_empty() {
            storage.write(Role::Wal, self.at, bytes)?;
            self.at = self.at.saturating_add(to_u64(bytes.len()));
            bytes.clear();
        }
        Ok(())
    }
}

/// Writes the frames from `tail` to `end` again with the right checksums. None
/// of them has a commit.
fn sum_again(storage: &impl Storage, mut tail: Tail, end: u64) -> Result<Tail> {
    let wrong = || {
        Error::Page(
            1,
            FormatError::Corrupt("the WAL changed while it was written"),
        )
    };
    let page_size = usize::try_from(tail.header.page_size).map_err(|_| wrong())?;
    let frame = page_size.saturating_add(Frame::HEADER);
    let most = BATCH.checked_div(frame).unwrap_or(0).max(1);
    let mut old = vec![0; most.saturating_mul(frame)];
    let mut bytes = Vec::with_capacity(old.len());
    while tail.at < end {
        let left = usize::try_from(end.saturating_sub(tail.at)).unwrap_or(usize::MAX);
        let part = old.get_mut(..left.min(most.saturating_mul(frame)));
        let part = part.ok_or_else(wrong)?;
        if storage.read(Role::Wal, tail.at, part)? < part.len() {
            return Err(wrong());
        }
        for frame in part.chunks(frame) {
            let (header, page) = frame.split_at_checked(Frame::HEADER).ok_or_else(wrong)?;
            let number = header.first_chunk().map(|bytes| u32::from_be_bytes(*bytes));
            let number = number.and_then(PageNumber::new).ok_or_else(wrong)?;
            tail.checksum = tail
                .header
                .write_frame(tail.checksum, number, None, page, &mut bytes);
        }
        tail.write(storage, &mut bytes)?;
    }
    Ok(tail)
}

impl<S: Storage> Reader<S> {
    /// Begins to change the database, in memory.
    ///
    /// # Errors
    ///
    /// When it is of a kind that can only be read.
    pub fn changes(&self) -> Result<Changes<S>> {
        if let Some(why) = self.header().read_only() {
            return Err(Error::ReadOnly(why));
        }
        Ok(Changes {
            base: self.clone(),
            changed: BTreeMap::new(),
            pages: self.pages(),
            read: RefCell::default(),
            first_trunk: PageNumber::new(self.header().first_trunk),
            free_pages: self.header().free_pages,
            broken: false,
            lost: false,
            spill: None,
            layers: Vec::new(),
        })
    }
}

impl<S: Storage> Changes<S> {
    /// The usable bytes of a page, to be changed. They hold what the page has
    /// now.
    ///
    /// # Errors
    ///
    /// When there is no such page, or it cannot be read.
    pub fn change(&mut self, number: PageNumber) -> Result<&mut [u8]> {
        self.remember(number);
        let page = match self.changed.remove(&number) {
            Some(page) => page,
            None => self.page(number)?,
        };
        Ok(self.changed.entry(number).or_insert(page).change())
    }

    /// Changes a page as `edit` does, given what it holds now.
    pub(crate) fn edit(
        &mut self,
        number: PageNumber,
        mut page: PageRef,
        edit: impl FnOnce(&mut [u8]) -> otf_sqldb_format::Result<()>,
    ) -> Result<()> {
        self.remember(number);
        // The other holder, so that it need not be copied.
        self.changed.remove(&number);
        page.edit(edit)
            .map_err(|error| Error::Page(number.get(), error))?;
        self.changed.insert(number, page);
        Ok(())
    }

    /// The usable bytes of a page whose content no longer matters, such as a
    /// free one: all zeros. The old content is not read, as a page that was
    /// freed in the transaction that added it was never written.
    ///
    /// # Errors
    ///
    /// When there is no such page.
    pub fn renew(&mut self, number: PageNumber) -> Result<&mut [u8]> {
        let wrong = |what| Error::Page(number.get(), FormatError::Corrupt(what));
        if number.get() > self.pages {
            return Err(wrong("a page past the end of the database"));
        }
        let header = self.base.header();
        if lock_byte_page(header.page_size) == Some(number) {
            return Err(wrong("the page kept free for locks is in use"));
        }
        let size = |bytes| usize::try_from(bytes).map_err(|_| wrong("impossible size of a page"));
        let page = PageRef::new(vec![0; size(header.page_size)?], size(header.usable())?);
        self.remember(number);
        self.changed.remove(&number);
        Ok(self.changed.entry(number).or_insert(page).change())
    }

    /// Adds a page of zeros at the end of the database.
    ///
    /// # Errors
    ///
    /// When the database cannot be larger.
    pub fn add(&mut self) -> Result<PageNumber> {
        let lock = lock_byte_page(self.base.header().page_size);
        let mut next = self.pages.saturating_add(1);
        if lock.is_some_and(|lock| lock.get() == next) {
            next = next.saturating_add(1);
        }
        let number = PageNumber::new(next)
            .filter(|_| next <= LAST_PAGE)
            .ok_or(Error::Full)?;
        self.pages = next;
        self.renew(number)?;
        Ok(number)
    }

    /// Drops the changes to a page that is now free, so that they need not be
    /// written. One that was added has to be, as the file ends after it.
    pub(crate) fn forget(&mut self, number: PageNumber) -> Result<()> {
        if number.get() > self.base.pages() {
            self.renew(number)?;
        } else {
            self.remember(number);
            self.changed.remove(&number);
        }
        Ok(())
    }

    /// Lets this move changed pages to the WAL, when they take more than `bytes`.
    pub(crate) fn may_spill(&mut self, shared: Arc<Shared>, bytes: usize) {
        let limit = in_pages(bytes, self.base.header().page_size).max(1);
        self.spill = Some(Spill {
            shared,
            limit,
            tail: None,
            start: None,
            overwritten: false,
            written: BTreeMap::new(),
            cache: Cache::new(limit),
        });
    }

    pub(crate) fn is_unchanged(&self) -> bool {
        let written = self.spill.as_ref().map(|spill| &spill.written);
        self.changed.is_empty() && written.is_none_or(BTreeMap::is_empty)
    }

    /// Moves the changed pages to the WAL if there are too many. After a
    /// savepoint only when there are far too many: it could not write over the
    /// frames from before, and one is set for each statement.
    pub(crate) fn spill_if_large(&mut self) -> Result<()> {
        self.spill_over(if self.layers.is_empty() { 1 } else { 2 })
    }

    /// Moves them if they take more than `times` as much as they may.
    pub(crate) fn spill_over(&mut self, times: usize) -> Result<()> {
        match &self.spill {
            Some(spill) if self.changed.len() > spill.limit.saturating_mul(times) => {
                let done = self.append(None);
                self.lost |= done.is_err();
                done
            }
            _ => Ok(()),
        }
    }

    /// Writes all changes to the WAL with a commit. Returns where it goes on,
    /// and where each page is.
    pub(crate) fn finish(&mut self) -> Result<(Tail, BTreeMap<PageNumber, u64>)> {
        let unready = Error::Unsupported("committing outside a transaction");
        self.layers.clear();
        let before = match &self.spill {
            Some(spill) => match &spill.tail {
                Some(tail) => tail.clone(),
                None => spill.shared.begin(&self.base.files().storage)?,
            },
            None => return Err(unready),
        };
        if let Some(spill) = &mut self.spill {
            spill.tail = Some(before.clone());
        }
        if let Err(error) = self.append(Some(self.pages)) {
            // The commit may be in the file all the same. If it cannot be cut
            // off, it is no longer known what the WAL holds.
            let storage = &self.base.files().storage;
            if let (Err(_), Some(spill)) = (storage.truncate(Role::Wal, before.at), &self.spill) {
                spill.shared.fail();
            }
            return Err(error);
        }
        let spill = self.spill.take();
        let spill = spill.and_then(|spill| Some((spill.tail?, spill.written)));
        spill.ok_or(unready)
    }

    /// Writes the changed pages to the WAL, and keeps them no longer. The last
    /// one ends the transaction if `commit` is the size of the database.
    ///
    /// A page that this transaction wrote before is written over its old frame,
    /// or the WAL would grow without end. Until the commit, no one reads these
    /// frames, so their checksums can wait for it. But a savepoint needs those
    /// from before it.
    fn append(&mut self, commit: Option<u32>) -> Result<()> {
        if !self.layers.is_empty() {
            for number in self.changed.keys().copied().collect::<Vec<_>>() {
                self.remember(number);
            }
        }
        let layer = self.layers.last().and_then(|layer| layer.tail.as_ref());
        let floor = layer.map_or(0, |tail| tail.at);
        let Some(spill) = &mut self.spill else {
            return Ok(());
        };
        let storage = &self.base.files().storage;
        let mut tail = match spill.tail.take() {
            Some(tail) => tail,
            None => spill.shared.begin(storage)?,
        };
        let start = spill.start.get_or_insert_with(|| tail.clone());
        let changed = std::mem::take(&mut self.changed);
        // The commit is marked on the last frame of all, so on a new one.
        let last = changed.last_key_value().map(|(number, _)| *number);
        let last = last.filter(|_| commit.is_some());
        let (old, new): (Vec<_>, Vec<_>) = changed.iter().partition(|(number, _)| {
            let written = spill.written.get(number);
            Some(**number) != last && written.is_some_and(|at| *at >= floor)
        });
        for (number, page) in old {
            if let Some(at) = spill.written.get(number) {
                storage.write(Role::Wal, *at, page.whole())?;
                spill.overwritten = true;
            }
        }
        if commit.is_some() && spill.overwritten {
            tail = sum_again(storage, start.clone(), tail.at)?;
        }

        let mut bytes = Vec::new();
        for (number, page) in new {
            let commit = commit.filter(|_| Some(*number) == last);
            let commit = commit.and_then(PageNumber::new);
            let at = to_u64(bytes.len().saturating_add(Frame::HEADER));
            let at = tail.at.saturating_add(at);
            tail.checksum =
                tail.header
                    .write_frame(tail.checksum, *number, commit, page.whole(), &mut bytes);
            spill.written.insert(*number, at);
            if bytes.len() >= BATCH {
                tail.write(storage, &mut bytes)?;
            }
        }
        tail.write(storage, &mut bytes)?;
        spill.tail = Some(tail);
        if commit.is_none() {
            // Most are soon wanted again.
            for (number, page) in changed {
                if let Some(at) = spill.written.get(&number) {
                    spill.cache.put((number, *at), page);
                }
            }
        }
        Ok(())
    }

    /// A page that was moved to the WAL.
    fn spilled(&self, number: PageNumber) -> Result<Option<PageRef>> {
        let Some(spill) = &self.spill else {
            return Ok(None);
        };
        let Some(at) = spill.written.get(&number) else {
            return Ok(None);
        };
        if let Some(page) = spill.cache.get((number, *at)) {
            return Ok(Some(page));
        }
        let wrong = |what| Error::Page(number.get(), FormatError::Corrupt(what));
        let header = self.base.header();
        let size = |bytes| usize::try_from(bytes).map_err(|_| wrong("impossible size of a page"));
        let mut bytes = vec![0; size(header.page_size)?];
        if self.base.files().storage.read(Role::Wal, *at, &mut bytes)? < bytes.len() {
            return Err(wrong("the page is cut short"));
        }
        let page = PageRef::new(bytes, size(header.usable())?);
        Ok(Some(spill.cache.add((number, *at), page)))
    }

    /// The changed pages in rising order, with their reserved bytes. In a
    /// transaction, only those not moved to the WAL.
    pub fn changed(&self) -> impl ExactSizeIterator<Item = (PageNumber, &[u8])> {
        self.changed
            .iter()
            .map(|(number, page)| (*number, page.whole()))
    }

    /// The pages whose content before this transaction was looked at.
    #[must_use]
    pub fn read(&self) -> Vec<PageNumber> {
        self.read.borrow().iter().collect()
    }

    /// The header, with the freelist as it is now.
    pub(crate) fn header(&self) -> Header {
        let mut header = self.base.header().clone();
        header.first_trunk = self.first_trunk.map_or(0, PageNumber::get);
        header.free_pages = self.free_pages;
        header
    }

    /// A cursor on a table, as [`Reader::table`]. It sees the changes.
    pub fn table(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_table(self, root)
    }

    /// A cursor on an index, as [`Reader::index`]. It sees the changes.
    pub fn index(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_index(self, root)
    }
}

impl<S: Storage> Source for Changes<S> {
    fn usable(&self) -> u32 {
        self.base.header().usable()
    }

    fn pages(&self) -> u32 {
        self.pages
    }

    fn page(&self, number: PageNumber) -> Result<PageRef> {
        if let Some(page) = self.changed.get(&number) {
            return Ok(page.clone());
        }
        if let Some(page) = self.spilled(number)? {
            return Ok(page);
        }
        // Before the page is read: that there is none is an answer too.
        self.read.borrow_mut().add(number);
        self.base.page(number)
    }
}
