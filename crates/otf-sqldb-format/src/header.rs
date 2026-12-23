use crate::bytes::{put_u16, put_u32, u8_at, u16_at, u32_at};
use crate::error::{Error, Result};
use crate::page::{Kind, PageNumber, write_page};

/// The version of SQLite whose behaviour is followed, as files say it.
const SQLITE_VERSION: u32 = 3_055_000;

/// The first 100 bytes of a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// A power of two from 512 to 65536.
    pub page_size: u32,
    /// Bytes at the end of every page that hold no database content.
    pub reserved: u8,
    /// Whether the file is in WAL mode.
    pub wal: bool,
    /// Counts transactions, outside WAL mode.
    pub change_counter: u32,
    /// The size in pages, or `None` when an old program left it out of date.
    /// Then it follows from the size of the file.
    pub pages: Option<u32>,
    /// First trunk page of the freelist, or 0.
    pub first_trunk: u32,
    /// How many pages the freelist has.
    pub free_pages: u32,
    /// Changes with the schema.
    pub schema_cookie: u32,
    /// 1 to 4, or 0 before the first table.
    pub schema_format: u32,
    /// The suggested cache size, as `PRAGMA default_cache_size` stored it.
    pub default_cache_size: u32,
    /// Not 0 in a file with `auto_vacuum`: its largest root page.
    pub largest_root: u32,
    /// `PRAGMA user_version`.
    pub user_version: u32,
    /// Whether vacuuming is incremental, in a file with `auto_vacuum`.
    pub incremental_vacuum: bool,
    /// `PRAGMA application_id`.
    pub application_id: u32,
    /// The SQLite version that wrote last, such as 3055000.
    pub sqlite_version: u32,
    /// Higher than 2 when only a newer program may write.
    write_version: u8,
}

/// Why a file that can be read must not be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReadOnly {
    /// A newer program marked it so.
    WriteVersion,
    /// `auto_vacuum` or `incremental_vacuum` is on.
    AutoVacuum,
    /// Schema format 1, 2 or 3.
    SchemaFormat,
}

impl Header {
    /// Its size in bytes.
    pub const SIZE: usize = 100;

    /// Reads the start of a file.
    ///
    /// # Errors
    ///
    /// When it is not a database, or one that is not supported.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let bytes = bytes
            .first_chunk::<{ Self::SIZE }>()
            .ok_or(Error::NotADatabase("shorter than its header"))?;
        if !bytes.starts_with(b"SQLite format 3\0") {
            return Err(Error::NotADatabase("it does not start as SQLite files do"));
        }
        let short = Error::NotADatabase("shorter than its header");
        let byte = |at| u8_at(bytes, at).ok_or(short);
        let number = |at| u32_at(bytes, at).ok_or(short);

        let page_size = match u16_at(bytes, 16).ok_or(short)? {
            1 => 65536,
            size if size >= 512 && size.is_power_of_two() => u32::from(size),
            _ => return Err(Error::NotADatabase("impossible page size")),
        };
        let reserved = byte(20)?;
        if page_size.saturating_sub(u32::from(reserved)) < 480 {
            return Err(Error::NotADatabase("too few usable bytes in a page"));
        }
        if (byte(21)?, byte(22)?, byte(23)?) != (64, 32, 32) {
            return Err(Error::NotADatabase("impossible payload fractions"));
        }
        let read_version = byte(19)?;
        if read_version > 2 {
            return Err(Error::Unsupported("a file for newer versions of SQLite"));
        }
        let schema_format = number(44)?;
        if schema_format > 4 {
            return Err(Error::Unsupported("a schema format above 4"));
        }
        match number(56)? {
            // 0 before the first table.
            0 | 1 => {}
            2 | 3 => return Err(Error::Unsupported("UTF-16 text")),
            _ => return Err(Error::Corrupt("unknown text encoding")),
        }
        let change_counter = number(24)?;
        let pages = number(28)?;
        let known = pages != 0 && change_counter == number(92)?;
        Ok(Self {
            page_size,
            reserved,
            wal: read_version == 2,
            change_counter,
            pages: known.then_some(pages),
            first_trunk: number(32)?,
            free_pages: number(36)?,
            schema_cookie: number(40)?,
            schema_format,
            default_cache_size: number(48)?,
            largest_root: number(52)?,
            user_version: number(60)?,
            incremental_vacuum: number(64)? != 0,
            application_id: number(68)?,
            sqlite_version: number(96)?,
            write_version: byte(18)?,
        })
    }

    /// Page 1 of a new database without tables: in WAL mode, with UTF-8 text and
    /// schema format 4. `page_size` must be one that is allowed.
    ///
    /// # Errors
    ///
    /// When it is not.
    pub fn new_database(page_size: u32) -> Result<Vec<u8>> {
        let wrong = Error::NotADatabase("impossible page size");
        let size = usize::try_from(page_size).map_err(|_| wrong)?;
        let mut page = vec![0; size];
        let start = page.first_chunk_mut::<{ Self::SIZE }>().ok_or(wrong)?;
        for (place, byte) in start.iter_mut().zip(b"SQLite format 3\0") {
            *place = *byte;
        }
        let stored = if size == 65536 { 1 } else { size };
        put_u16(start, 16, stored).ok_or(wrong)?;
        // Versions, reserved bytes and payload fractions.
        put_u32(start, 18, 0x0202_0040).ok_or(wrong)?;
        put_u16(start, 22, 0x2020).ok_or(wrong)?;
        for (at, value) in [
            (24, 1),
            (28, 1),
            (44, 4),
            (56, 1),
            (92, 1),
            (96, SQLITE_VERSION),
        ] {
            put_u32(start, at, value).ok_or(wrong)?;
        }
        Self::parse(start)?;
        write_page(PageNumber::MIN, &mut page, Kind::TableLeaf, &[], None)?;
        Ok(page)
    }

    /// Records in page 1 that a transaction changed the database: its size, the
    /// freelist, that the size can be trusted, and that it is in WAL mode.
    ///
    /// # Errors
    ///
    /// When this is shorter than a header.
    ///
    /// See [`schema_changed`](Self::schema_changed) for a change of the schema.
    pub fn update(page: &mut [u8], pages: u32, first_trunk: u32, free_pages: u32) -> Result<()> {
        let short = Error::NotADatabase("shorter than its header");
        let counter = u32_at(page, 24).ok_or(short)?.wrapping_add(1);
        for (at, value) in [
            (24, counter),
            (28, pages),
            (32, first_trunk),
            (36, free_pages),
            (92, counter),
            (96, SQLITE_VERSION),
        ] {
            put_u32(page, at, value).ok_or(short)?;
        }
        put_u16(page, 18, 0x0202).ok_or(short)
    }

    /// Records in page 1 that the schema changed, so that whoever knows it reads it
    /// again. A file that never had a table gets schema format 4 and UTF-8 text.
    ///
    /// # Errors
    ///
    /// When this is shorter than a header.
    pub fn schema_changed(page: &mut [u8]) -> Result<()> {
        let short = Error::NotADatabase("shorter than its header");
        let cookie = u32_at(page, 40).ok_or(short)?.wrapping_add(1);
        put_u32(page, 40, cookie).ok_or(short)?;
        for (at, value) in [(44, 4), (56, 1)] {
            if u32_at(page, at).ok_or(short)? == 0 {
                put_u32(page, at, value).ok_or(short)?;
            }
        }
        Ok(())
    }

    /// The bytes of a page that hold database content: at least 480.
    #[must_use]
    pub fn usable(&self) -> u32 {
        self.page_size.saturating_sub(u32::from(self.reserved))
    }

    /// Why this file must not be written, if so.
    #[must_use]
    pub fn read_only(&self) -> Option<ReadOnly> {
        if self.write_version > 2 {
            Some(ReadOnly::WriteVersion)
        } else if self.largest_root != 0 {
            Some(ReadOnly::AutoVacuum)
        } else if (1..=3).contains(&self.schema_format) {
            Some(ReadOnly::SchemaFormat)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid() -> [u8; 100] {
        let mut bytes = [0; 100];
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
        bytes[16..24].copy_from_slice(&[16, 0, 1, 1, 0, 64, 32, 32]);
        bytes[24..28].copy_from_slice(&7_u32.to_be_bytes());
        bytes[28..32].copy_from_slice(&3_u32.to_be_bytes());
        bytes[47] = 4;
        bytes[59] = 1;
        bytes[92..96].copy_from_slice(&7_u32.to_be_bytes());
        bytes
    }

    /// The header with some bytes changed.
    fn with(changes: &[(usize, u8)]) -> Result<Header> {
        Header::parse(&with_bytes(changes))
    }

    fn with_bytes(changes: &[(usize, u8)]) -> [u8; 100] {
        let mut bytes = valid();
        for (at, byte) in changes {
            bytes[*at] = *byte;
        }
        bytes
    }

    #[test]
    fn a_new_database() {
        for bits in 9..=16 {
            let page = Header::new_database(1 << bits).unwrap();
            let header = Header::parse(&page).unwrap();
            assert_eq!((header.page_size, page.len()), (1 << bits, 1 << bits));
            assert!(header.wal && header.read_only().is_none());
            assert_eq!((header.pages, header.schema_format), (Some(1), 4));
            let page = crate::Page::parse(PageNumber::MIN, &page).unwrap();
            assert_eq!((page.check(), page.len()), (Ok(0), 0));
        }
        for size in [0, 1, 256, 1000, 1 << 17] {
            assert!(Header::new_database(size).is_err());
        }
    }

    #[test]
    fn an_updated_header() {
        let mut bytes = valid();
        Header::update(&mut bytes, 90, 4, 5).unwrap();
        let header = Header::parse(&bytes).unwrap();
        let expected = Header {
            change_counter: 8,
            pages: Some(90),
            first_trunk: 4,
            free_pages: 5,
            sqlite_version: SQLITE_VERSION,
            wal: true,
            write_version: 2,
            ..with(&[]).unwrap()
        };
        assert_eq!(header, expected);
        assert!(Header::update(&mut bytes[..99], 1, 0, 0).is_err());
        // The counter starts again after its last value.
        bytes[24..28].fill(0xff);
        Header::update(&mut bytes, 90, 0, 0).unwrap();
        assert_eq!(Header::parse(&bytes).unwrap().change_counter, 0);
    }

    #[test]
    fn a_changed_schema() {
        let mut bytes = with_bytes(&[(47, 0), (59, 0)]);
        Header::schema_changed(&mut bytes).unwrap();
        let header = Header::parse(&bytes).unwrap();
        assert_eq!((header.schema_cookie, header.schema_format), (1, 4));
        assert_eq!(bytes[56..60], [0, 0, 0, 1]);
        // What a file already has stays.
        let mut bytes = with_bytes(&[(47, 3)]);
        bytes[40..44].fill(0xff);
        Header::schema_changed(&mut bytes).unwrap();
        let header = Header::parse(&bytes).unwrap();
        assert_eq!((header.schema_cookie, header.schema_format), (0, 3));
        assert!(Header::schema_changed(&mut bytes[..50]).is_err());
    }

    #[test]
    fn a_usual_header() {
        let header = with(&[]).unwrap();
        assert_eq!((header.page_size, header.usable()), (4096, 4096));
        assert_eq!((header.pages, header.wal), (Some(3), false));
        assert_eq!((header.schema_format, header.read_only()), (4, None));
        assert!(with(&[(18, 2), (19, 2)]).unwrap().wal);
    }

    #[test]
    fn page_sizes() {
        for shift in 9..16 {
            let [high, low] = (1_u16 << shift).to_be_bytes();
            let header = with(&[(16, high), (17, low)]).unwrap();
            assert_eq!(header.page_size, 1 << shift);
        }
        assert_eq!(with(&[(16, 0), (17, 1)]).unwrap().page_size, 65536);
        for (high, low) in [(0, 0), (0, 2), (1, 0), (16, 1), (24, 0), (255, 255)] {
            let error = with(&[(16, high), (17, low)]).unwrap_err();
            assert_eq!(error, Error::NotADatabase("impossible page size"));
        }
    }

    #[test]
    fn at_least_480_usable_bytes() {
        assert_eq!(with(&[(16, 2), (20, 32)]).unwrap().usable(), 480);
        assert!(with(&[(16, 2), (20, 33)]).is_err());
        assert_eq!(with(&[(20, 255)]).unwrap().usable(), 3841);
    }

    #[test]
    fn an_outdated_size_is_not_used() {
        assert_eq!(with(&[(95, 8)]).unwrap().pages, None);
        assert_eq!(with(&[(31, 0)]).unwrap().pages, None);
    }

    #[test]
    fn what_is_not_a_database() {
        assert!(matches!(Header::parse(&[]), Err(Error::NotADatabase(_))));
        let short = Header::parse(&valid()[..99]);
        assert!(matches!(short, Err(Error::NotADatabase(_))));
        for at in [0, 15, 21, 22, 23] {
            let error = with(&[(at, 9)]).unwrap_err();
            assert!(matches!(error, Error::NotADatabase(_)), "{at}");
        }
    }

    #[test]
    fn what_is_not_supported() {
        for change in [(19, 3), (47, 5), (59, 2), (59, 3)] {
            let error = with(&[change]).unwrap_err();
            assert!(matches!(error, Error::Unsupported(_)), "{change:?}");
        }
        assert!(matches!(with(&[(59, 4)]), Err(Error::Corrupt(_))));
    }

    #[test]
    fn what_is_read_only() {
        let reason = |change| with(&[change]).unwrap().read_only();
        assert_eq!(reason((18, 3)), Some(ReadOnly::WriteVersion));
        assert_eq!(reason((55, 1)), Some(ReadOnly::AutoVacuum));
        assert_eq!(reason((47, 1)), Some(ReadOnly::SchemaFormat));
        assert_eq!(reason((47, 3)), Some(ReadOnly::SchemaFormat));
        // No table has been created yet.
        assert_eq!(reason((47, 0)), None);
    }
}
