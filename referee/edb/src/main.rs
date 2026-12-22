//! Power cuts at every write of an edb workload.
//!
//! edb runs unmodified under `strace`, over its real file code. After each cut
//! it must open, pass its own check, and hold every acknowledged commit whole.
//!
//! `referee-edb <directory> [seed] [commits]`, with an empty directory.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use otf_edb::{
    CmpOp, ColumnDef, Database, Delete, Expr, Insert, IoBackend, Request, Select, Selector, Stage,
    TableDef, TableRef, TypeKind, Value,
};
use otf_sqldb_sim::{Cut, Failed, Rng, power_cuts, trace};

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("referee-edb: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<bool, String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let number = |index: usize, default: u64| {
        let text = arguments.get(index);
        text.map_or(Ok(default), |text| text.parse().map_err(|_| "not a number"))
    };
    let directory = PathBuf::from(arguments.first().ok_or("no directory")?);
    let (seed, commits) = (number(1, 1)?, number(2, 60)?);
    if arguments.get(3).is_some_and(|word| word == "worker") {
        return work(&directory.join("a.edb"), seed, commits).map(|()| true);
    }
    simulate(&directory, seed, commits)
}

/// One change of a transaction.
enum Change {
    Put(i64, String),
    /// Every row at or above this.
    Cut(i64),
}

fn workload(seed: u64, commits: u64) -> Vec<Vec<Change>> {
    let mut rng = Rng::new(seed);
    let mut next = 0;
    let mut transaction = |_| {
        let mut changes = Vec::new();
        for _ in 0..1 + rng.index(4) {
            if next > 20 && rng.percent(15) {
                next -= i64::try_from(rng.below(15)).unwrap_or(0);
                changes.push(Change::Cut(next));
            }
            let text = format!("{next:04}").repeat(rng.index(200));
            changes.push(Change::Put(next, text));
            next += 1;
        }
        changes
    };
    (1..commits).map(&mut transaction).collect()
}

fn create<B: IoBackend + 'static>(db: &Database<B>) -> Result<(), otf_edb::Error> {
    let columns = vec![
        ColumnDef::new("id", TypeKind::I64),
        ColumnDef::new("text", TypeKind::Text),
    ];
    db.create_table(TableDef::new("kv", columns, vec!["id"]))
}

fn request(change: &Change) -> Request {
    match change {
        Change::Put(id, text) => Request::Insert(Insert {
            table: "kv".into(),
            rows: vec![vec![
                ("id".into(), Value::I64(*id)),
                ("text".into(), Value::Text(text.clone())),
            ]],
        }),
        Change::Cut(id) => Request::Delete(Delete {
            table: "kv".into(),
            selector: Some(Selector::Where(Expr::Cmp {
                op: CmpOp::Gte,
                lhs: Box::new(Expr::Column {
                    table: None,
                    column: "id".into(),
                }),
                rhs: Box::new(Expr::Literal(Value::I64(*id))),
            })),
        }),
    }
}

/// Does the workload, writing `ack <n>` after commit `n`.
fn work(path: &Path, seed: u64, commits: u64) -> Result<(), String> {
    let db = Database::create(path).map_err(|error| error.to_string())?;
    let mut out = std::io::stdout();
    let mut ack = |number: usize| {
        let line = format!("ack {number}\n");
        out.write_all(line.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|error| error.to_string())
    };
    create(&db).map_err(|error| error.to_string())?;
    ack(1)?;
    for (index, changes) in workload(seed, commits).iter().enumerate() {
        db.transaction(changes.iter().map(request).collect())
            .map_err(|error| error.to_string())?;
        ack(index + 2)?;
    }
    db.close();
    Ok(())
}

type State = BTreeMap<i64, String>;

/// The states after each commit: no table, an empty one, and so on.
fn states(seed: u64, commits: u64) -> Vec<Option<State>> {
    let mut state = State::new();
    let mut states = vec![None, Some(state.clone())];
    for changes in workload(seed, commits) {
        for change in changes {
            match change {
                Change::Put(id, text) => {
                    state.insert(id, text);
                }
                Change::Cut(id) => {
                    state.split_off(&id);
                }
            }
        }
        states.push(Some(state.clone()));
    }
    states
}

fn read<B: IoBackend + 'static>(db: &Database<B>) -> Result<Option<State>, String> {
    let inspection = db.inspect().map_err(|error| error.to_string())?;
    if inspection.tables.is_empty() {
        return Ok(None);
    }
    let scan = Stage::Scan(TableRef {
        table: "kv".into(),
        alias: None,
    });
    let rows = db
        .execute(&Request::Select(Select::Pipeline(vec![scan])))
        .map_err(|error| error.to_string())?;
    let mut state = State::new();
    for row in rows.rows() {
        let id = row.get_i64("id").map_err(|error| error.to_string())?;
        let text = row.get_text("text").map_err(|error| error.to_string())?;
        state.insert(id.unwrap_or(-1), text.unwrap_or_default().to_owned());
    }
    Ok(Some(state))
}

fn simulate(directory: &Path, seed: u64, commits: u64) -> Result<bool, String> {
    let live = directory.join("live");
    std::fs::create_dir(&live).map_err(|error| error.to_string())?;
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let path = live.to_str().ok_or("the directory is not UTF-8")?;
    let (seed_text, commits_text) = (seed.to_string(), commits.to_string());
    let arguments = [path, &seed_text, &commits_text, "worker"];
    let trace = trace::record(&program, &arguments, &live, directory, &[])?;
    let states = states(seed, commits);
    let file = trace
        .names
        .iter()
        .find_map(|(file, name)| (name == "a.edb").then_some(*file))
        .ok_or("the workload wrote no database")?;
    let rooms: Vec<PathBuf> = (0..8)
        .map(|room| directory.join(format!("{room}.edb")))
        .collect();
    let check = |thread: usize, cut: &Cut| {
        let Some(bytes) = cut.files.get(&file) else {
            return if cut.mark == 0 {
                Ok(())
            } else {
                Err("the file is gone".to_owned())
            };
        };
        std::fs::write(&rooms[thread], bytes).map_err(|error| error.to_string())?;
        let db = match Database::open(&rooms[thread]) {
            Ok(db) => db,
            // Until the first commit there may be no database yet.
            Err(_) if cut.mark == 0 => return Ok(()),
            Err(error) => return Err(format!("cannot be opened: {error}")),
        };
        db.check().map_err(|error| format!("damaged: {error}"))?;
        let found = read(&db)?;
        let mark = usize::try_from(cut.mark).unwrap_or(usize::MAX);
        match states.iter().position(|state| *state == found) {
            None => Err("a state that never was".to_owned()),
            Some(state) if state < mark => Err("acknowledged commits lost".to_owned()),
            Some(state) if state > mark + 1 => Err("commits that never happened".to_owned()),
            Some(_) => Ok(()),
        }
    };
    let (cuts, failed) = power_cuts(&trace.log, 12, rooms.len(), &check)?;
    println!(
        "# edb and power cuts\n\n{commits} commits (seed {seed}), {} operations, {cuts} power cuts, {} not survived.",
        trace.log.ops.len(),
        failed.len()
    );
    let mut kinds: BTreeMap<&str, (usize, &Failed)> = BTreeMap::new();
    for cut in &failed {
        kinds.entry(&cut.why).or_insert((0, cut)).0 += 1;
    }
    for (why, (count, first)) in kinds {
        println!(
            "\n### {why}\n\n{count} cuts. The first, after operation {}, {:?}.",
            first.at, first.loss
        );
    }
    Ok(failed.is_empty())
}
