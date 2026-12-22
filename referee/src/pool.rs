//! Runs engines in processes of their own, because one can end the process or
//! never answer.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// How a process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// By itself, with success.
    Finished,
    /// Any other way. The text says how, with the last thing it wrote.
    Died(String),
    /// It said nothing for too long, and was stopped.
    Silent,
}

/// Runs a command, giving each line it prints to `on_line`. Stops it when it
/// prints nothing for the time given.
///
/// # Errors
///
/// When it cannot be started.
pub fn watch(
    command: &mut Command,
    silence: Duration,
    on_line: &mut dyn FnMut(&str),
) -> std::io::Result<End> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (send, lines) = channel();
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        for line in stdout
            .into_iter()
            .flat_map(|out| BufReader::new(out).lines())
        {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut last = String::new();
        for line in stderr
            .into_iter()
            .flat_map(|out| BufReader::new(out).split(b'\n'))
        {
            let Ok(line) = line else { break };
            let line = String::from_utf8_lossy(&line).trim().to_owned();
            if !line.is_empty() {
                last = line;
            }
        }
        last
    });
    let mut silent = false;
    loop {
        match lines.recv_timeout(silence) {
            Ok(line) => on_line(&line),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                silent = true;
                child.kill()?;
                break;
            }
        }
    }
    let status = child.wait()?;
    let _ = reader.join();
    let last = errors.join().unwrap_or_default();
    if silent || !status.success() {
        sweep(child.id());
    }
    Ok(if silent {
        End::Silent
    } else if status.success() {
        End::Finished
    } else {
        End::Died(format!("{status}: {last}"))
    })
}

/// This program, to be run again as a worker.
///
/// # Errors
///
/// When its path is not known.
pub fn myself() -> std::io::Result<Command> {
    Ok(Command::new(std::env::current_exe()?))
}

/// A directory for databases, removed at the end. In memory where the system
/// has such a place.
#[derive(Debug)]
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// A new, empty directory.
    ///
    /// # Errors
    ///
    /// When it cannot be made.
    pub fn new() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let shm = PathBuf::from("/dev/shm");
        let base = if shm.is_dir() {
            shm
        } else {
            std::env::temp_dir()
        };
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("sqldb-referee-{}-{number}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    /// Removes every file in it.
    ///
    /// # Errors
    ///
    /// When one cannot be removed.
    pub fn clear(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.0)? {
            std::fs::remove_file(entry?.path())?;
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Removes what a process that did not end by itself left behind.
fn sweep(pid: u32) {
    let prefix = format!("sqldb-referee-{pid}-");
    for base in [PathBuf::from("/dev/shm"), std::env::temp_dir()] {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// Puts text on one line.
#[must_use]
pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
        .replace('\0', "\\0")
}

/// Undoes [`escape`].
#[must_use]
pub fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(next) = chars.next() {
        out.push(match next {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('0') => '\0',
                Some(other) => other,
                None => break,
            },
            other => other,
        });
    }
    out
}

/// Reads all of standard input.
///
/// # Errors
///
/// When it cannot be read as text.
pub fn stdin() -> std::io::Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> (End, Vec<String>) {
        let mut lines = Vec::new();
        let end = watch(
            Command::new("sh").args(["-c", script]),
            Duration::from_millis(500),
            &mut |line| lines.push(line.to_owned()),
        );
        (end.unwrap(), lines)
    }

    #[test]
    fn every_ending_is_told_apart() {
        assert_eq!(
            shell("echo a; echo b"),
            (End::Finished, vec!["a".into(), "b".into()])
        );
        let (end, lines) = shell("echo a; echo why >&2; kill -ABRT $$");
        assert!(matches!(end, End::Died(how) if how.contains("why") && how.contains("signal")));
        assert_eq!(lines, ["a"]);
        assert_eq!(shell("echo a; exec sleep 9").0, End::Silent);
    }

    #[test]
    fn escaping_goes_both_ways() {
        let text = "a\\n\nb\t\0\\";
        assert!(!escape(text).contains('\n'));
        assert_eq!(unescape(&escape(text)), text);
    }
}
