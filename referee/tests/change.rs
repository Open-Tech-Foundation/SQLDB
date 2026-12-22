//! Files that SQLite and we change in turns: SQLite must find them sound, with
//! every index matching its table, and read the same rows.

use std::collections::BTreeMap;

use otf_sqldb_format::{Collation, KeyPart, PageNumber, Value, write_record};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{Changes, MemoryStorage, Reader, Role, Source, Storage};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params_from_iter};

mod common;
use common::{Row, TREES, build, directory, roots, select, value};

fn stored(value: &Sql) -> Value<'_> {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(value) => Value::Integer(*value),
        Sql::Real(value) => Value::Real(*value),
        Sql::Text(text) => Value::Text(text.as_bytes()),
        Sql::Blob(bytes) => Value::Blob(bytes),
    }
}

fn record(row: &[Sql]) -> Vec<u8> {
    write_record(&row.iter().map(stored).collect::<Vec<_>>())
}

fn key(row: &[Sql], descending: bool) -> Vec<KeyPart<'_>> {
    let parts = row.iter().enumerate().map(|(index, value)| KeyPart {
        value: stored(value),
        collation: Collation::Binary,
        descending: descending && index == 0,
    });
    parts.collect()
}

struct Ours<'c, 'r> {
    changes: &'c mut Changes<'r, MemoryStorage>,
    roots: BTreeMap<String, PageNumber>,
    t: BTreeMap<i64, Row>,
    w: Vec<Row>,
}

/// The entries of a row in the two indexes on `t`.
fn entries(rowid: i64, row: &Row) -> [(&'static str, Row, bool); 2] {
    let [a, b, c] = &row[..] else { panic!() };
    let id = Sql::Integer(rowid);
    [
        ("ta", vec![a.clone(), id.clone()], false),
        ("tb", vec![b.clone(), c.clone(), id], true),
    ]
}

impl Ours<'_, '_> {
    fn put_t(&mut self, rowid: i64, row: Row) {
        self.remove_t(rowid);
        let there = self.changes.put_row(self.roots["t"], rowid, &record(&row));
        assert!(!there.unwrap());
        for (index, entry, descending) in entries(rowid, &row) {
            let key = key(&entry, descending);
            let root = self.roots[index];
            assert!(!self.changes.put_entry(root, &key, &record(&entry)).unwrap());
        }
        self.t.insert(rowid, row);
    }

    fn remove_t(&mut self, rowid: i64) {
        let there = self.changes.remove_row(self.roots["t"], rowid).unwrap();
        let row = self.t.remove(&rowid);
        assert_eq!(there, row.is_some());
        for (index, entry, descending) in row.iter().flat_map(|row| entries(rowid, row)) {
            let key = key(&entry, descending);
            let there = self.changes.remove_entry(self.roots[index], &key);
            assert!(there.unwrap());
        }
    }

    fn put_w(&mut self, row: Row) {
        let at = self.w.iter().position(|other| other[..2] == row[..2]);
        let there = self
            .changes
            .put_entry(self.roots["w"], &key(&row[..2], false), &record(&row));
        assert_eq!(there.unwrap(), at.is_some());
        match at {
            Some(at) => self.w[at] = row,
            None => self.w.push(row),
        }
    }

    /// Makes an index anew on other pages, as `REINDEX` does.
    fn rebuild(&mut self, index: &str, fresh: bool) {
        let schema: Vec<_> = {
            let mut cursor = self.changes.table(PageNumber::MIN);
            assert!(cursor.first().unwrap());
            loop {
                let bytes = cursor.record().unwrap().unwrap().into_owned();
                let row = otf_sqldb_format::Record::parse(&bytes).unwrap();
                let row: Row = row.values().map(|v| common::sql(v.unwrap())).collect();
                if row[1] == Sql::Text(index.into()) {
                    break vec![(cursor.rowid().unwrap().unwrap(), row)];
                }
                assert!(cursor.forward().unwrap());
            }
        };
        if fresh {
            self.changes.drop_tree(self.roots[index]).unwrap();
            let root = self.changes.create_index().unwrap();
            for (rowid, mut row) in schema {
                row[3] = Sql::Integer(root.get().into());
                let there = self.changes.put_row(PageNumber::MIN, rowid, &record(&row));
                assert!(there.unwrap());
            }
            self.roots.insert(index.into(), root);
        } else {
            self.changes.clear(self.roots[index]).unwrap();
        }
        for (rowid, row) in &self.t {
            for (name, entry, descending) in entries(*rowid, row) {
                if name == index {
                    let key = key(&entry, descending);
                    let there = self
                        .changes
                        .put_entry(self.roots[index], &key, &record(&entry));
                    assert!(!there.unwrap());
                }
            }
        }
    }
}

fn check(path: &std::path::Path) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA synchronous = OFF")
        .unwrap();
    let problems = select(&connection, "PRAGMA integrity_check(5)");
    assert_eq!(problems, [[Sql::Text("ok".into())]], "{path:?}");
    connection
}

fn in_turns(page_size: usize, reserved: u8) {
    let name = format!("change-{page_size}-{reserved}");
    let path = directory(&name).join("a.db");
    drop(build(&path, page_size, reserved, 200, false));
    let mut rng = Rng::new(page_size as u64 + 1);
    for round in 0..8 {
        let connection = check(&path);
        let rows = |tree: usize| select(&connection, TREES[tree].1);
        let t = rows(0).into_iter().map(|mut row| {
            let Sql::Integer(rowid) = row.remove(0) else {
                panic!()
            };
            (rowid, row)
        });
        let (t, w) = (t.collect(), rows(1));
        drop(connection);

        let storage = MemoryStorage::new();
        let bytes = std::fs::read(&path).unwrap();
        storage.write(Role::Database, 0, &bytes).unwrap();
        let reader = Reader::open(storage.another()).unwrap().unwrap();
        let mut changes = reader.changes().unwrap();
        let mut ours = Ours {
            roots: roots(&reader).unwrap(),
            changes: &mut changes,
            t,
            w,
        };
        for _ in 0..150 {
            let row: Row = (0..3).map(|_| value(&mut rng, page_size)).collect();
            let some = ours.t.keys().nth(rng.index(ours.t.len().max(1))).copied();
            match rng.index(6) {
                0 | 1 => {
                    let last = ours.t.last_key_value().map_or(0, |(rowid, _)| *rowid);
                    ours.put_t(last + 1, row);
                }
                2 => ours.put_t(rng.bits().cast_signed() >> rng.index(64), row),
                3 => ours.put_t(some.unwrap_or(1), row),
                4 if round % 4 != 3 => ours.remove_t(some.unwrap_or(1)),
                4 => (0..6).for_each(|_| {
                    let some = ours.t.keys().nth(rng.index(ours.t.len().max(1)));
                    let some = some.copied();
                    ours.remove_t(some.unwrap_or(1));
                }),
                _ => {
                    let mut row = row;
                    row[0] = Sql::Integer(rng.index(60) as i64);
                    row[1] = Sql::Integer(rng.index(3) as i64);
                    ours.put_w(row);
                }
            }
        }
        if round % 2 == 1 {
            ours.rebuild("ta", false);
            ours.rebuild("tb", true);
        }
        let Ours { t, mut w, .. } = ours;
        changes.seal().unwrap();
        for (number, bytes) in changes.changed() {
            let at = u64::from(number.get() - 1) * page_size as u64;
            storage.write(Role::Database, at, bytes).unwrap();
        }
        let after = Reader::open(storage.another()).unwrap().unwrap();
        assert_eq!(after.check(5).unwrap(), []);
        let mut bytes = vec![0; after.pages() as usize * page_size];
        assert_eq!(
            storage.read(Role::Database, 0, &mut bytes).unwrap(),
            bytes.len()
        );
        std::fs::write(&path, &bytes).unwrap();

        let connection = check(&path);
        let t: Vec<Row> = t
            .into_iter()
            .map(|(rowid, row)| [vec![Sql::Integer(rowid)], row].concat())
            .collect();
        assert_eq!(select(&connection, TREES[0].1), t);
        w.sort_by(|left, right| {
            let order =
                |at: usize| stored(&left[at]).compare(&stored(&right[at]), Collation::Binary);
            order(0).then_with(|| order(1))
        });
        assert_eq!(select(&connection, TREES[1].1), w);

        // Now SQLite's turn, on what we left.
        let transaction = connection.unchecked_transaction().unwrap();
        for _ in 0..40 {
            let values: Vec<_> = (0..3).map(|_| value(&mut rng, page_size)).collect();
            transaction
                .execute("INSERT INTO t VALUES (?, ?, ?)", params_from_iter(values))
                // The largest row number may be taken.
                .unwrap();
        }
        let sql = format!(
            "DELETE FROM t WHERE abs(rowid % 5) = {round}; DELETE FROM w WHERE k % 9 = {round};
             UPDATE t SET b = a, a = c WHERE rowid % 7 = 1"
        );
        transaction.execute_batch(&sql).unwrap();
        transaction.commit().unwrap();
    }
    check(&path);
}

#[test]
fn sqlite_and_we_take_turns() {
    std::thread::scope(|scope| {
        for (page_size, reserved) in [
            (512, 0),
            (512, 32),
            (1024, 0),
            (2048, 255),
            (4096, 0),
            (8192, 0),
            (16384, 5),
            (32768, 0),
            (65536, 0),
        ] {
            scope.spawn(move || in_turns(page_size, reserved));
        }
    });
}
