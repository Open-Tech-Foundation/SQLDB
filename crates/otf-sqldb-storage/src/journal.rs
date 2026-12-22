use otf_sqldb_format::{
    Error as FormatError, JournalHeader, PageNumber, SUPER_JOURNAL_TAIL, lock_byte_page,
    names_super_journal,
};

use crate::log::to_u64;
use crate::reader::page_offset;
use crate::{Error, Result, Role, Storage};

/// Whether a transaction in rollback mode was cut short. Finished with, a
/// journal is removed, emptied or starts with zeros.
pub(crate) fn is_hot(storage: &impl Storage) -> Result<bool> {
    let mut first = [0];
    storage.read(Role::Journal, 0, &mut first)?;
    Ok(first != [0])
}

/// Undoes a transaction that was cut short, by SQLite's rules: puts back the
/// pages its journal holds, up to the first that is not whole. The database was
/// not changed before those were synced. Needs the exclusive lock.
pub(crate) fn roll_back(storage: &impl Storage) -> Result<()> {
    if !is_hot(storage)? {
        return Ok(());
    }
    let size = storage.size(Role::Journal)?.unwrap_or(0);
    let mut tail = [0; SUPER_JOURNAL_TAIL];
    let start = size.saturating_sub(to_u64(tail.len()));
    let count = storage.read(Role::Journal, start, &mut tail)?;
    if names_super_journal(tail.get(..count).unwrap_or_default()) {
        return Err(Error::Unsupported(
            "undoing a transaction over several files: open the file with SQLite first",
        ));
    }
    // The program may have died before it synced. The journal must not be lost
    // once this has begun to write.
    storage.sync(Role::Journal)?;
    put_back(storage, size)?;
    storage.sync(Role::Database)?;
    // Only now, and for good: it must not be applied to a later state.
    storage.remove(Role::Journal)?;
    storage.sync(Role::Journal)
}

fn put_back(storage: &impl Storage, size: u64) -> Result<()> {
    let mut at = 0_u64;
    let mut sizes = None;
    // What the first header says, for all of them.
    let mut pages = 0;
    let mut bytes = Vec::new();
    loop {
        let mut start = [0; JournalHeader::SIZE];
        let count = storage.read(Role::Journal, at, &mut start)?;
        let header = JournalHeader::parse(start.get(..count).unwrap_or_default());
        let Some(header) = header else {
            return Ok(());
        };
        let first = sizes.is_none();
        let (sector, page_size) = match sizes {
            Some(sizes) => sizes,
            None => match header.sizes() {
                Some((sector, Some(page_size))) => (sector, page_size),
                Some((sector, None)) => (sector, database_page_size(storage)?),
                None => return Ok(()),
            },
        };
        sizes = Some((sector, page_size));
        at = at.saturating_add(sector.into());
        if at > size {
            return Ok(());
        }
        if first {
            pages = header.pages;
            let whole = u64::from(pages).saturating_mul(page_size.into());
            if storage.size(Role::Database)? != Some(whole) {
                storage.truncate(Role::Database, whole)?;
            }
            let record = usize::try_from(page_size).unwrap_or_default();
            bytes = vec![0; record.saturating_add(8)];
        }
        let mut left = header.records.unwrap_or(u32::MAX);
        while left > 0 {
            left = left.saturating_sub(1);
            if storage.read(Role::Journal, at, &mut bytes)? < bytes.len() {
                return Ok(());
            }
            at = at.saturating_add(to_u64(bytes.len()));
            let Some((number, rest)) = bytes.split_first_chunk() else {
                return Ok(());
            };
            let Some((page, checksum)) = rest.split_last_chunk() else {
                return Ok(());
            };
            let number = PageNumber::new(u32::from_be_bytes(*number));
            let Some(number) = number.filter(|number| lock_byte_page(page_size) != Some(*number))
            else {
                return Ok(());
            };
            // One that the transaction added.
            if number.get() > pages {
                continue;
            }
            if header.checksum(page) != u32::from_be_bytes(*checksum) {
                return Ok(());
            }
            storage.write(Role::Database, page_offset(number, page_size), page)?;
        }
        at = at.next_multiple_of(sector.into());
    }
}

/// What the database file says, for a journal that does not.
fn database_page_size(storage: &impl Storage) -> Result<u32> {
    let mut bytes = [0; 2];
    storage.read(Role::Database, 16, &mut bytes)?;
    match u16::from_be_bytes(bytes) {
        1 => Ok(65536),
        size if size >= 512 && size.is_power_of_two() => Ok(size.into()),
        _ => Err(Error::Page(
            1,
            FormatError::NotADatabase("impossible page size"),
        )),
    }
}
