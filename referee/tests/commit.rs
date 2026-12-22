//! Commits of ours on a file SQLite made, with the power cut in between: SQLite
//! must recover the same state from what is left as we do, and go on from it.

use otf_sqldb_sim::{Disk, FileId, Files, Loss, Op, Rng, SimStorage};
use otf_sqldb_storage::{Database, MemoryStorage, Options, Role, Storage};
use rusqlite::{Connection, params_from_iter};
use std::path::Path;
use std::time::Duration;

mod common;
use common::{Row, TREES, build, directory, key, record, roots, scan, select, stored, value};

const DATABASE: FileId = FileId(0);
const WAL: FileId = FileId(1);

fn write(path: &Path, files: &Files) {
    let empty = Vec::new();
    // New files: writing over one makes the system flush it to the disk.
    for old in ["db", "db-wal", "db-shm"] {
        let _ = std::fs::remove_file(path.with_extension(old));
    }
    std::fs::write(path, files.get(&DATABASE).unwrap()).unwrap();
    std::fs::write(
        path.with_extension("db-wal"),
        files.get(&WAL).unwrap_or(&empty),
    )
    .unwrap();
}

fn read(path: &Path) -> Files {
    let database = (DATABASE, std::fs::read(path).unwrap());
    let wal = std::fs::read(path.with_extension("db-wal"));
    [database]
        .into_iter()
        .chain(wal.ok().map(|wal| (WAL, wal)))
        .collect()
}

/// What SQLite recovers.
fn theirs(path: &Path) -> (Connection, Vec<Row>) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch("PRAGMA synchronous = OFF; PRAGMA wal_autocheckpoint = 0")
        .unwrap();
    let problems = select(&connection, "PRAGMA integrity_check(3)");
    assert_eq!(problems, [["ok".to_owned().into()]]);
    let rows = select(&connection, TREES[1].1);
    (connection, rows)
}

fn ours(files: &Files) -> Vec<Row> {
    let storage = MemoryStorage::new();
    storage.write(Role::Database, 0, &files[&DATABASE]).unwrap();
    if let Some(wal) = files.get(&WAL) {
        storage.write(Role::Wal, 0, wal).unwrap();
    }
    let database = Database::open(storage, Options::default()).unwrap();
    let reader = database.read();
    let root = roots(&reader).unwrap()["w"];
    scan(&mut reader.index(root), true, 3).unwrap()
}

fn cut_and_compare(page_size: usize, wal: bool) {
    let folder = directory(&format!("commit-{page_size}-{wal}"));
    let path = folder.join("a.db");
    // Still open, so with its WAL. Without one, our first commit makes it.
    let connection = build(&path, page_size, 0, 100, wal);
    let mut files = read(&path);
    drop(connection);
    let mut rng = Rng::new(page_size as u64);
    let mut opened = 0;
    for round in 0..3 {
        let sim = SimStorage::restart(&files).unwrap();
        let given = sim.log().ops.len();
        let mut options = Options::default();
        options.cache = 10 * page_size;
        options.checkpoint_after = Some(40);
        let database = Database::open(&sim, options).unwrap();
        let root = roots(&database.read()).unwrap()["w"];
        let mut states = vec![scan(&mut database.read().index(root), true, 3).unwrap()];
        for number in 1..=25 {
            let mut transaction = database.write(Duration::ZERO).unwrap();
            let mut rows = states.last().unwrap().clone();
            for _ in 0..=rng.index(12) {
                if rng.percent(30) && !rows.is_empty() {
                    let row = rows.remove(rng.index(rows.len()));
                    assert!(
                        transaction
                            .remove_entry(root, &key(&row[..2], false))
                            .unwrap()
                    );
                    continue;
                }
                let mut row: Row = (0..3).map(|_| value(&mut rng, page_size)).collect();
                row[0] = (rng.index(90) as i64).into();
                row[1] = (rng.index(4) as i64).into();
                transaction
                    .put_entry(root, &key(&row[..2], false), &record(&row))
                    .unwrap();
                rows.retain(|other| other[..2] != row[..2]);
                rows.push(row);
            }
            rows.sort_by(|left, right| {
                let order = |at: usize| {
                    stored(&left[at])
                        .compare(&stored(&right[at]), otf_sqldb_format::Collation::Binary)
                };
                order(0).then_with(|| order(1))
            });
            transaction.commit().unwrap();
            states.push(rows);
            sim.mark(number);
        }
        drop(database);

        let log = sim.log();
        let mut disk = Disk::default();
        let mut mark = 0;
        let mut images = Vec::new();
        for (index, op) in log.ops.iter().enumerate() {
            disk.apply(op);
            if let Op::Mark(number) = op {
                mark = *number as usize;
            }
            if index + 1 < given || index % 3 != round {
                continue;
            }
            for loss in [Loss::Everything, Loss::Random(index as u64)] {
                images.push((index, loss, mark, disk.image(loss)));
            }
        }
        // Mostly waiting for the disk, so several at once.
        std::thread::scope(|scope| {
            for (part, images) in images.chunks(images.len().div_ceil(6)).enumerate() {
                let (path, states) = (folder.join(format!("{part}.db")), &states);
                scope.spawn(move || {
                    for (index, loss, mark, image) in images {
                        write(&path, image);
                        let (_, theirs) = theirs(&path);
                        let possible = &states[*mark..states.len().min(mark + 2)];
                        assert!(possible.contains(&theirs), "{index} {loss:?}");
                        assert_eq!(ours(image), theirs, "{index} {loss:?}");
                    }
                });
            }
        });
        opened += images.len();

        // SQLite goes on where we ended, and we go on from there.
        write(&path, &disk.image(Loss::Nothing));
        let (connection, rows) = theirs(&path);
        assert_eq!(&rows, states.last().unwrap());
        for _ in 0..20 {
            let mut values: Vec<_> = (0..3).map(|_| value(&mut rng, page_size)).collect();
            values[0] = (rng.index(200) as i64).into();
            values[1] = 9.into();
            connection
                .execute("REPLACE INTO w VALUES (?, ?, ?)", params_from_iter(values))
                .unwrap();
        }
        files = read(&path);
        assert!(files[&WAL].len() > page_size);
        assert_eq!(ours(&files), select(&connection, TREES[1].1));
    }
    assert!(opened > 60, "{opened}");
}

#[test]
fn sqlite_recovers_what_we_committed() {
    std::thread::scope(|scope| {
        scope.spawn(|| cut_and_compare(4096, false));
        for page_size in [512, 1024, 4096, 16384, 65536] {
            scope.spawn(move || cut_and_compare(page_size, page_size != 1024));
        }
    });
}
