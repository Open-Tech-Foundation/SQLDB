//! Any text as a script on a new database, on one with tables, and on a damaged one.
//! It must end, what was sound must be sound and stay readable, and `integrity_check`
//! must say so. It must end on what is damaged too.
//!
//! An input reaches this if a statement runs.
#![no_main]

use std::sync::LazyLock;

use libfuzzer_sys::{Corpus, fuzz_mutator, fuzz_target};
use otf_sqldb::{Database, ErrorKind, MemoryStorage, Options, Role, Storage};
use otf_sqldb_fuzz::{count, text};
use otf_sqldb_storage::Reader;
use otf_sqldb_syntax::{Options as Syntax, parse};

const SCRIPT: &str = "
CREATE TABLE p(id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE, b TEXT COLLATE nocase);
CREATE TABLE c(p REFERENCES p ON DELETE CASCADE ON UPDATE SET NULL,
    q REFERENCES p(a) DEFERRABLE INITIALLY DEFERRED, CHECK (p <> 5));
CREATE TABLE w(k PRIMARY KEY, v NOT NULL) WITHOUT ROWID;
CREATE INDEX pb ON p(b, a DESC) WHERE a IS NOT NULL;
CREATE INDEX cp ON c(p);
INSERT INTO p(a, b) VALUES (1, 'x'), (2, 'X'), (NULL, NULL), (x'00', 'long');
INSERT INTO c VALUES (1, 1), (2, NULL), (NULL, 2);
INSERT INTO w VALUES ('a', 1), (2, x'01');
UPDATE p SET b = b || b || b || b || b || b || b || b || b || b WHERE id = 4;
";

static MADE: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let storage = MemoryStorage::new();
    let database = Database::open(storage.another(), Options::default()).unwrap();
    database.connect().execute_script(SCRIPT).unwrap();
    assert!(database.close().unwrap());
    let size = storage.size(Role::Database).unwrap().unwrap();
    let mut bytes = vec![0; size as usize];
    storage.read(Role::Database, 0, &mut bytes).unwrap();
    bytes
});

fn is_sound(storage: &MemoryStorage) -> bool {
    match Reader::open(storage.another()) {
        Ok(Some(reader)) => reader.check(1).is_ok_and(|problems| problems.is_empty()),
        Ok(None) => true,
        Err(_) => false,
    }
}

fuzz_target!(|bytes: &[u8]| -> Corpus { count(run(bytes)) });

fuzz_mutator!(|data: &mut [u8], size: usize, most: usize, seed: u32| {
    text::mutate(data, size, most, seed, 3, &text::SQL)
});

fn run(bytes: &[u8]) -> bool {
    let Some((&[start, page, at], script)) = bytes.split_first_chunk() else {
        return false;
    };
    let Ok(script) = std::str::from_utf8(script) else {
        return false;
    };
    let storage = MemoryStorage::new();
    let hurt = start % 3 == 2;
    if start % 3 > 0 {
        let mut made = MADE.clone();
        if hurt {
            let place = (usize::from(page) * 256 + usize::from(at)) % made.len();
            made[place] ^= start.max(1);
        }
        storage.write(Role::Database, 0, &made).unwrap();
    }
    let mut options = Options::untrusted();
    options.running.steps = Some(50_000);
    options.running.memory = 1 << 22;
    let was_sound = !hurt;
    let Ok(database) = Database::open(storage.another(), options) else {
        assert!(hurt);
        return false;
    };
    let mut connection = database.connect();
    let check = "PRAGMA integrity_check(20); PRAGMA quick_check(sqlite_schema)";
    let keys = "PRAGMA foreign_key_check";
    // On its own, to know whether it ran. The rest runs only then, as in one script.
    let first = parse(script, 0, &Syntax::untrusted());
    let next = first.ok().flatten().map(|parsed| parsed.next);
    let (first, rest) = script.split_at(next.unwrap_or(script.len()));
    let mut reached = false;
    for (place, part) in [
        first,
        rest,
        check,
        "COMMIT",
        "SELECT * FROM sqlite_schema",
        check,
        keys,
    ]
    .into_iter()
    .enumerate()
    {
        if place == 1 && !reached {
            continue;
        }
        let done = connection.execute_script(part);
        reached |= place == 0 && next.is_some() && done.is_ok();
        if let Err(error) = done {
            let internal = matches!(error.kind, ErrorKind::Internal(_));
            assert!(!internal, "{error}");
            // What the file says is damaged was damaged before.
            let damage = matches!(error.kind, ErrorKind::Storage(_) | ErrorKind::Schema { .. });
            assert!(!(was_sound && damage), "{error}");
        }
    }
    drop(connection);
    let closed = database.close();
    if was_sound {
        assert!(closed.unwrap());
        assert!(is_sound(&storage));
        // It can be opened by one who allows no more.
        let database = Database::open(storage, Options::untrusted()).unwrap();
        let mut connection = database.connect();
        connection
            .execute_script("SELECT count(*) FROM sqlite_schema")
            .unwrap();
        let mut found = connection.query("PRAGMA integrity_check", &[]).unwrap();
        let found: String = found.next().unwrap().unwrap().get(0).unwrap();
        assert_eq!(found, "ok");
    }
    reached
}
