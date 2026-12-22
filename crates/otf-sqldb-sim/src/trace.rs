//! Reads what a program did to its files from an `strace` of it.
//!
//! The trace must be taken with [`STRACE`], and hold a program that keeps its
//! files in one directory. It marks a point in the log, such as a commit being
//! acknowledged, by writing the line `ack <number>` to standard output.
//!
//! A way of changing a file that this does not model is an error, never
//! skipped: a missed write would make every later result worthless.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use crate::{FileId, Log, Op};

/// The options `strace` must be given, before `-o <file>` and the program.
pub const STRACE: [&str; 8] = [
    "-f",
    "-yy",
    "-xx",
    "-s",
    "16777216",
    "-e",
    "signal=none",
    "-e",
];

/// The option that follows [`STRACE`]: the calls to record.
pub const CALLS: &str = "trace=open,openat,openat2,creat,write,writev,pwrite64,pwritev,pwritev2,\
fsync,fdatasync,sync_file_range,ftruncate,truncate,fallocate,unlink,unlinkat,rename,renameat,\
renameat2,link,linkat,mmap,copy_file_range,sendfile,splice,io_uring_setup,io_setup";

/// A program's changes to the files in one directory.
#[derive(Debug, Clone, Default)]
pub struct Trace {
    /// What it did.
    pub log: Log,
    /// The name of each file, without the directory.
    pub names: BTreeMap<FileId, String>,
}

/// Runs a program under `strace` and reads the trace. `directory` is where the
/// program keeps its files; `ignore` is as in [`parse`]. The trace itself is
/// written to `scratch`, which must be another directory.
///
/// # Errors
///
/// When `strace` or the program fails, or the trace cannot be understood.
pub fn record(
    program: &Path,
    arguments: &[&str],
    directory: &Path,
    scratch: &Path,
    ignore: &[&str],
) -> Result<Trace, String> {
    let text = |error: std::io::Error| error.to_string();
    let directory = directory.canonicalize().map_err(text)?;
    let output = scratch.join("strace.txt");
    let ran = Command::new("strace")
        .args(STRACE)
        .arg(CALLS)
        .arg("-o")
        .arg(&output)
        .arg(program)
        .args(arguments)
        .output()
        .map_err(|error| format!("cannot run strace: {error}"))?;
    if !ran.status.success() {
        let why = String::from_utf8_lossy(&ran.stderr);
        return Err(format!("the traced program failed: {}: {why}", ran.status));
    }
    let trace = std::fs::read_to_string(&output).map_err(text)?;
    std::fs::remove_file(&output).map_err(text)?;
    let directory = directory.to_str().ok_or("the directory is not UTF-8")?;
    parse(&trace, directory, ignore)
}

/// Reads a trace. `directory` is the absolute path of the program's directory,
/// without links. Files whose names end in one of `ignore` are left out: only
/// for files that hold nothing a power cut could matter to.
///
/// # Errors
///
/// When a line cannot be understood, or changes a file in a way that is not
/// modelled. The text names the line.
pub fn parse(text: &str, directory: &str, ignore: &[&str]) -> Result<Trace, String> {
    let mut reader = Reader {
        directory: format!("{}/", directory.trim_end_matches('/')),
        ignore,
        trace: Trace::default(),
        started: BTreeMap::new(),
    };
    for (index, line) in text.lines().enumerate() {
        reader.line(line).map_err(|error| {
            let start: String = line.chars().take(120).collect();
            format!("line {}: {error}: {start}", index.saturating_add(1))
        })?;
    }
    Ok(reader.trace)
}

struct Reader<'a> {
    directory: String,
    ignore: &'a [&'a str],
    trace: Trace,
    /// Calls another thread interrupted: the text so far, and how many
    /// operations the log had.
    started: BTreeMap<String, (String, usize)>,
}

enum Target {
    /// One of the program's files.
    File(FileId),
    /// The directory itself.
    Directory,
    /// Anything else.
    Other,
}

impl Reader<'_> {
    fn line(&mut self, line: &str) -> Result<(), String> {
        let (thread, rest) = match line.split_once(' ') {
            Some((pid, rest)) if pid.bytes().all(|byte| byte.is_ascii_digit()) => {
                (pid, rest.trim_start())
            }
            _ => ("", line),
        };
        if rest.is_empty() || rest.starts_with("+++") || rest.starts_with("---") {
            return Ok(());
        }
        if let Some(call) = rest.strip_suffix("<unfinished ...>") {
            let length = self.trace.log.ops.len();
            self.started
                .insert(thread.to_owned(), (call.to_owned(), length));
            return Ok(());
        }
        if let Some(resumed) = rest.strip_prefix("<... ") {
            let (_, tail) = resumed
                .split_once(" resumed>")
                .ok_or("not a resumed call")?;
            let (mut call, before) = self
                .started
                .remove(thread)
                .ok_or("resumed without a start")?;
            call.push_str(tail);
            return self.call(&call, Some(before));
        }
        self.call(rest, None)
    }

    /// One finished call. `before` is the length of the log when it started, if
    /// other threads ran meanwhile.
    fn call(&mut self, call: &str, before: Option<usize>) -> Result<(), String> {
        let (name, rest) = call.split_once('(').ok_or("not a call")?;
        let (arguments, result) = rest.rsplit_once(") = ").ok_or("no result")?;
        let result = result.split_whitespace().next().unwrap_or_default();
        // A failed call changed nothing; one cut off by exit has no result.
        // Open returns `3<path>`, mmap an address.
        if result.starts_with('-') || result == "?" {
            return Ok(());
        }
        match name {
            "open" | "openat" | "openat2" | "creat" => self.open(name, arguments, result),
            "write" | "writev" => self.sequential_write(arguments, result),
            "pwrite64" | "pwritev" | "pwritev2" => {
                let Target::File(file) = self.descriptor(arguments)? else {
                    return Ok(());
                };
                let tail = arguments
                    .rsplit_once(['"', ']'])
                    .map_or("", |(_, tail)| tail);
                // `, length, offset` or `, buffers, offset[, flags]`.
                let mut numbers = tail.split(',').map(str::trim).skip(2);
                let at = number(numbers.next())?;
                if numbers.next().is_some_and(|flags| flags != "0") {
                    return Err("write flags are not modelled".into());
                }
                let mut bytes = strings(arguments)?.concat();
                bytes.truncate(number(Some(result))?);
                self.push(Op::Write { file, at, bytes });
                Ok(())
            }
            "fsync" | "fdatasync" => {
                let op = match self.descriptor(arguments)? {
                    Target::File(file) => Op::Sync(file),
                    Target::Directory => Op::SyncDirectory,
                    Target::Other => return Ok(()),
                };
                // What another thread wrote after this sync began may not be
                // covered by it.
                if before.is_some_and(|before| before != self.trace.log.ops.len()) {
                    return Err("another thread changed files during a sync".into());
                }
                self.push(op);
                Ok(())
            }
            "ftruncate" => {
                if let Target::File(file) = self.descriptor(arguments)? {
                    let size = number(arguments.rsplit(',').next().map(str::trim))?;
                    self.push(Op::Truncate { file, size });
                }
                Ok(())
            }
            "unlink" | "unlinkat" => {
                let path = last_string(arguments)?;
                if let Target::File(file) = self.target(&path) {
                    self.push(Op::Remove(file));
                }
                Ok(())
            }
            "mmap" => {
                let writes = arguments.contains("MAP_SHARED") && arguments.contains("PROT_WRITE");
                if writes && arguments.contains('<') {
                    let path = angle(arguments)?;
                    self.refuse(&path)?;
                }
                Ok(())
            }
            "io_uring_setup" | "io_setup" => Err("asynchronous I/O is not modelled".into()),
            _ => {
                // Any of the paths or descriptors may be the one it changes.
                for path in strings(arguments)?.into_iter().chain(angles(arguments)?) {
                    self.refuse(&String::from_utf8_lossy(&path))?;
                }
                Ok(())
            }
        }
    }

    fn open(&mut self, name: &str, arguments: &str, result: &str) -> Result<(), String> {
        let path = angle(result)?;
        let Target::File(file) = self.target(&path) else {
            return Ok(());
        };
        if arguments.contains("SYNC") {
            return Err("O_SYNC and O_DSYNC are not modelled".into());
        }
        if name == "creat" || arguments.contains("O_CREAT") {
            self.push(Op::Create(file));
        }
        if name == "creat" || arguments.contains("O_TRUNC") {
            self.push(Op::Truncate { file, size: 0 });
        }
        Ok(())
    }

    fn sequential_write(&mut self, arguments: &str, result: &str) -> Result<(), String> {
        if arguments.starts_with("1<") {
            let mut bytes = strings(arguments)?.concat();
            bytes.truncate(number(Some(result))?);
            for line in String::from_utf8_lossy(&bytes).lines() {
                if let Some(mark) = line.strip_prefix("ack ") {
                    let mark = mark.parse().map_err(|_| "not a number after ack")?;
                    self.push(Op::Mark(mark));
                }
            }
            return Ok(());
        }
        match self.descriptor(arguments)? {
            Target::File(_) => Err("a write without an offset is not modelled".into()),
            Target::Directory | Target::Other => Ok(()),
        }
    }

    fn push(&mut self, op: Op) {
        self.trace.log.ops.push(op);
    }

    fn refuse(&mut self, path: &str) -> Result<(), String> {
        match self.target(path) {
            Target::File(_) => Err("this way of changing a file is not modelled".into()),
            Target::Directory | Target::Other => Ok(()),
        }
    }

    fn descriptor(&mut self, arguments: &str) -> Result<Target, String> {
        // A closed or anonymous descriptor has no path.
        let first = arguments.split(',').next().unwrap_or_default();
        if !first.contains('<') {
            return Ok(Target::Other);
        }
        let path = angle(first)?;
        Ok(self.target(&path))
    }

    fn target(&mut self, path: &str) -> Target {
        if path == self.directory.trim_end_matches('/') {
            return Target::Directory;
        }
        let Some(name) = path.strip_prefix(&self.directory) else {
            return Target::Other;
        };
        if self.ignore.iter().any(|end| name.ends_with(end)) {
            return Target::Other;
        }
        let known = self.trace.names.iter().find(|(_, known)| *known == name);
        if let Some((file, _)) = known {
            return Target::File(*file);
        }
        let file = FileId(u32::try_from(self.trace.names.len()).unwrap_or(u32::MAX));
        self.trace.names.insert(file, name.to_owned());
        Target::File(file)
    }
}

fn number(text: Option<&str>) -> Result<usize, String> {
    let text = text.ok_or("a number is missing")?;
    text.parse().map_err(|_| format!("not a number: {text}"))
}

/// The bytes of `\x61\x62`. Descriptors that are not files, such as
/// `pipe:[1]`, are plain text.
fn unhex(text: &str) -> Result<Vec<u8>, String> {
    if !text.starts_with("\\x") {
        return Ok(text.as_bytes().to_vec());
    }
    text.split("\\x")
        .skip(1)
        .map(|pair| u8::from_str_radix(pair, 16).map_err(|_| format!("not a byte: {pair}")))
        .collect()
}

/// Every string in quotes. One that was cut short is an error.
fn strings(text: &str) -> Result<Vec<Vec<u8>>, String> {
    if text.contains("\"...") {
        return Err("strace cut a string short".into());
    }
    // Hex strings hold no quotes, so every second piece is a string.
    text.split('"').skip(1).step_by(2).map(unhex).collect()
}

fn last_string(text: &str) -> Result<String, String> {
    let last = strings(text)?.pop().ok_or("no path")?;
    String::from_utf8(last).map_err(|_| "the path is not UTF-8".into())
}

/// Every `<path>` after a descriptor.
fn angles(text: &str) -> Result<Vec<Vec<u8>>, String> {
    text.split('<')
        .skip(1)
        .filter_map(|rest| rest.split('>').next())
        .map(unhex)
        .collect()
}

fn angle(text: &str) -> Result<String, String> {
    let first = angles(text)?.into_iter().next().ok_or("no path")?;
    String::from_utf8(first).map_err(|_| "the path is not UTF-8".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;

    fn hex(text: &str) -> String {
        text.bytes().fold(String::new(), |mut out, byte| {
            write!(out, "\\x{byte:02x}").unwrap();
            out
        })
    }

    fn db() -> String {
        format!("3<{}>", hex("/d/a.db"))
    }

    fn ops(text: &str) -> Vec<Op> {
        parse(text, "/d", &["-shm"]).unwrap().log.ops
    }

    fn fails(text: &str) -> String {
        parse(text, "/d", &["-shm"]).unwrap_err()
    }

    const A: FileId = FileId(0);

    #[test]
    fn a_commit_is_read_in_order() {
        let (db, path, at) = (db(), hex("a.db"), hex("/d"));
        let text = format!(
            "7 openat(AT_FDCWD<{at}>, \"{path}\", O_RDWR|O_CREAT, 0644) = {db}\n\
             7 pwrite64({db}, \"{}\", 2, 4096) = 2\n\
             7 pwritev({db}, [{{iov_base=\"{}\", iov_len=1}}, {{iov_base=\"{}\", iov_len=1}}], 2, 8) = 2\n\
             7 fdatasync({db}) = 0\n\
             7 write(1<pipe:[5]>, \"{}\", 6) = 6\n\
             7 ftruncate({db}, 3) = 0\n\
             7 fsync(4<{at}>) = 0\n\
             7 unlink(\"{}\") = 0\n\
             7 +++ exited with 0 +++\n",
            hex("hi"),
            hex("a"),
            hex("b"),
            hex("ack 9\n"),
            hex("/d/a.db"),
        );
        let write = |at, bytes: &[u8]| Op::Write {
            file: A,
            at,
            bytes: bytes.to_vec(),
        };
        assert_eq!(
            ops(&text),
            [
                Op::Create(A),
                write(4096, b"hi"),
                write(8, b"ab"),
                Op::Sync(A),
                Op::Mark(9),
                Op::Truncate { file: A, size: 3 },
                Op::SyncDirectory,
                Op::Remove(A),
            ]
        );
    }

    #[test]
    fn a_short_write_keeps_what_was_written() {
        let text = format!("pwrite64({}, \"{}\", 4, 0) = 3", db(), hex("abcd"));
        assert!(matches!(&ops(&text)[0], Op::Write { bytes, .. } if bytes == b"abc"));
    }

    #[test]
    fn failed_calls_and_other_files_change_nothing() {
        let text = format!(
            "pwrite64({}, \"{x}\", 1, 0) = -1 ENOSPC (No space)\n\
             pwrite64(5<{}>, \"{x}\", 1, 0) = 1\n\
             pwrite64(6<{}>, \"{x}\", 1, 0) = 1\n\
             rename(\"{}\", \"{}\") = 0\n",
            db(),
            hex("/d/a.db-shm"),
            hex("/etc/d/a.db"),
            hex("/x"),
            hex("/y"),
            x = hex("x"),
        );
        assert_eq!(ops(&text), []);
    }

    #[test]
    fn calls_split_by_another_thread_are_joined() {
        let db = db();
        let split = |between: &str| {
            format!("1 fsync({db} <unfinished ...>\n{between}1 <... fsync resumed>) = 0\n")
        };
        assert_eq!(ops(&split("")), [Op::Sync(A)]);
        let write = format!("2 pwrite64({db}, \"{}\", 1, 0) = 1\n", hex("x"));
        assert!(fails(&split(&write)).contains("during a sync"));
    }

    #[test]
    fn what_is_not_modelled_is_refused() {
        let (db, name, x) = (db(), hex("/d/a.db"), hex("x"));
        for call in [
            format!("write({db}, \"{x}\", 1) = 1"),
            format!("pwritev2({db}, [{{iov_base=\"{x}\", iov_len=1}}], 1, 0, RWF_DSYNC) = 1"),
            format!("rename(\"{name}\", \"{x}\") = 0"),
            format!("fallocate({db}, 0, 0, 4096) = 0"),
            format!("openat(AT_FDCWD<{x}>, \"{name}\", O_RDWR|O_DSYNC) = {db}"),
            format!("mmap(NULL, 9, PROT_READ|PROT_WRITE, MAP_SHARED, {db}, 0) = 0x7f"),
            "io_uring_setup(8, {}) = 5<anon_inode:[io_uring]>".to_owned(),
            format!("pwrite64({db}, \"{x}\"..., 9, 0) = 9"),
            "garbage".to_owned(),
        ] {
            assert!(fails(&call).starts_with("line 1: "), "{call}");
        }
    }
}
