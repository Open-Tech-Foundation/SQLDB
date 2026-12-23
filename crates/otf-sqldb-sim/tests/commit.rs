//! Power cuts and failures at every operation of the engine's own commits,
//! checkpoints and recovery. What was committed must be there, and what is
//! there must be a state that was committed.
#![allow(
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::collections::BTreeMap;
use std::time::Duration;

use otf_sqldb_format::{PageNumber, Record, Value, write_record};
use otf_sqldb_sim::{
    Disk, Fault, FileId, Files, Kind, Loss, Op, Repeat, Rng, SimStorage, power_cuts,
};
use otf_sqldb_storage::{
    Cursor, Database, Durability, Error, MemoryStorage, Options, Role, Source, Storage,
};

const ROOT: PageNumber = PageNumber::MIN;
const WAIT: Duration = Duration::from_secs(20);

/// Row numbers, with a number and a size for each.
type State = BTreeMap<i64, (i64, usize)>;

fn options(durability: Durability) -> Options {
    let mut options = Options::default();
    options.page_size = 1024;
    // So small that transactions spill and checkpoints are frequent.
    options.cache = 6 * 1024;
    options.checkpoint_after = Some(25);
    options.durability = durability;
    options
}

fn record(value: i64, size: usize) -> Vec<u8> {
    write_record(&[
        Value::Text(b"view"),
        Value::Integer(value),
        Value::Text(b"t"),
        Value::Integer(0),
        Value::Blob(&vec![value.to_be_bytes()[7]; size]),
    ])
}

fn state<S: Source>(source: &S) -> Result<State, String> {
    let told = |error: Error| error.to_string();
    let mut cursor = Cursor::on_table(source, ROOT);
    let mut found = State::new();
    let mut on = cursor.first().map_err(told)?;
    while on {
        let row = cursor.rowid().map_err(told)?.unwrap();
        let bytes = cursor.record().map_err(told)?.unwrap();
        let values: Result<Vec<_>, _> = Record::parse(&bytes).unwrap().values().collect();
        let values = values.map_err(|error| error.to_string())?;
        let [_, Value::Integer(value), _, _, Value::Blob(blob)] = values[..] else {
            return Err("a row that was not written here".to_owned());
        };
        if blob.iter().any(|byte| *byte != value.to_be_bytes()[7]) {
            return Err("a row with bytes of another".to_owned());
        }
        found.insert(row, (value, blob.len()));
        drop(bytes);
        on = cursor.forward().map_err(told)?;
    }
    Ok(found)
}

/// Opens a database as a restart would, and checks all of it.
fn opened<S: Storage>(storage: S) -> Result<(Database<S>, State), String> {
    let database = Database::open(storage, options(Durability::Full));
    let database = database.map_err(|error| format!("does not open: {error}"))?;
    let reader = database.read();
    let problems = reader.check(3).map_err(|error| error.to_string())?;
    if !problems.is_empty() {
        return Err(format!("{problems:?}"));
    }
    let state = state(&reader)?;
    drop(reader);
    Ok((database, state))
}

fn memory(files: &Files) -> MemoryStorage {
    let storage = MemoryStorage::new();
    for (role, id) in [(Role::Database, 0), (Role::Wal, 1), (Role::Journal, 2)] {
        if let Some(bytes) = files.get(&FileId(id)) {
            storage.write(role, 0, bytes).unwrap();
        }
    }
    storage
}

/// Commits, and notes each state in `states` before that and its number in the
/// log after. Goes on after errors, as a program could.
fn workload(
    sim: &SimStorage,
    states: &mut Vec<State>,
    seed: u64,
    durability: Durability,
    steps: u64,
) {
    let mut rng = Rng::new(seed);
    let mut database = None;
    // What a commit that failed may have left.
    let mut unsure: Option<State> = None;
    for step in 1..=steps {
        if database.is_none() {
            let Ok(new) = Database::open(sim, options(durability)) else {
                continue;
            };
            if let Ok(found) = state(&new.read()) {
                if found != *states.last().unwrap() {
                    assert_eq!(Some(&found), unsure.as_ref(), "after a failure");
                    states.push(found);
                }
                unsure = None;
                // It is synced now, whatever it was.
                sim.mark(states.len() as u64 - 1);
                database = Some(new);
            }
            continue;
        }
        let open = database.as_ref().unwrap();
        let reader = rng.percent(20).then(|| open.read());
        let mut next = states.last().unwrap().clone();
        let mut begun = false;
        let mut go = || -> Result<bool, Error> {
            let mut transaction = open.write(WAIT)?;
            begun = true;
            let many = if rng.percent(15) {
                40
            } else {
                1 + rng.index(5)
            };
            for _ in 0..many {
                // As a statement does: whatever fails after this is undone.
                let point = rng.percent(50).then(|| transaction.savepoint());
                let point = point.transpose()?;
                let before = point.map(|_| next.clone());
                let mut change = |next: &mut State| -> Result<(), Error> {
                    for _ in 0..1 + rng.index(3) {
                        let row = i64::try_from(rng.below(60)).unwrap();
                        if rng.percent(30) {
                            transaction.remove_row(ROOT, row)?;
                            next.remove(&row);
                        } else {
                            let value = i64::try_from(step).unwrap();
                            let large = if rng.percent(10) { 5000 } else { 200 };
                            let size = rng.index(large);
                            transaction.put_row(ROOT, row, &record(value, size))?;
                            next.insert(row, (value, size));
                        }
                    }
                    Ok(())
                };
                let changed = change(&mut next);
                let Some((point, before)) = point.zip(before) else {
                    changed?;
                    continue;
                };
                if changed.is_err() || rng.percent(30) {
                    transaction.roll_back(point)?;
                    next = before;
                }
                if rng.percent(70) {
                    transaction.release(point)?;
                }
            }
            if rng.percent(15) {
                return Ok(false);
            }
            // Before, as a power cut can keep it before it is acknowledged.
            if durability == Durability::Normal {
                states.push(next.clone());
            }
            transaction.commit()?;
            Ok(true)
        };
        match go() {
            Ok(true) => {
                if durability == Durability::Full {
                    if next != *states.last().unwrap() {
                        states.push(next);
                    }
                    sim.mark(states.len() as u64 - 1);
                }
            }
            Ok(false) => {}
            Err(Error::Stopped) => {
                // In the commit itself, if it found that another sync failed.
                if begun {
                    unsure = Some(next);
                }
                drop(reader);
                database = None;
                continue;
            }
            Err(Error::Io(_)) => unsure = Some(next),
            Err(error) => panic!("{error}"),
        }
        if let Some(reader) = reader {
            state(&reader).ok();
        }
        if rng.percent(6) {
            // A program that ends, with and without closing.
            let ended = database.take().unwrap();
            if rng.percent(50) && ended.close().is_ok() && durability == Durability::Normal {
                sim.mark(states.len() as u64 - 1);
            }
        } else if let Ok(found) = state(&open.read()) {
            assert_eq!(found, *states.last().unwrap());
        }
    }
}

fn cut_everywhere(sim: &SimStorage, states: &[State], random: u64, last_only: bool) {
    let log = sim.log();
    let (cuts, failed) = power_cuts(&log, random, 8, &|_, cut| {
        let (_, found) = opened(memory(&cut.files))?;
        let from = usize::try_from(cut.mark).unwrap();
        // The one after can have been on its way.
        let until = if last_only { from + 2 } else { states.len() };
        let possible = &states[from..until.min(states.len())];
        if !possible.contains(&found) {
            let known = states.iter().position(|state| *state == found);
            return Err(format!("at commit {from}, found {known:?}"));
        }
        Ok(())
    })
    .unwrap();
    assert!(cuts > log.ops.len());
    assert!(
        failed.is_empty(),
        "{} of {cuts}: {:?}",
        failed.len(),
        failed[0]
    );
}

#[test]
fn power_cuts_during_commits_and_checkpoints() {
    std::thread::scope(|scope| {
        for seed in 1..=4 {
            scope.spawn(move || {
                let sim = SimStorage::default();
                let mut states = vec![State::new()];
                workload(&sim, &mut states, seed, Durability::Full, 90);
                assert!(states.len() > 40);
                cut_everywhere(&sim, &states, 3, true);
            });
        }
    });
}

#[test]
fn without_syncs_the_last_commits_can_be_lost_but_nothing_else() {
    for seed in 1..=2 {
        let sim = SimStorage::default();
        let mut states = vec![State::new()];
        workload(&sim, &mut states, seed, Durability::Normal, 90);
        cut_everywhere(&sim, &states, 3, false);
    }
}

/// Recovery is itself cut short, and what follows it too.
#[test]
fn power_cuts_during_recovery() {
    let sim = SimStorage::default();
    let mut states = vec![State::new()];
    workload(&sim, &mut states, 9, Durability::Full, 40);
    let log = sim.log();
    let cuts: Vec<_> = (0..log.ops.len()).step_by(3).collect();
    std::thread::scope(|scope| {
        for part in cuts.chunks(cuts.len().div_ceil(8)) {
            let log = &log;
            scope.spawn(move || {
                for cut in part {
                    let files = log.image(*cut, Loss::Random(*cut as u64));
                    let again = SimStorage::restart(&files).unwrap();
                    let given = again.log().ops.len();
                    let (database, before) = opened(&again).unwrap();
                    let recovered = again.log().ops.len();
                    let mut transaction = database.write(WAIT).unwrap();
                    transaction.put_row(ROOT, 5, &record(999, 1500)).unwrap();
                    let mut after = before.clone();
                    after.insert(5, (999, 1500));
                    transaction.commit().unwrap();
                    let done = again.log().ops.len();
                    drop(database);

                    let mut disk = Disk::default();
                    for (index, op) in again.log().ops.iter().enumerate() {
                        disk.apply(op);
                        // From the files as they were given.
                        if index + 1 < given {
                            continue;
                        }
                        for seed in 0..5 {
                            let loss = match seed {
                                0 => Loss::Everything,
                                1 => Loss::AllButNewest,
                                _ => Loss::Random(seed + index as u64 * 31),
                            };
                            let (_, found) = opened(memory(&disk.image(loss))).unwrap();
                            let early = index + 1 < done && found == before;
                            let late = index + 1 > recovered && found == after;
                            assert!(early || late, "{cut} {index} {loss:?}");
                        }
                    }
                }
            });
        }
    });
}

/// Every operation fails in turn. The program goes on, and then the power is
/// cut everywhere.
#[test]
fn failures_at_every_operation() {
    let count = |kind| {
        let sim = SimStorage::default();
        workload(&sim, &mut vec![State::new()], 6, Durability::Full, 40);
        sim.faults.count(kind)
    };
    let mut faults = Vec::new();
    for kind in [
        Kind::Read,
        Kind::Write,
        Kind::Sync,
        Kind::Truncate,
        Kind::Remove,
    ] {
        let count = count(kind);
        assert!(count > 0, "{kind:?}");
        let step = if kind == Kind::Read { 9 } else { 1 };
        for nth in (0..count).step_by(step) {
            faults.push(Fault {
                kind,
                nth,
                repeat: Repeat::Once,
            });
        }
        faults.push(Fault {
            kind,
            nth: count / 2,
            repeat: Repeat::Always,
        });
    }
    std::thread::scope(|scope| {
        for part in faults.chunks(faults.len().div_ceil(8)) {
            scope.spawn(move || {
                for fault in part {
                    let sim = SimStorage::default();
                    sim.faults.plan(Some(*fault));
                    let mut states = vec![State::new()];
                    workload(&sim, &mut states, 6, Durability::Full, 40);
                    let log = sim.log();
                    let mut disk = Disk::default();
                    let mut mark = 0;
                    for (index, op) in log.ops.iter().enumerate() {
                        disk.apply(op);
                        if let Op::Mark(number) = op {
                            mark = usize::try_from(*number).unwrap();
                        }
                        // Some of the cuts, others for each fault.
                        if !(index as u64 + fault.nth).is_multiple_of(9) {
                            continue;
                        }
                        for loss in &[Loss::Everything, Loss::Random(index as u64)] {
                            let opened = opened(memory(&disk.image(*loss)));
                            let (_, found) =
                                opened.unwrap_or_else(|why| panic!("{fault:?} {index}: {why}"));
                            // One that failed can still be there, so not only
                            // those that are known.
                            let at = states.iter().rposition(|state| *state == found);
                            assert!(
                                at.is_none_or(|at| at >= mark),
                                "{fault:?} {index}: {at:?} {mark}"
                            );
                        }
                    }
                }
            });
        }
    });
}

/// Several threads commit at once and share syncs.
#[test]
fn power_cuts_with_group_commit() {
    const THREADS: i64 = 4;
    for run in 0..6_u64 {
        let sim = SimStorage::default();
        let database = Database::open(&sim, options(Durability::Full)).unwrap();
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (database, sim) = (&database, &sim);
                scope.spawn(move || {
                    for count in 1..=15 {
                        let mut transaction = database.write(WAIT).unwrap();
                        let record = record(count, 100 * thread.unsigned_abs() as usize);
                        transaction.put_row(ROOT, thread, &record).unwrap();
                        transaction.commit().unwrap();
                        sim.mark((thread * 1000 + count).unsigned_abs());
                    }
                });
            }
        });
        let mut disk = Disk::default();
        let mut known = [0; THREADS as usize];
        for (index, op) in sim.log().ops.iter().enumerate() {
            disk.apply(op);
            if let Op::Mark(number) = op {
                known[(number / 1000) as usize] = (number % 1000) as i64;
            }
            for loss in [
                Loss::Everything,
                Loss::Nothing,
                Loss::Random(run * 7919 + index as u64),
            ] {
                let (_, found) = opened(memory(&disk.image(loss))).unwrap();
                for (thread, known) in (0..).zip(known) {
                    let there = found.get(&thread).map_or(0, |(count, _)| *count);
                    assert!((known..=known + 1).contains(&there), "{index} {loss:?}");
                }
            }
        }
    }
}

/// SQLite's transaction was cut short after it had changed the database. Undoing
/// that is cut short as well, at every operation, and done again.
#[test]
fn power_cuts_while_undoing_a_journal() {
    let sim = SimStorage::default();
    let mut states = vec![State::new()];
    workload(&sim, &mut states, 3, Durability::Full, 30);
    let (database, before) = opened(&sim).unwrap();
    assert!(database.close().unwrap());
    let mut files = sim.log().image(sim.log().ops.len(), Loss::Nothing);
    let sound = files[&FileId(0)].clone();
    let pages = sound.len() / 1024;
    assert!(pages > 10);
    // Every page is changed, and one is added.
    files.insert(FileId(0), vec![0xee; (pages + 1) * 1024]);
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    for word in [pages as u32, 5, pages as u32, 512, 1024] {
        journal.extend(word.to_be_bytes());
    }
    journal.resize(512, 0);
    for (number, page) in (1_u32..).zip(sound.chunks(1024)) {
        let bytes = [824, 624, 424, 224, 24].map(|at| u32::from(page[at]));
        journal.extend(number.to_be_bytes());
        journal.extend(page);
        journal.extend((5 + bytes.iter().sum::<u32>()).to_be_bytes());
    }
    files.insert(FileId(2), journal);

    // The program died, so the system still has what it did not sync.
    let again = SimStorage::default();
    for (role, id) in [(Role::Journal, 2), (Role::Database, 0)] {
        again.write(role, 0, &files[&FileId(id)]).unwrap();
    }
    let given = again.log().ops.len();
    let (database, found) = opened(&again).unwrap();
    assert_eq!(found, before);
    let mut transaction = database.write(WAIT).unwrap();
    transaction.put_row(ROOT, 77, &record(1, 1)).unwrap();
    transaction.commit().unwrap();
    let committed = again.log().ops.len();
    // Now the database file is newer than the journal, should that come back.
    assert!(database.close().unwrap());
    let log = again.log();
    let mut disk = Disk::default();
    let journal_synced = Op::Sync(FileId(2));
    assert_eq!(log.ops[given], journal_synced, "before anything is written");
    for (index, op) in log.ops.iter().enumerate() {
        disk.apply(op);
        if index < given || !log.ops[..=index].contains(&journal_synced) {
            continue;
        }
        for seed in 0..8 {
            let loss = match seed {
                0 => Loss::Everything,
                1 => Loss::AllButNewest,
                2 => Loss::Nothing,
                _ => Loss::Random(seed + index as u64 * 31),
            };
            let image = disk.image(loss);
            if !image.contains_key(&FileId(0)) {
                // Not even its name was written: nothing to undo.
                continue;
            }
            let (_, mut found) =
                opened(memory(&image)).unwrap_or_else(|why| panic!("{index} {loss:?}: {why}"));
            let there = found.remove(&77).is_some();
            assert!(there || index + 1 < committed, "{index} {loss:?}");
            assert_eq!(found, before, "{index} {loss:?}");
        }
    }
}

/// Another program committed in rollback mode and synced none of it: neither the
/// database nor that its journal is gone. If that came back after a commit of
/// ours, it would undo pages below our WAL.
#[test]
fn what_another_program_did_not_sync_is_safe_before_we_write() {
    let source = SimStorage::default();
    let (database, _) = opened(&source).unwrap();
    let mut transaction = database.write(WAIT).unwrap();
    for id in 0..40 {
        transaction.put_row(ROOT, id, &record(1, 100)).unwrap();
    }
    transaction.commit().unwrap();
    assert!(database.close().unwrap());
    let files = source.log().image(source.log().ops.len(), Loss::Nothing);
    let mut content = files[&FileId(0)].clone();
    content[18..20].fill(1);

    for removed in [true, false] {
        let sim = SimStorage::default();
        // An older state, and the journal of the commit after it.
        let mut old = content.clone();
        old[1024..].fill(0xee);
        let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
        let pages = (content.len() / 1024) as u32;
        for word in [1, 5, pages, 512, 1024] {
            journal.extend(word.to_be_bytes());
        }
        journal.resize(512, 0);
        journal.extend(2_u32.to_be_bytes());
        journal.extend([0xee; 1024]);
        journal.extend((5 + 5 * 0xee_u32).to_be_bytes());
        for (role, bytes) in [(Role::Database, &old), (Role::Journal, &journal)] {
            sim.write(role, 0, bytes).unwrap();
            sim.sync(role).unwrap();
        }
        sim.write(Role::Database, 0, &content).unwrap();
        if removed {
            sim.remove(Role::Journal).unwrap();
        } else {
            sim.write(Role::Journal, 0, &[0; 28]).unwrap();
        }

        let (database, mut expected) = opened(&sim).unwrap();
        // From here on, what was found is as good as committed.
        let start = sim.log().ops.len();
        let mut transaction = database.write(WAIT).unwrap();
        transaction.put_row(ROOT, 99, &record(1, 1)).unwrap();
        transaction.commit().unwrap();
        let committed = sim.log().ops.len();
        assert!(database.close().unwrap());
        let last = expected.clone();
        expected.insert(99, (1, 1));
        for at in start..=sim.log().ops.len() {
            for loss in [Loss::Everything, Loss::AllButNewest, Loss::Nothing] {
                let image = sim.log().image(at, loss);
                let (_, found) = opened(memory(&image)).unwrap();
                let sound = found == expected || at < committed && found == last;
                assert!(sound, "{removed} {at} {loss:?}");
            }
        }
    }
}
