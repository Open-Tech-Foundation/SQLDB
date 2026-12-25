//! Any bytes as a rollback journal, beside a small database. Undoing it must end,
//! and doing so again must change nothing.
//!
//! The first byte says how many of the pages that follow are the database's.
//!
//! An input reaches this if the journal is hot, and undoing it brings a database that opens.
#![no_main]

use libfuzzer_sys::{Corpus, fuzz_target};
use otf_sqldb_format::JournalHeader;
use otf_sqldb_fuzz::count;
use otf_sqldb_storage::{Database, MemoryStorage, Options, Reader, Role, Storage};

const SIZE: usize = 512;

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fn run(bytes: &[u8]) -> bool {
    let Some((&count, rest)) = bytes.split_first() else {
        return false;
    };
    let (database, journal) = rest.split_at(rest.len().min(usize::from(count % 8) * SIZE));
    // It can claim any size, and a file in memory has no holes.
    if JournalHeader::parse(journal).is_some_and(|header| header.pages > 64) {
        return false;
    }
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, database).unwrap();
    storage.write(Role::Journal, 0, journal).unwrap();
    let hot = !database.is_empty() && journal.first().is_some_and(|byte| *byte != 0);
    if hot {
        assert!(Reader::open(storage.another()).is_err());
    }
    let opened = Database::open(storage.another(), Options::default()).map(drop);
    if opened.is_ok() && hot {
        assert_eq!(storage.size(Role::Journal).unwrap(), None);
    }
    let after = content(&storage);
    let again = Database::open(storage.another(), Options::default()).map(drop);
    assert_eq!(opened.is_ok(), again.is_ok());
    assert_eq!(content(&storage), after);
    hot && opened.is_ok()
}

fn content(storage: &MemoryStorage) -> Vec<u8> {
    let size = storage.size(Role::Database).unwrap().unwrap_or(0);
    let mut bytes = vec![0; size as usize];
    storage.read(Role::Database, 0, &mut bytes).unwrap();
    bytes
}
