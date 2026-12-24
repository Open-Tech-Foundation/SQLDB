//! The command line of the referee. `tasks.toml` holds the runs that matter.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use sqldb_referee::engine::Kind;
use sqldb_referee::pool::unescape;
use sqldb_referee::{
    crash, diff, features, generate, integrity, read, resolve, results, slt, speed, syntax, writes,
};

const USAGE: &str = "\
referee diff <engine> [--seed N] [--cases N] [--seconds N] [--jobs N] [--report FILE]
    Random statements, compared with SQLite. --only runs the one case of --seed.

referee slt <engine> --scripts DIR [--every N] [--silence N] [--jobs N] [--report FILE]
    The SQL Logic Test corpus: one of every N scripts.

referee crash <engine> [--seed N] [--commits N] [--random N] [--jobs N] [--report FILE]
    Records a workload's writes with strace and cuts the power at each of them.

referee read [--cases N] [--seed N] [--scripts DIR] [--files DIR] [--jobs N] [--report FILE]
    Databases read by SQLDB: random ones, those the scripts of the corpus make,
    and copies of those found in each DIR, which are separated by commas.

referee resolve [--file FILE] [--seed N] [--seconds N] [--jobs N] [--report FILE]
    What the names in random statements mean, or in those of FILE.

referee results [--file FILE] [--seed N] [--seconds N] [--jobs N] [--report FILE]
    The results of random queries of one table, or of those in FILE.
referee writes [--file FILE] [--seed N] [--seconds N] [--jobs N] [--report FILE]
    What random statements that write do, or those in FILE.

referee integrity [--file FILE] [--seed N] [--seconds N] [--jobs N] [--report FILE]
    What `integrity_check` and its like say of databases that do not fit together,
    random ones or those of the scripts in FILE.

referee syntax [--seed N] [--seconds N] [--scripts DIR] [--every N] [--jobs N] [--report FILE]
    Our parser beside SQLite's: broken statements, random expressions, and the
    statements of the corpus.

referee speed --files DIR [--rounds N] [--millis N] [--rows N] [--report FILE]
    Commits and rows per second beside SQLite. DIR must be on a real disk.

referee features [--file FILE] [--why] [--write FILE]
    What SQLDB and Turso can do of what SQLite can. Into FILE it goes between the
    marks for it. --why says what each lacks or does differently.

Engines: sqlite, turso, sqldb, planted:<fault>
Exit code 1 means differences were found; 2, that the tool itself failed.";

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("referee: {error}");
            ExitCode::from(2)
        }
    }
}

/// The options after the engine.
struct Options<'a>(&'a [String]);

impl Options<'_> {
    fn text(&self, name: &str) -> Result<Option<&str>, String> {
        let Some(at) = self.0.iter().position(|argument| argument == name) else {
            return Ok(None);
        };
        let value = self.0.get(at + 1).ok_or(format!("{name} needs a value"))?;
        Ok(Some(value))
    }

    fn number(&self, name: &str, default: u64) -> Result<u64, String> {
        match self.text(name)? {
            None => Ok(default),
            Some(text) => text.parse().map_err(|_| format!("{name}: not a number")),
        }
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|argument| argument == name)
    }

    fn report(&self, text: &str) -> Result<(), String> {
        println!("{text}");
        if let Some(path) = self.text("--report")? {
            let path = PathBuf::from(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            std::fs::write(&path, text).map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn jobs() -> u64 {
    std::thread::available_parallelism().map_or(4, |count| count.get() as u64)
}

fn read_files(options: &Options<'_>) -> Result<bool, String> {
    let first = options.number("--seed", 0)?;
    let cases = options.number("--cases", 1000)?;
    let mut sources: Vec<_> = (first..first.saturating_add(cases))
        .map(read::Source::Generated)
        .collect();
    if let Some(root) = options.text("--scripts")? {
        let every = usize::try_from(options.number("--every", 1)?).unwrap_or(1);
        let scripts = slt::scripts(&PathBuf::from(root), every)?;
        sources.extend(scripts.into_iter().map(read::Source::Script));
    }
    for root in options.text("--files")?.unwrap_or_default().split(',') {
        if !root.is_empty() {
            let files = read::files(&PathBuf::from(root))?;
            sources.extend(files.into_iter().map(read::Source::File));
        }
    }
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let summary = read::many(&sources, jobs)?;
    options.report(&read::summarize(&summary))?;
    if summary.files.is_empty() && summary.findings.is_empty() {
        return Err("nothing was compared".into());
    }
    Ok(summary.findings.is_empty())
}

fn read_syntax(options: &Options<'_>) -> Result<bool, String> {
    let mut scripts = Vec::new();
    if let Some(root) = options.text("--scripts")? {
        let every = usize::try_from(options.number("--every", 1)?).unwrap_or(1);
        scripts = slt::scripts(&PathBuf::from(root), every)?;
    }
    let time = Duration::from_secs(options.number("--seconds", 20)?);
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let summary = syntax::many(options.number("--seed", 0)?, time, &scripts, jobs)?;
    options.report(&syntax::summarize(&summary))?;
    Ok(summary.findings.is_empty())
}

fn read_queries(options: &Options<'_>) -> Result<bool, String> {
    let time = Duration::from_secs(options.number("--seconds", 20)?);
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let directory = std::env::temp_dir().join(format!("referee-resolve-{}", std::process::id()));
    let summary = match options.text("--file")? {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| resolve::these(&directory, &text)),
        None => resolve::many(&directory, options.number("--seed", 0)?, time, jobs),
    };
    let _ = std::fs::remove_dir_all(&directory);
    let summary = summary?;
    options.report(&resolve::summarize(&summary))?;
    Ok(summary.findings.is_empty())
}

fn read_results(options: &Options<'_>) -> Result<bool, String> {
    let time = Duration::from_secs(options.number("--seconds", 20)?);
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let directory = std::env::temp_dir().join(format!("referee-results-{}", std::process::id()));
    let summary = match options.text("--file")? {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| results::these(&directory, &text)),
        None => results::many(&directory, options.number("--seed", 0)?, time, jobs),
    };
    let _ = std::fs::remove_dir_all(&directory);
    let summary = summary?;
    options.report(&results::summarize(&summary))?;
    Ok(summary.findings.is_empty())
}

fn read_writes(options: &Options<'_>) -> Result<bool, String> {
    let time = Duration::from_secs(options.number("--seconds", 20)?);
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let directory = std::env::temp_dir().join(format!("referee-writes-{}", std::process::id()));
    let summary = match options.text("--file")? {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| writes::these(&directory, &text)),
        None => writes::many(&directory, options.number("--seed", 0)?, time, jobs),
    };
    let _ = std::fs::remove_dir_all(&directory);
    let summary = summary?;
    options.report(&writes::summarize(&summary))?;
    Ok(summary.findings.is_empty())
}

fn read_integrity(options: &Options<'_>) -> Result<bool, String> {
    let time = Duration::from_secs(options.number("--seconds", 20)?);
    let jobs = usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1);
    let directory = std::env::temp_dir().join(format!("referee-integrity-{}", std::process::id()));
    let summary = match options.text("--file")? {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|error| error.to_string())
            .and_then(|text| integrity::these(&directory, &text)),
        None => integrity::many(&directory, options.number("--seed", 0)?, time, jobs),
    };
    let _ = std::fs::remove_dir_all(&directory);
    let summary = summary?;
    options.report(&integrity::summarize(&summary))?;
    Ok(summary.findings.is_empty())
}

fn run(arguments: &[String]) -> Result<bool, String> {
    if arguments.first().is_some_and(|command| command == "read") {
        return read_files(&Options(&arguments[1..]));
    }
    if arguments
        .first()
        .is_some_and(|command| command == "resolve")
    {
        return read_queries(&Options(&arguments[1..]));
    }
    if arguments
        .first()
        .is_some_and(|command| command == "results")
    {
        return read_results(&Options(&arguments[1..]));
    }
    if arguments.first().is_some_and(|command| command == "writes") {
        return read_writes(&Options(&arguments[1..]));
    }
    if arguments
        .first()
        .is_some_and(|command| command == "integrity")
    {
        return read_integrity(&Options(&arguments[1..]));
    }
    if arguments
        .first()
        .is_some_and(|command| command == "features")
    {
        let found = match Options(&arguments[1..]).text("--file")? {
            None => features::compare(features::FEATURES)?,
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
                features::compare(&text)?
            }
        };
        if arguments.iter().any(|argument| argument == "--why") {
            for own in &found {
                own.why
                    .iter()
                    .for_each(|why| println!("{}\n  {why}\n", own.name));
            }
            return Ok(true);
        }
        let table = features::table(&found);
        match Options(&arguments[1..]).text("--write")? {
            None => print!("{table}"),
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
                let text = features::put(&text, &table)?;
                std::fs::write(path, text).map_err(|error| error.to_string())?;
            }
        }
        return Ok(true);
    }
    if arguments.first().is_some_and(|command| command == "syntax") {
        return read_syntax(&Options(&arguments[1..]));
    }
    if arguments.first().is_some_and(|command| command == "speed") {
        let options = Options(&arguments[1..]);
        let folder = PathBuf::from(options.text("--files")?.ok_or("--files is missing")?);
        let length = Duration::from_millis(options.number("--millis", 1500)?);
        let rows = u32::try_from(options.number("--rows", 100_000)?).map_err(|e| e.to_string())?;
        let table = speed::measure(&folder, options.number("--rounds", 3)?, length, rows)?;
        return options.report(&table).map(|()| true);
    }
    let (Some(command), Some(engine)) = (arguments.first(), arguments.get(1)) else {
        return Err(USAGE.into());
    };
    let kind = Kind::parse(engine)?;
    let options = Options(&arguments[2..]);
    let number = |index: usize| {
        let text = arguments.get(index).ok_or("an argument is missing")?;
        text.parse::<u64>().map_err(|error| error.to_string())
    };
    match command.as_str() {
        "diff" if options.has("--only") => {
            diff::one(kind, generate::case(options.number("--seed", 0)?))
        }
        "diff" => {
            let plan = diff::Plan {
                kind,
                first: options.number("--seed", 0)?,
                cases: options.number("--cases", u64::MAX / 2)?,
                seconds: options.number("--seconds", 40)?,
                jobs: options.number("--jobs", jobs())?,
            };
            let summary = diff::many(plan)?;
            options.report(&diff::summarize(plan, &summary))?;
            if summary.compared == 0 && summary.groups.is_empty() {
                return Err("nothing was compared".into());
            }
            Ok(summary.groups.is_empty())
        }
        "diff-worker" => {
            diff::work(kind, number(2)?, number(3)?, number(4)?, number(5)?).map(|()| true)
        }
        "diff-case" => {
            let text = arguments.get(2).ok_or("no statements")?;
            let statements = unescape(text).split('\0').map(str::to_owned).collect();
            let scratch = sqldb_referee::pool::Scratch::new().map_err(|error| error.to_string())?;
            diff::run(kind, statements, &scratch).map(|_| true)
        }
        "slt" => {
            let root = options.text("--scripts")?.ok_or("--scripts is missing")?;
            let every = usize::try_from(options.number("--every", 1)?).unwrap_or(1);
            let scripts = slt::scripts(&PathBuf::from(root), every)?;
            let silence = Duration::from_secs(options.number("--silence", 60)?);
            let jobs = options.number("--jobs", jobs())?;
            let summary = slt::many(kind, &scripts, jobs, silence)?;
            options.report(&slt::summarize(kind, &summary))?;
            if summary.passed == 0 && summary.groups.is_empty() {
                return Err("nothing was compared".into());
            }
            Ok(summary.groups.is_empty())
        }
        "slt-worker" => {
            let path = arguments.get(2).ok_or("no script")?;
            let skip = arguments.get(3).map_or("", String::as_str);
            let skip = skip
                .split(',')
                .filter_map(|line| line.parse().ok())
                .collect();
            slt::work(kind, &PathBuf::from(path), &skip).map(|()| true)
        }
        "crash" => {
            let plan = crash::Plan {
                kind,
                seed: options.number("--seed", 1)?,
                commits: options.number("--commits", 40)?,
                random: options.number("--random", 6)?,
                jobs: usize::try_from(options.number("--jobs", jobs())?).unwrap_or(1),
            };
            let summary = crash::simulate(plan)?;
            options.report(&crash::summarize(plan, &summary))?;
            Ok(summary.groups.is_empty())
        }
        "crash-worker" => {
            let path = arguments.get(2).ok_or("no database")?;
            crash::work(kind, &PathBuf::from(path), number(3)?, number(4)?).map(|()| true)
        }
        _ => Err(USAGE.into()),
    }
}
