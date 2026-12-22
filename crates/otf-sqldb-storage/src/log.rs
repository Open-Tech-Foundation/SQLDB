use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use otf_sqldb_format::{Checksum, Error as FormatError, Frame, PageNumber, WalHeader};

use crate::{Error, Result, Role, Storage};

/// Which versions of which pages the WAL holds.
///
/// Every version has a number that is never used again while the database is
/// open: where its page is in the WAL, plus `base`, which grows each time the
/// WAL starts again. 0 stands for the version in the database file.
#[derive(Debug, Default)]
pub(crate) struct Wal {
    base: u64,
    /// The versions of each page, rising.
    versions: RwLock<BTreeMap<PageNumber, Vec<u64>>>,
}

impl Wal {
    pub(crate) fn new(base: u64) -> Self {
        Self {
            base,
            versions: RwLock::default(),
        }
    }

    /// The number of what is at this byte of the WAL.
    pub(crate) fn version(&self, at: u64) -> u64 {
        self.base.saturating_add(at)
    }

    /// Where a version is in the WAL.
    pub(crate) fn place(&self, version: u64) -> u64 {
        version.saturating_sub(self.base)
    }

    /// The newest version of a page before `end`, if there is one.
    pub(crate) fn find(&self, page: PageNumber, end: u64) -> Option<u64> {
        let versions = self.versions.read().unwrap_or_else(PoisonError::into_inner);
        let versions = versions.get(&page)?;
        let count = versions.partition_point(|version| *version < end);
        versions.get(count.checked_sub(1)?).copied()
    }

    /// Adds pages by where they are in the WAL.
    pub(crate) fn add(&self, pages: impl IntoIterator<Item = (PageNumber, u64)>) {
        let mut versions = self
            .versions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for (page, at) in pages {
            versions.entry(page).or_default().push(self.version(at));
        }
    }

    /// The newest version of each page, in the order of the pages.
    pub(crate) fn newest(&self) -> Vec<(PageNumber, u64)> {
        let versions = self.versions.read().unwrap_or_else(PoisonError::into_inner);
        let newest = versions
            .iter()
            .filter_map(|(page, versions)| Some((*page, *versions.last()?)));
        newest.collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        let versions = self.versions.read().unwrap_or_else(PoisonError::into_inner);
        versions.is_empty()
    }
}

/// What a WAL holds up to its last valid commit.
#[derive(Debug)]
pub(crate) struct Log {
    /// Its page size need not be the database's: that is for the reader to
    /// check.
    pub(crate) header: WalHeader,
    /// The size of the database in pages, as of that commit.
    pub(crate) pages: u32,
    pub(crate) wal: Wal,
    /// Where that commit ends.
    pub(crate) end: u64,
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
        let whole = |error| Error::Page(1, error);
        let Some(header) = read_header(storage)? else {
            return Ok(None);
        };
        let size = usize::try_from(header.page_size)
            .ok()
            .and_then(|size| size.checked_add(Frame::HEADER))
            .ok_or_else(|| whole(FormatError::Corrupt("impossible size of a page")))?;
        let mut bytes = vec![0; size];
        let mut at = to_u64(WalHeader::SIZE);
        let mut checksum: Checksum = header.checksum;
        let wal = Wal::default();
        // Pages of a transaction whose commit has not been seen yet.
        let mut waiting = Vec::new();
        let mut last = None;
        while storage.read(Role::Wal, at, &mut bytes)? == size {
            let Some(frame) = header.frame(checksum, &bytes) else {
                break;
            };
            checksum = frame.checksum;
            waiting.push((frame.page, at.saturating_add(to_u64(Frame::HEADER))));
            at = at.saturating_add(to_u64(size));
            if let Some(count) = frame.commit {
                wal.add(waiting.drain(..));
                last = Some((count.get(), at));
            }
        }
        Ok(last.map(|(pages, end)| Self {
            header,
            pages,
            wal,
            end,
        }))
    }
}

/// The WAL's header, if it has a valid one.
pub(crate) fn read_header(storage: &impl Storage) -> Result<Option<WalHeader>> {
    let mut start = [0; WalHeader::SIZE];
    let count = storage.read(Role::Wal, 0, &mut start)?;
    WalHeader::parse(start.get(..count).unwrap_or_default()).map_err(|error| Error::Page(1, error))
}

pub(crate) fn to_u64(size: usize) -> u64 {
    u64::try_from(size).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_of_a_page() {
        let page = |number| PageNumber::new(number).unwrap();
        let wal = Wal::new(1000);
        assert!(wal.is_empty());
        wal.add([(page(3), 56), (page(1), 100), (page(3), 200)]);
        assert_eq!(wal.find(page(3), 1056), None);
        assert_eq!(wal.find(page(3), 1057), Some(1056));
        assert_eq!(wal.find(page(3), 1200), Some(1056));
        assert_eq!(wal.find(page(3), u64::MAX), Some(1200));
        assert_eq!(wal.find(page(2), u64::MAX), None);
        assert_eq!(wal.newest(), [(page(1), 1100), (page(3), 1200)]);
        assert_eq!(wal.place(1200), 200);
    }
}
