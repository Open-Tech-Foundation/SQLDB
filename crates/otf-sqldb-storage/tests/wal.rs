//! Which state of a database is read when it has a WAL. WALs that SQLite wrote
//! are read in `referee/tests`.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use otf_sqldb_format::{Checksum, PageNumber};
use otf_sqldb_storage::{Error, MemoryStorage, Reader, Result, Role, Source, Storage};

const SIZE: usize = 512;

/// Page 1 of a database of this many pages. `mark` tells versions apart.
fn first(pages: u8, mark: u8) -> Vec<u8> {
    let mut bytes = vec![0; SIZE];
    bytes[..16].copy_from_slice(b"SQLite format 3\0");
    bytes[16..24].copy_from_slice(&[2, 0, 2, 2, 0, 64, 32, 32]);
    bytes[31] = pages;
    bytes[47] = 4;
    bytes[59] = 1;
    bytes[100] = 13;
    bytes[105] = 2;
    bytes[SIZE - 1] = mark;
    bytes
}

/// A WAL being written.
struct Wal {
    bytes: Vec<u8>,
    sum: Checksum,
    salt: u8,
}

impl Wal {
    fn new(salt: u8) -> Self {
        Self::with(salt, 3_007_000, 512)
    }

    fn with(salt: u8, version: u32, page_size: u32) -> Self {
        let mut bytes = Vec::new();
        for number in [0x377f_0683, version, page_size, 0, u32::from(salt), 7] {
            bytes.extend(number.to_be_bytes());
        }
        let sum = Checksum::default().over(true, &bytes);
        let mut wal = Self { bytes, sum, salt };
        wal.seal();
        wal
    }

    fn seal(&mut self) {
        self.bytes.extend(self.sum.0.to_be_bytes());
        self.bytes.extend(self.sum.1.to_be_bytes());
    }

    /// Adds a frame. `commit` is the size of the database, or 0.
    fn frame(mut self, page: u8, commit: u8, content: &[u8]) -> Self {
        let start = [0, 0, 0, page, 0, 0, 0, commit];
        self.sum = self.sum.over(true, &start).over(true, content);
        self.bytes.extend(start);
        self.bytes.extend([0, 0, 0, self.salt, 0, 0, 0, 7]);
        self.seal();
        self.bytes.extend(content);
        self
    }

    fn page(self, page: u8, commit: u8, mark: u8) -> Self {
        self.frame(page, commit, &[mark; SIZE])
    }
}

fn storage(database: &[Vec<u8>], wal: &[u8]) -> MemoryStorage {
    let storage = MemoryStorage::new();
    storage
        .write(Role::Database, 0, &database.concat())
        .unwrap();
    storage.write(Role::Wal, 0, wal).unwrap();
    storage
}

fn database() -> Vec<Vec<u8>> {
    vec![first(3, 1), vec![1; SIZE], vec![1; SIZE]]
}

/// The last byte of every page: which version of it is read.
fn marks(database: &[Vec<u8>], wal: &[u8]) -> Result<Vec<u8>> {
    let reader = Reader::open(storage(database, wal))?.unwrap();
    (1..=reader.pages())
        .map(|number| Ok(reader.page(PageNumber::new(number).unwrap())?[SIZE - 1]))
        .collect()
}

#[test]
fn the_newest_committed_version_of_each_page() {
    let wal = Wal::new(1).page(2, 0, 2).page(3, 3, 2).page(2, 3, 3);
    assert_eq!(marks(&database(), &wal.bytes).unwrap(), [1, 3, 2]);
    // The same page twice in a transaction.
    let wal = Wal::new(1).page(2, 0, 2).page(2, 3, 3);
    assert_eq!(marks(&database(), &wal.bytes).unwrap(), [1, 3, 1]);
}

#[test]
fn what_was_not_committed() {
    let none = Wal::new(1).page(2, 0, 2).page(3, 0, 2);
    assert_eq!(marks(&database(), &none.bytes).unwrap(), [1, 1, 1]);
    let some = Wal::new(1).page(2, 3, 2).page(3, 0, 3).page(2, 0, 3);
    assert_eq!(marks(&database(), &some.bytes).unwrap(), [1, 2, 1]);
}

#[test]
fn cut_anywhere() {
    let wal = Wal::new(1).page(2, 3, 2).page(3, 0, 3).page(2, 3, 3);
    let frame = SIZE + 24;
    for length in 0..=wal.bytes.len() {
        let expected = match length {
            _ if length < 32 + frame => [1, 1, 1],
            _ if length < 32 + 3 * frame => [1, 2, 1],
            _ => [1, 3, 3],
        };
        let found = marks(&database(), &wal.bytes[..length]).unwrap();
        assert_eq!(found, expected, "{length}");
    }
}

#[test]
fn frames_left_over_from_before_it_restarted() {
    let old = Wal::new(1).page(2, 3, 8).page(3, 3, 8).page(2, 3, 9);
    let mut bytes = Wal::new(2).page(3, 3, 2).bytes;
    bytes.extend(&old.bytes[bytes.len()..]);
    assert_eq!(marks(&database(), &bytes).unwrap(), [1, 1, 2]);
    // Nothing new written yet.
    let mut bytes = Wal::new(2).bytes;
    bytes.extend(&old.bytes[bytes.len()..]);
    assert_eq!(marks(&database(), &bytes).unwrap(), [1, 1, 1]);
}

#[test]
fn the_database_grows_and_shrinks() {
    let grown = Wal::new(1).frame(1, 0, &first(5, 2)).page(5, 5, 2);
    let reader = Reader::open(storage(&database(), &grown.bytes))
        .unwrap()
        .unwrap();
    assert_eq!((reader.pages(), reader.header().pages), (5, Some(5)));
    assert_eq!(
        reader.page(PageNumber::new(5).unwrap()).unwrap()[..],
        [2; SIZE]
    );
    // A page freed in the transaction that added it is written nowhere.
    let error = reader.page(PageNumber::new(4).unwrap()).unwrap_err();
    assert!(matches!(error, Error::Page(4, _)), "{error}");
    assert!(reader.page(PageNumber::new(6).unwrap()).is_err());

    // The size is that of the last commit, not of the first.
    let later = Wal::new(1).page(2, 3, 2).frame(1, 0, &first(4, 2));
    let later = later.page(4, 4, 2);
    assert_eq!(marks(&database(), &later.bytes).unwrap(), [2, 2, 1, 2]);

    let shrunk = grown.frame(1, 2, &first(2, 3));
    assert_eq!(marks(&database(), &shrunk.bytes).unwrap(), [3, 1]);
    // The header may not claim more than was committed.
    let wrong = Wal::new(1).page(2, 2, 2);
    let error = marks(&database(), &wrong.bytes).unwrap_err();
    assert!(error.to_string().contains("cut short"), "{error}");
}

#[test]
fn page_1_torn_by_a_checkpoint() {
    let mut torn = database();
    torn[0] = vec![7; SIZE];
    let wal = Wal::new(1).frame(1, 3, &first(3, 2));
    assert_eq!(marks(&torn, &wal.bytes).unwrap(), [2, 1, 1]);
    assert!(marks(&torn, &[]).is_err());
}

#[test]
fn pages_of_another_size() {
    let wal = Wal::with(1, 3_007_000, 1024);
    // Without a commit it does not matter.
    assert_eq!(marks(&database(), &wal.bytes).unwrap(), [1, 1, 1]);
    let wal = wal.frame(2, 3, &[2; 1024]);
    let error = marks(&database(), &wal.bytes).unwrap_err();
    assert!(error.to_string().contains("another size"), "{error}");
    // Nor does it when the WAL brings a page 1 that agrees with it.
    let mut small = first(3, 2);
    small.resize(1024, 0);
    small[16..18].copy_from_slice(&1024_u16.to_be_bytes());
    let wal = Wal::with(1, 3_007_000, 1024).frame(1, 3, &small);
    let error = marks(&database(), &wal.bytes).unwrap_err();
    assert!(error.to_string().contains("another size"), "{error}");
}

#[test]
fn what_would_show_an_old_state() {
    let wal = Wal::with(1, 3_007_001, 512).page(2, 3, 2);
    let error = marks(&database(), &wal.bytes).unwrap_err();
    assert!(error.to_string().contains("version"), "{error}");
    let file = storage(&database(), &[]);
    file.write(Role::Journal, 0, &[0xd9]).unwrap();
    assert!(matches!(Reader::open(file), Err(Error::Unsupported(_))));
    // A journal that is finished with.
    let file = storage(&database(), &[]);
    file.write(Role::Journal, 0, &[0; 28]).unwrap();
    assert!(Reader::open(file).unwrap().is_some());
}

#[test]
fn leftovers_next_to_an_empty_database() {
    let wal = Wal::new(1).frame(1, 3, &first(3, 2));
    let file = storage(&[], &wal.bytes);
    file.write(Role::Journal, 0, &[0xd9]).unwrap();
    assert!(Reader::open(file).unwrap().is_none());
}
