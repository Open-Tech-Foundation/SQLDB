//! Any bytes as a database and its WAL. What is read must be the same as after
//! copying the WAL's committed pages into the database.
//!
//! The first byte says how many of the pages that follow are the database's. In
//! the rest, each frame is 8 bytes, its page and the commit mark, and a page;
//! salts and checksums are added here, or no input would get past them.
//!
//! An input reaches this if the pages of a database are compared.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::{Checksum, PageNumber};
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Database, MemoryStorage, Options, Reader, Role, Source, Storage};

mod seal;
use seal::seal;

const SIZE: usize = 512;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let Some((&count, rest)) = bytes.split_first() else {
        return false;
    };
    let (database, rest) = rest.split_at(rest.len().min(usize::from(count % 8) * SIZE));

    let mut wal = Vec::new();
    for number in [0x377f_0682_u32, 3_007_000, 512, 0, 1, 2, 0, 0] {
        wal.extend(number.to_be_bytes());
    }
    let mut sum = Checksum::default().over(false, &wal[..24]);
    seal(&mut wal, 24, sum);
    let mut copied = database.to_vec();
    let mut waiting = Vec::new();
    let mut pages = None;
    for frame in rest.chunks_exact(8 + SIZE) {
        let (start, page) = frame.split_at(8);
        // Small numbers, or nothing would fit.
        let (number, commit) = (start[3] % 32, start[7] % 32);
        let start = [0, 0, 0, number, 0, 0, 0, commit];
        let at = wal.len();
        wal.extend(start);
        wal.extend([0, 0, 0, 1, 0, 0, 0, 2]);
        wal.extend([0; 8]);
        wal.extend(page);
        sum = sum.over(false, &start).over(false, page);
        seal(&mut wal, at + 16, sum);
        if number == 0 {
            // Not a valid frame, and so the end.
            break;
        }
        waiting.push((usize::from(number), page));
        if commit > 0 {
            for (number, page) in waiting.drain(..) {
                copied.resize(copied.len().max(number * SIZE), 0);
                copied[(number - 1) * SIZE..number * SIZE].copy_from_slice(page);
            }
            pages = Some(usize::from(commit));
        }
    }

    // Only at the end: a page that a commit cut off and a later one brought back
    // without writing it keeps its old content, here as in SQLite.
    if let Some(pages) = pages {
        copied.resize(pages * SIZE, 0);
    }

    let open = |database: &[u8], wal: &[u8]| {
        let storage = MemoryStorage::new();
        storage.write(Role::Database, 0, database).unwrap();
        storage.write(Role::Wal, 0, wal).unwrap();
        Reader::open(storage)
    };
    if database.is_empty() {
        assert!(open(database, &wal).unwrap().is_none());
        return false;
    }
    let (Ok(Some(ours)), copied) = (open(database, &wal), open(&copied, &[])) else {
        return false;
    };
    let copied = copied.unwrap().unwrap();
    recover(database, &wal, &ours);
    assert_eq!(ours.header(), copied.header());
    assert_eq!(ours.pages(), copied.pages());
    for number in (1..=ours.pages()).filter_map(PageNumber::new) {
        match ours.page(number) {
            Ok(page) => assert_eq!(page, copied.page(number).unwrap()),
            // Written neither to the WAL nor, whole, to the database, whose
            // pages have another size if nothing in the WAL was committed.
            Err(_) => {
                let size = ours.header().page_size as usize;
                assert!(number.get() as usize * size > database.len());
            }
        }
    }
    true
}

/// Opening for writing moves the WAL into the database. That must show the same
/// pages, before and after a commit, if they can be read at all.
fn recover(database: &[u8], wal: &[u8], before: &Reader<MemoryStorage>) {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database).unwrap();
    storage.write(Role::Wal, 0, wal).unwrap();
    let Ok(opened) = Database::open(storage, Options::default()) else {
        return;
    };
    let same = |after: &Reader<MemoryStorage>, from: u32| {
        assert_eq!(after.pages(), before.pages());
        for number in (from..=before.pages()).filter_map(PageNumber::new) {
            if let Ok(page) = before.page(number) {
                assert_eq!(page, after.page(number).unwrap());
            }
        }
    };
    same(&opened.read(), 1);
    let mut transaction = opened.write(std::time::Duration::ZERO).unwrap();
    // Cut short after its header, page 1 cannot be changed.
    let Ok(page) = transaction.change(PageNumber::MIN) else {
        assert!(before.page(PageNumber::MIN).is_err());
        return;
    };
    page[60] ^= 1;
    transaction.commit().unwrap();
    same(&opened.read(), 2);
    assert!(opened.checkpoint(std::time::Duration::ZERO).unwrap());
    same(&opened.read(), 2);
}
