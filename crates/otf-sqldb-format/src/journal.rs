use crate::bytes::{split, u32_at};

const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// The header of a part of a rollback journal. After it, at the next multiple of
/// the sector size, come records: a page number, the page as it was, and a
/// checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalHeader {
    /// How many records this part has. `None` when it is all that fit in the
    /// file, as a program that does not sync writes it.
    pub records: Option<u32>,
    /// Where each checksum starts from.
    pub nonce: u32,
    /// The size of the database in pages, before the transaction.
    pub pages: u32,
    sector_size: u32,
    page_size: u32,
}

impl JournalHeader {
    /// Its size in bytes, without what fills its sector.
    pub const SIZE: usize = 28;

    /// Reads one. `None` when there is none, which is where the journal ends.
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.first_chunk::<{ Self::SIZE }>()?;
        if !bytes.starts_with(&MAGIC) {
            return None;
        }
        let records = u32_at(bytes, 8)?;
        Some(Self {
            records: (records != u32::MAX).then_some(records),
            nonce: u32_at(bytes, 12)?,
            pages: u32_at(bytes, 16)?,
            sector_size: u32_at(bytes, 20)?,
            page_size: u32_at(bytes, 24)?,
        })
    }

    /// The sizes of a sector and of a page. Those of the first header hold for
    /// the whole journal. The size of a page is `None` in one from before SQLite
    /// 3.5.8, which means that of the database. The result is `None` when they
    /// are impossible: then the header was never written whole.
    #[must_use]
    pub fn sizes(&self) -> Option<(u32, Option<u32>)> {
        let possible = |size: u32, least| (least..=65536).contains(&size) && size.is_power_of_two();
        let page_size = Some(self.page_size).filter(|size| *size != 0);
        (possible(self.sector_size, 32) && page_size.is_none_or(|size| possible(size, 512)))
            .then_some((self.sector_size, page_size))
    }

    /// The checksum of a page. It covers one byte in 200, enough to find a page
    /// that was never written.
    #[must_use]
    pub fn checksum(&self, page: &[u8]) -> u32 {
        // Counted from the end, without the byte at 0.
        let bytes = page.iter().skip(1).rev().skip(199).step_by(200);
        bytes.fold(self.nonce, |sum, byte| sum.wrapping_add(u32::from(*byte)))
    }
}

/// The most bytes at the end of a journal that [`names_super_journal`] needs.
pub const SUPER_JOURNAL_TAIL: usize = 16 + 512;

/// Whether a journal, of which this is the end, names a super-journal. Then its
/// transaction is over several files, and whether it was committed depends on
/// that other file.
#[must_use]
pub fn names_super_journal(tail: &[u8]) -> bool {
    let named = || {
        let (rest, end) = split(tail, tail.len().checked_sub(16)?)?;
        let length = usize::try_from(u32_at(end, 0)?).ok()?;
        let (_, name) = split(rest, rest.len().checked_sub(length)?)?;
        let expected = u32_at(end, 4)?;
        // Old versions added the bytes as signed on some machines.
        let plain = name
            .iter()
            .fold(0_u32, |sum, byte| sum.wrapping_add(u32::from(*byte)));
        let signed = name.iter().fold(0_u32, |sum, byte| {
            sum.wrapping_add_signed(i32::from(byte.cast_signed()))
        });
        let valid = expected == plain || expected == signed;
        Some(end.ends_with(&MAGIC) && !name.is_empty() && valid)
    };
    named().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(records: u32, sector: u32, page: u32) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        for word in [records, 1000, 7, sector, page] {
            bytes.extend(word.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn headers() {
        let found = JournalHeader::parse(&header(3, 512, 4096)).unwrap();
        assert_eq!(
            (found.records, found.nonce, found.pages),
            (Some(3), 1000, 7)
        );
        assert_eq!(found.sizes(), Some((512, Some(4096))));
        let found = JournalHeader::parse(&header(u32::MAX, 65536, 0)).unwrap();
        assert_eq!((found.records, found.sizes()), (None, Some((65536, None))));
        for (sector, page) in [
            (16, 512),
            (0, 512),
            (131_072, 512),
            (513, 512),
            (512, 256),
            (512, 513),
            (512, 131_072),
        ] {
            let found = JournalHeader::parse(&header(0, sector, page)).unwrap();
            assert_eq!(found.sizes(), None, "{sector} {page}");
        }
        let bytes = header(0, 512, 512);
        assert_eq!(JournalHeader::parse(&bytes[..27]), None);
        for at in 0..8 {
            let mut bytes = bytes.clone();
            bytes[at] ^= 1;
            assert_eq!(JournalHeader::parse(&bytes), None);
        }
    }

    #[test]
    fn checksums() {
        let header = JournalHeader::parse(&header(0, 512, 1024)).unwrap();
        // 1024 - 200, and so on down to 24.
        for counted in [824, 624, 424, 224, 24] {
            for (at, expected) in [(counted, 1005), (counted + 1, 1000), (counted - 1, 1000)] {
                let mut page = [0; 1024];
                page[at] = 5;
                assert_eq!(header.checksum(&page), expected, "{at}");
            }
        }
        let mut page = vec![0; 600];
        page[0] = 5;
        assert_eq!(header.checksum(&page), 1000);
    }

    #[test]
    fn super_journals() {
        let tail = |name: &[u8], length: usize, sum: u32| {
            let length = u32::try_from(length).unwrap();
            [
                &[1, 2, 3],
                name,
                &length.to_be_bytes(),
                &sum.to_be_bytes(),
                &MAGIC,
            ]
            .concat()
        };
        assert!(names_super_journal(&tail(b"abc", 3, 294)));
        assert!(names_super_journal(&tail(&[0xff, 2], 2, 257)));
        assert!(names_super_journal(&tail(&[0xff, 2], 2, 1)));
        assert!(!names_super_journal(&tail(b"abc", 3, 295)));
        assert!(!names_super_journal(&tail(b"", 0, 0)));
        assert!(!names_super_journal(&tail(b"abc", 7, 300)));
        let mut wrong = tail(b"abc", 3, 294);
        *wrong.last_mut().unwrap() = 0;
        assert!(!names_super_journal(&wrong));
        assert!(!names_super_journal(&[0; 15]));
    }
}
