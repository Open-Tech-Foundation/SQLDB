use crate::bytes::{split, u32_at};
use crate::error::{Error, Result};
use crate::page::PageNumber;

/// The running checksum of a WAL. Each frame's covers everything before it, so
/// a frame is valid only in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Checksum(pub u32, pub u32);

impl Checksum {
    /// Continues over more bytes, whose number must be a multiple of 8: any
    /// after that are left out.
    #[must_use]
    pub fn over(self, big_endian: bool, bytes: &[u8]) -> Self {
        let word = |bytes: [u8; 4]| {
            if big_endian {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
            }
        };
        let Self(mut first, mut second) = self;
        for &[a, b, c, d, e, f, g, h] in bytes.as_chunks::<8>().0 {
            first = first.wrapping_add(word([a, b, c, d])).wrapping_add(second);
            second = second.wrapping_add(word([e, f, g, h])).wrapping_add(first);
        }
        Self(first, second)
    }
}

/// The first 32 bytes of a WAL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalHeader {
    /// The byte order of the words its checksums add up.
    pub big_endian: bool,
    /// The size of the pages in it. Must be the database's.
    pub page_size: u32,
    /// Counts checkpoints.
    pub checkpoint: u32,
    /// Changes each time the WAL starts again, so that frames left over from
    /// before are not taken for new ones.
    pub salts: (u32, u32),
    /// Where the first frame's checksum continues from.
    pub checksum: Checksum,
}

/// The header of a valid frame, which is followed by a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    /// Which page it holds.
    pub page: PageNumber,
    /// The size of the database in pages, in the last frame of a transaction.
    pub commit: Option<PageNumber>,
    /// Where the next frame's checksum continues from.
    pub checksum: Checksum,
}

impl WalHeader {
    /// Its size in bytes.
    pub const SIZE: usize = 32;

    /// The only version of the format there has been.
    const VERSION: u32 = 3_007_000;

    /// Reads the start of a WAL. `None` when it is not a valid one: a power cut
    /// can leave it so, and then the WAL holds nothing.
    ///
    /// # Errors
    ///
    /// When it is valid but of another version. Taking it for empty would show
    /// an old state.
    pub fn parse(bytes: &[u8]) -> Result<Option<Self>> {
        match Self::sealed(bytes) {
            Some((_, version)) if version != Self::VERSION => {
                Err(Error::Unsupported("another version of the WAL"))
            }
            found => Ok(found.map(|(header, _)| header)),
        }
    }

    /// The header, if its checksum is right, and the version it names.
    fn sealed(bytes: &[u8]) -> Option<(Self, u32)> {
        let bytes = bytes.first_chunk::<{ Self::SIZE }>()?;
        let big_endian = match u32_at(bytes, 0)? {
            0x377f_0682 => false,
            0x377f_0683 => true,
            _ => return None,
        };
        let checksum = Checksum::default().over(big_endian, bytes.get(..24)?);
        let page_size = u32_at(bytes, 8)?;
        let valid = checksum == Checksum(u32_at(bytes, 24)?, u32_at(bytes, 28)?)
            && (512..=65536).contains(&page_size)
            && page_size.is_power_of_two();
        let header = Self {
            big_endian,
            page_size,
            checkpoint: u32_at(bytes, 12)?,
            salts: (u32_at(bytes, 16)?, u32_at(bytes, 20)?),
            checksum,
        };
        valid.then_some((header, u32_at(bytes, 4)?))
    }

    /// The header of a new WAL.
    #[must_use]
    pub fn new(page_size: u32, checkpoint: u32, salts: (u32, u32)) -> Self {
        let mut header = Self {
            big_endian: false,
            page_size,
            checkpoint,
            salts,
            checksum: Checksum::default(),
        };
        let bytes = header.to_bytes();
        header.checksum = Checksum::default().over(false, bytes.get(..24).unwrap_or_default());
        header
    }

    /// The header as it is stored.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let words = [
            if self.big_endian {
                0x377f_0683
            } else {
                0x377f_0682
            },
            Self::VERSION,
            self.page_size,
            self.checkpoint,
            self.salts.0,
            self.salts.1,
            self.checksum.0,
            self.checksum.1,
        ];
        let mut bytes = [0; Self::SIZE];
        for (place, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *place = u32::to_be_bytes(word);
        }
        bytes
    }

    /// Adds a frame to `bytes`: its header and the page. `previous` is the
    /// checksum of the frame before it, or of this header. `commit` is the size
    /// of the database, in the last frame of a transaction. Returns where the
    /// next frame's checksum continues from.
    pub fn write_frame(
        &self,
        previous: Checksum,
        number: PageNumber,
        commit: Option<PageNumber>,
        page: &[u8],
        bytes: &mut Vec<u8>,
    ) -> Checksum {
        let mut start = [0; 8];
        let words = [number.get(), commit.map_or(0, PageNumber::get)];
        for (place, word) in start.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *place = word.to_be_bytes();
        }
        let checksum = previous
            .over(self.big_endian, &start)
            .over(self.big_endian, page);
        bytes.extend(start);
        for word in [self.salts.0, self.salts.1, checksum.0, checksum.1] {
            bytes.extend(word.to_be_bytes());
        }
        bytes.extend_from_slice(page);
        checksum
    }

    /// Reads a frame: its header and page together. `previous` is the checksum
    /// of the frame before it, or of this header. `None` when it is not valid
    /// there: that is where the WAL ends.
    #[must_use]
    pub fn frame(&self, previous: Checksum, frame: &[u8]) -> Option<Frame> {
        let (header, page) = split(frame, Frame::HEADER)?;
        if page.len() != usize::try_from(self.page_size).ok()?
            || self.salts != (u32_at(header, 8)?, u32_at(header, 12)?)
        {
            return None;
        }
        let checksum = previous
            .over(self.big_endian, header.get(..8)?)
            .over(self.big_endian, page);
        if checksum != Checksum(u32_at(header, 16)?, u32_at(header, 20)?) {
            return None;
        }
        Some(Frame {
            page: PageNumber::new(u32_at(header, 0)?)?,
            commit: PageNumber::new(u32_at(header, 4)?),
            checksum,
        })
    }
}

impl Frame {
    /// The bytes before its page.
    pub const HEADER: usize = 24;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(bytes: &mut Vec<u8>, numbers: &[u32]) {
        for number in numbers {
            bytes.extend(number.to_be_bytes());
        }
    }

    fn header(magic: u32, version: u32, page_size: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        put(&mut bytes, &[magic, version, page_size, 4, 11, 22]);
        let sum = Checksum::default().over(magic & 1 == 1, &bytes);
        put(&mut bytes, &[sum.0, sum.1]);
        bytes
    }

    fn frame(wal: &WalHeader, previous: Checksum, page: u32, commit: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        put(&mut bytes, &[page, commit]);
        let content = vec![7; 512];
        let sum = previous.over(wal.big_endian, &bytes);
        let sum = sum.over(wal.big_endian, &content);
        put(&mut bytes, &[wal.salts.0, wal.salts.1, sum.0, sum.1]);
        bytes.extend(content);
        bytes
    }

    #[test]
    fn checksums_by_hand() {
        let bytes = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
        // 1; 2 + 1 = 3; 1 + 3 + 3 = 7; 3 + 4 + 7 = 14.
        let sum = Checksum::default().over(false, &bytes);
        assert_eq!(sum, Checksum(7, 14));
        let half = Checksum::default().over(false, &bytes[..8]);
        assert_eq!(half.over(false, &bytes[8..]), sum);
        assert_ne!(Checksum::default().over(true, &bytes), sum);
        let _ = Checksum(u32::MAX, u32::MAX).over(true, &[0xff; 64]);
    }

    #[test]
    fn frames_follow_one_another() {
        for magic in [0x377f_0682, 0x377f_0683] {
            let wal = WalHeader::parse(&header(magic, 3_007_000, 512))
                .unwrap()
                .unwrap();
            assert_eq!((wal.page_size, wal.salts), (512, (11, 22)));
            let one = frame(&wal, wal.checksum, 3, 0);
            let first = wal.frame(wal.checksum, &one).unwrap();
            assert_eq!((first.page.get(), first.commit), (3, None));
            let two = frame(&wal, first.checksum, 1, 9);
            let second = wal.frame(first.checksum, &two).unwrap();
            assert_eq!(second.commit, PageNumber::new(9));
            // Valid only in their places.
            assert_eq!(wal.frame(wal.checksum, &two), None);
            assert_eq!(wal.frame(first.checksum, &one), None);
        }
    }

    #[test]
    fn a_change_anywhere_ends_the_wal() {
        let start = header(0x377f_0682, 3_007_000, 512);
        for at in 0..start.len() {
            let mut bytes = start.clone();
            bytes[at] ^= 0x10;
            assert_eq!(WalHeader::parse(&bytes), Ok(None), "{at}");
        }
        let wal = WalHeader::parse(&start).unwrap().unwrap();
        let whole = frame(&wal, wal.checksum, 3, 3);
        for at in 0..whole.len() {
            let mut bytes = whole.clone();
            bytes[at] ^= 0x10;
            assert_eq!(wal.frame(wal.checksum, &bytes), None, "{at}");
        }
        assert_eq!(wal.frame(wal.checksum, &whole[..whole.len() - 1]), None);
        assert_eq!(
            wal.frame(wal.checksum, &frame(&wal, wal.checksum, 0, 1)),
            None
        );
    }

    #[test]
    fn headers_that_are_whole_but_wrong() {
        for size in [256, 1000, 131_072] {
            let bytes = header(0x377f_0682, 3_007_000, size);
            assert_eq!(WalHeader::parse(&bytes), Ok(None));
        }
        let mut other = header(0x377f_0682, 3_007_001, 512);
        assert!(matches!(
            WalHeader::parse(&other),
            Err(Error::Unsupported(_))
        ));
        // Torn, it says nothing about its version.
        other[31] ^= 1;
        assert_eq!(WalHeader::parse(&other), Ok(None));
        assert_eq!(
            WalHeader::parse(&header(0x377f_0684, 3_007_000, 512)),
            Ok(None)
        );
        assert_eq!(
            WalHeader::parse(&header(0x377f_0682, 3_007_000, 512)[..31]),
            Ok(None)
        );
    }

    #[test]
    fn what_is_written_reads_the_same() {
        let two = PageNumber::new(2).unwrap();
        for big_endian in [false, true] {
            let mut header = WalHeader::new(512, 7, (8, u32::MAX));
            if big_endian {
                header.big_endian = true;
                header.checksum = Checksum::default().over(true, &header.to_bytes()[..24]);
            }
            assert_eq!(
                WalHeader::parse(&header.to_bytes()),
                Ok(Some(header.clone()))
            );
            let mut bytes = Vec::new();
            let first = header.write_frame(header.checksum, two, None, &[7; 512], &mut bytes);
            header.write_frame(first, PageNumber::MIN, Some(two), &[8; 512], &mut bytes);
            let (one, other) = bytes.split_at(536);
            let frame = header.frame(header.checksum, one).unwrap();
            assert_eq!((frame.page, frame.commit), (two, None));
            assert_eq!(frame.checksum, first);
            let frame = header.frame(first, other).unwrap();
            assert_eq!((frame.page, frame.commit), (PageNumber::MIN, Some(two)));
            // Only in its place.
            assert!(header.frame(header.checksum, other).is_none());
        }
    }
}
