use otf_sqldb_format::{Error as FormatError, Header, PageNumber, lock_byte_page};

use crate::cache::{Cache, PageRef};
use crate::cursor::Cursor;
use crate::log::Log;
use crate::{Error, Result, Role, Storage};

/// A database open for reading, as of its last commit when it was opened. That
/// may be in the WAL.
///
/// It takes no locks yet, so nobody may write to the database meanwhile.
#[derive(Debug)]
pub struct Reader<S> {
    storage: S,
    header: Header,
    pages: u32,
    log: Option<Log>,
    cache: Cache,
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
const CACHE: usize = 2 * 1024 * 1024;

/// Where the newest version of a page is. `at` is where the database has it.
fn locate(log: Option<&Log>, number: PageNumber, at: u64) -> (Role, u64) {
    log.and_then(|log| log.find(number))
        .map_or((Role::Database, at), |at| (Role::Wal, at))
}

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
        let mut first = [0];
        storage.read(Role::Journal, 0, &mut first)?;
        // Finished with, a journal is removed, emptied or starts with zeros.
        if first != [0] {
            return Err(Error::Unsupported("rolling back a journal yet"));
        }
        let log = Log::read(&storage)?;
        let mut bytes = [0; Header::SIZE];
        // The newest page 1: a checkpoint cut short can leave the file's torn.
        let (file, at) = locate(log.as_ref(), PageNumber::MIN, 0);
        let count = storage.read(file, at, &mut bytes)?;
        let whole = |error| Error::Page(1, error);
        let header = Header::parse(bytes.get(..count).unwrap_or_default()).map_err(whole)?;
        let held = if let Some(log) = &log {
            if log.page_size != header.page_size {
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
        let size = usize::try_from(header.page_size).unwrap_or(usize::MAX);
        Ok(Some(Self {
            cache: Cache::new(cache.checked_div(size).unwrap_or(0)),
            storage,
            header,
            pages,
            log,
        }))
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
        if let Some(page) = self.cache.get(number) {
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
        let before = u64::from(number.get()).saturating_sub(1);
        let at = before.saturating_mul(u64::from(size));
        let length = |bytes| usize::try_from(bytes).map_err(|_| wrong("impossible size of a page"));
        let usable = length(self.header.usable())?;
        let mut bytes = vec![0; length(size)?];
        let (file, at) = locate(self.log.as_ref(), number, at);
        // Only the reserved bytes may be missing, and then count as zeros.
        if self.storage.read(file, at, &mut bytes)? < usable {
            return Err(wrong("the page is cut short"));
        }
        Ok(self.cache.add(number, PageRef::new(bytes, usable)))
    }
}
