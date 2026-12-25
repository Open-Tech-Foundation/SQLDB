use std::sync::Arc;

use otf_sqldb_format::{Error as FormatError, Header, PageNumber, lock_byte_page};

use crate::cache::{Cache, PageRef};
use crate::cursor::Cursor;
use crate::database::Lease;
use crate::journal::is_hot;
use crate::log::{Log, Wal};
use crate::{Error, Result, Role, Storage};

/// A database open for reading, as of its last commit when it was opened. That
/// may be in the WAL.
///
/// One from [`Database::read`](crate::Database::read) stays as it is while
/// others write. One opened by itself takes no locks and changes nothing, so
/// nobody may write to the database meanwhile.
#[derive(Debug)]
pub struct Reader<S> {
    files: Arc<Files<S>>,
    header: Header,
    pages: u32,
    view: Option<View>,
    lease: Option<Arc<Lease>>,
}

impl<S> Clone for Reader<S> {
    fn clone(&self) -> Self {
        Self {
            files: Arc::clone(&self.files),
            header: self.header.clone(),
            pages: self.pages,
            view: self.view.clone(),
            lease: self.lease.clone(),
        }
    }
}

/// The files of a database, and pages of them in memory.
#[derive(Debug)]
pub(crate) struct Files<S> {
    pub(crate) storage: S,
    pub(crate) cache: Cache,
}

impl<S> Files<S> {
    pub(crate) fn with_new_cache(self, cache: usize, header: &Header) -> Self {
        Self {
            storage: self.storage,
            cache: Cache::new(in_pages(cache, header.page_size)),
        }
    }
}

/// Which part of the WAL counts.
#[derive(Debug, Clone)]
pub(crate) struct View {
    pub(crate) wal: Arc<Wal>,
    /// Only versions before this one.
    pub(crate) end: u64,
}

/// How many pages these bytes are.
pub(crate) fn in_pages(bytes: usize, page_size: u32) -> usize {
    let size = usize::try_from(page_size).unwrap_or(usize::MAX);
    bytes.checked_div(size).unwrap_or(0)
}

/// Where the database file has a page.
pub(crate) fn page_offset(number: PageNumber, page_size: u32) -> u64 {
    let before = u64::from(number.get()).saturating_sub(1);
    before.saturating_mul(page_size.into())
}

/// Where cursors read pages from: a [`Reader`], or the
/// [`Changes`](crate::Changes) over one.
pub trait Source {
    /// The bytes of a page that hold database content.
    fn usable(&self) -> u32;

    /// The size of the database in pages.
    fn pages(&self) -> u32;

    /// Reads a page. Its B-tree structure is not checked.
    ///
    /// # Errors
    ///
    /// When there is no such page, or it cannot be read.
    fn page(&self, number: PageNumber) -> Result<PageRef>;
}

/// The memory for pages when none is given, as in SQLite.
pub(crate) const CACHE: usize = 2 * 1024 * 1024;

impl<S: Storage> Reader<S> {
    /// Opens a database. `None` when it is empty: a file without a single byte
    /// is a database without tables.
    ///
    /// # Errors
    ///
    /// When it is not a database, is not supported, or needs recovery first.
    pub fn open(storage: S) -> Result<Option<Self>> {
        Self::with_cache(storage, CACHE)
    }

    /// The same, keeping about `cache` bytes of pages in memory.
    ///
    /// # Errors
    ///
    /// As [`open`](Self::open).
    pub fn with_cache(storage: S, cache: usize) -> Result<Option<Self>> {
        let size = storage.size(Role::Database)?.unwrap_or(0);
        if size == 0 {
            // A WAL or journal next to it is a leftover, and holds nothing.
            return Ok(None);
        }
        if is_hot(&storage)? {
            return Err(Error::Unsupported(
                "reading a file with an unfinished transaction: open it for writing first",
            ));
        }
        let log = Log::read(&storage)?;
        let mut bytes = [0; Header::SIZE];
        // The newest page 1: a checkpoint cut short can leave the file's torn.
        let newest = log
            .as_ref()
            .and_then(|log| log.wal.find(PageNumber::MIN, u64::MAX));
        let (file, at) = newest.map_or((Role::Database, 0), |at| (Role::Wal, at));
        let count = storage.read(file, at, &mut bytes)?;
        let whole = |error| Error::Page(1, error);
        let header = Header::parse(bytes.get(..count).unwrap_or_default()).map_err(whole)?;
        let held = if let Some(log) = &log {
            // Page 1 in the WAL agrees with the WAL, also when that is of another
            // database. The file's own has a say as long as it can be read.
            let count = storage.read(Role::Database, 0, &mut bytes)?;
            let own = Header::parse(bytes.get(..count).unwrap_or_default());
            let own = own.map_or(header.page_size, |own| own.page_size);
            if [header.page_size, own] != [log.header.page_size; 2] {
                return Err(whole(FormatError::Corrupt(
                    "the WAL has pages of another size",
                )));
            }
            log.pages
        } else {
            let held = size.div_ceil(u64::from(header.page_size));
            u32::try_from(held)
                .map_err(|_| whole(FormatError::Corrupt("more pages than the format allows")))?
        };
        let pages = header.pages.unwrap_or(held);
        if pages > held {
            return Err(whole(FormatError::Corrupt("the file is cut short")));
        }
        let files = Files {
            storage,
            cache: Cache::new(in_pages(cache, header.page_size)),
        };
        let view = log.map(|log| View {
            wal: Arc::new(log.wal),
            end: log.end,
        });
        Ok(Some(Self::at(Arc::new(files), header, pages, view, None)))
    }

    pub(crate) fn at(
        files: Arc<Files<S>>,
        header: Header,
        pages: u32,
        view: Option<View>,
        lease: Option<Arc<Lease>>,
    ) -> Self {
        Self {
            files,
            header,
            pages,
            view,
            lease,
        }
    }

    /// What it is made of, unless someone else uses the files too.
    pub(crate) fn into_parts(self) -> Option<(Files<S>, Header, u32, Option<View>)> {
        let files = Arc::try_unwrap(self.files).ok()?;
        Some((files, self.header, self.pages, self.view))
    }

    pub(crate) fn files(&self) -> &Arc<Files<S>> {
        &self.files
    }

    /// Which commit this shows.
    pub(crate) fn end(&self) -> Option<u64> {
        self.view.as_ref().map(|view| view.end)
    }

    /// The file's header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// A cursor on the table whose tree starts at `root`. Page 1 is that of the
    /// schema.
    pub fn table(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_table(self, root)
    }

    /// A cursor on the index, or the `WITHOUT ROWID` table, at `root`.
    pub fn index(&self, root: PageNumber) -> Cursor<'_, Self> {
        Cursor::on_index(self, root)
    }
}

impl<S: Storage> Source for Reader<S> {
    fn usable(&self) -> u32 {
        self.header.usable()
    }

    fn pages(&self) -> u32 {
        self.pages
    }

    fn page(&self, number: PageNumber) -> Result<PageRef> {
        let view = self.view.as_ref();
        let found = view.and_then(|view| Some((view, view.wal.find(number, view.end)?)));
        let key = (number, found.map_or(0, |(_, version)| version));
        if let Some(page) = self.files.cache.get(key) {
            return Ok(page);
        }
        let wrong = |what| Error::Page(number.get(), FormatError::Corrupt(what));
        if number.get() > self.pages {
            return Err(wrong("a page past the end of the database"));
        }
        let size = self.header.page_size;
        if lock_byte_page(size) == Some(number) {
            return Err(wrong("the page kept free for locks is in use"));
        }
        let length = |bytes| usize::try_from(bytes).map_err(|_| wrong("impossible size of a page"));
        let usable = length(self.header.usable())?;
        let mut bytes = vec![0; length(size)?];
        let (file, at) = match found {
            Some((view, version)) => (Role::Wal, view.wal.place(version)),
            None => (Role::Database, page_offset(number, size)),
        };
        // Only the reserved bytes may be missing, and then count as zeros.
        if self.files.storage.read(file, at, &mut bytes)? < usable {
            return Err(wrong("the page is cut short"));
        }
        Ok(self.files.cache.add(key, PageRef::new(bytes, usable)))
    }
}
