use std::sync::Arc;

use otf_sqldb_format::{Error as FormatError, Header, PageNumber, lock_byte_page};

use crate::cursor::{Cursor, Tree};
use crate::{Error, Result, Role, Storage};

/// A database open for reading.
///
/// It takes no locks yet, so nobody may write to the database meanwhile.
#[derive(Debug)]
pub struct Reader<S> {
    storage: S,
    header: Header,
    pages: u32,
}

impl<S: Storage> Reader<S> {
    /// Opens a database. `None` when it is empty: a file without a single byte
    /// is a database without tables.
    ///
    /// # Errors
    ///
    /// When it is not a database, is not supported, or needs recovery first.
    pub fn open(storage: S) -> Result<Option<Self>> {
        // Ignoring either would show an old or half-written state.
        if storage.size(Role::Wal)?.is_some_and(|size| size > 0) {
            return Err(Error::Unsupported("reading a WAL yet"));
        }
        let mut first = [0];
        storage.read(Role::Journal, 0, &mut first)?;
        // Finished with, a journal is removed, emptied or starts with zeros.
        if first != [0] {
            return Err(Error::Unsupported("rolling back a journal yet"));
        }
        let size = storage.size(Role::Database)?.unwrap_or(0);
        if size == 0 {
            return Ok(None);
        }
        let mut bytes = [0; Header::SIZE];
        let count = storage.read(Role::Database, 0, &mut bytes)?;
        let whole = |error| Error::Page(1, error);
        let header = Header::parse(bytes.get(..count).unwrap_or_default()).map_err(whole)?;
        let held = size.div_ceil(u64::from(header.page_size));
        let held = u32::try_from(held)
            .map_err(|_| whole(FormatError::Corrupt("more pages than the format allows")))?;
        let pages = header.pages.unwrap_or(held);
        if pages > held {
            return Err(whole(FormatError::Corrupt("the file is cut short")));
        }
        Ok(Some(Self {
            storage,
            header,
            pages,
        }))
    }

    /// The file's header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The size of the database in pages.
    pub fn pages(&self) -> u32 {
        self.pages
    }

    /// Reads a page, without its reserved bytes.
    ///
    /// # Errors
    ///
    /// When there is no such page, or it cannot be read.
    pub fn page(&self, number: PageNumber) -> Result<Arc<[u8]>> {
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
        let length = usize::try_from(self.header.usable())
            .map_err(|_| wrong("impossible size of a page"))?;
        let mut bytes = vec![0; length];
        if self.storage.read(Role::Database, at, &mut bytes)? < length {
            return Err(wrong("the page is cut short"));
        }
        Ok(bytes.into())
    }

    /// A cursor on the table whose tree starts at `root`. Page 1 is that of the
    /// schema.
    pub fn table(&self, root: PageNumber) -> Cursor<'_, S> {
        Cursor::new(self, root, Tree::Table)
    }

    /// A cursor on the index, or the `WITHOUT ROWID` table, at `root`.
    pub fn index(&self, root: PageNumber) -> Cursor<'_, S> {
        Cursor::new(self, root, Tree::Index)
    }
}
