use std::collections::BTreeMap;

use otf_sqldb_format::{Checksum, Error as FormatError, Frame, PageNumber, WalHeader};

use crate::{Error, Result, Role, Storage};

/// What a WAL holds up to its last valid commit.
#[derive(Debug)]
pub(crate) struct Log {
    /// The size of its pages. Whether that is the database's is for the reader
    /// to check.
    pub(crate) page_size: u32,
    /// The size of the database in pages, as of that commit.
    pub(crate) pages: u32,
    /// Where the newest version of each page starts.
    newest: BTreeMap<PageNumber, u64>,
}

impl Log {
    /// Reads the WAL from its start to the first frame that is not valid there.
    /// `None` when no transaction in it was committed: then the database file
    /// holds everything.
    ///
    /// # Errors
    ///
    /// When it cannot be read, or is of an unknown version.
    pub(crate) fn read(storage: &impl Storage) -> Result<Option<Self>> {
        let mut start = [0; WalHeader::SIZE];
        let count = storage.read(Role::Wal, 0, &mut start)?;
        let bytes = start.get(..count).unwrap_or_default();
        let whole = |error| Error::Page(1, error);
        let Some(header) = WalHeader::parse(bytes).map_err(whole)? else {
            return Ok(None);
        };
        let size = usize::try_from(header.page_size)
            .ok()
            .and_then(|size| size.checked_add(Frame::HEADER))
            .ok_or_else(|| whole(FormatError::Corrupt("impossible size of a page")))?;
        let mut bytes = vec![0; size];
        let mut at = to_u64(WalHeader::SIZE);
        let mut checksum: Checksum = header.checksum;
        let mut newest = BTreeMap::new();
        // Pages of a transaction whose commit has not been seen yet.
        let mut waiting = Vec::new();
        let mut pages = None;
        while storage.read(Role::Wal, at, &mut bytes)? == size {
            let Some(frame) = header.frame(checksum, &bytes) else {
                break;
            };
            checksum = frame.checksum;
            waiting.push((frame.page, at.saturating_add(to_u64(Frame::HEADER))));
            if let Some(count) = frame.commit {
                newest.extend(waiting.drain(..));
                pages = Some(count.get());
            }
            at = at.saturating_add(to_u64(size));
        }
        Ok(pages.map(|pages| Self {
            page_size: header.page_size,
            pages,
            newest,
        }))
    }

    /// Where in the WAL the newest version of a page starts, if it is there.
    pub(crate) fn find(&self, page: PageNumber) -> Option<u64> {
        self.newest.get(&page).copied()
    }
}

fn to_u64(size: usize) -> u64 {
    u64::try_from(size).unwrap_or(u64::MAX)
}
