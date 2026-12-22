use std::cell::RefCell;
use std::collections::BTreeMap;

use otf_sqldb_format::{Error as FormatError, PageNumber, lock_byte_page};

use crate::cache::PageRef;
use crate::cursor::Cursor;
use crate::set::PageSet;
use crate::{Error, Reader, Result, Source, Storage};

/// The largest page number SQLite allows.
const LAST_PAGE: u32 = u32::MAX - 1;

/// What a write transaction changes: copies of pages that only it sees, over the
/// state it began with. Nothing is written, so dropping it undoes everything.
///
/// It remembers which pages it read, so that a transaction that overlapped with
/// others can tell whether it acted on something they changed.
#[derive(Debug)]
pub struct Changes<'r, S> {
    base: &'r Reader<S>,
    changed: BTreeMap<PageNumber, PageRef>,
    /// The size of the database in pages, with those added.
    pages: u32,
    /// Pages of `base` whose content was looked at.
    read: RefCell<PageSet>,
    /// The freelist, as page 1 is to say it in the end.
    pub(crate) first_trunk: Option<PageNumber>,
    pub(crate) free_pages: u32,
    /// Whether a change was left half done.
    pub(crate) broken: bool,
}

impl<S: Storage> Reader<S> {
    /// Begins to change the database, in memory.
    ///
    /// # Errors
    ///
    /// When it is of a kind that can only be read.
    pub fn changes(&self) -> Result<Changes<'_, S>> {
        if let Some(why) = self.header().read_only() {
            return Err(Error::ReadOnly(why));
        }
        Ok(Changes {
            base: self,
            changed: BTreeMap::new(),
            pages: self.pages(),
            read: RefCell::default(),
            first_trunk: PageNumber::new(self.header().first_trunk),
            free_pages: self.header().free_pages,
            broken: false,
        })
    }
}

impl<'r, S: Storage> Changes<'r, S> {
    /// The usable bytes of a page, to be changed. They hold what the page has
    /// now.
    ///
    /// # Errors
    ///
    /// When there is no such page, or it cannot be read.
    pub fn change(&mut self, number: PageNumber) -> Result<&mut [u8]> {
        let page = match self.changed.remove(&number) {
            Some(page) => page,
            None => self.page(number)?,
        };
        Ok(self.changed.entry(number).or_insert(page).change())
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
            self.changed.remove(&number);
        }
        Ok(())
    }

    /// The changed pages in rising order, with their reserved bytes.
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

    /// A cursor on a table, as [`Reader::table`]. It sees the changes.
    pub fn table(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_table(self, root)
    }

    /// A cursor on an index, as [`Reader::index`]. It sees the changes.
    pub fn index(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_index(self, root)
    }
}

impl<S: Storage> Source for Changes<'_, S> {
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
        // Before the page is read: that there is none is an answer too.
        self.read.borrow_mut().add(number);
        self.base.page(number)
    }
}
