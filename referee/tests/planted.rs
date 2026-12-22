//! Every tool must catch faults planted on purpose, and find nothing when
//! SQLite is compared with itself.

use std::process::{Command, Output};

fn referee(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_referee"))
        .args(arguments)
        .output()
        .unwrap()
}

/// Runs the tool on a planted fault. It must say what is expected.
fn catches(arguments: &[&str], expected: &str) {
    let output = referee(arguments);
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{arguments:?}: {errors}{text}"
    );
    assert!(text.contains(expected), "{arguments:?}: {text}");
}

fn diff_catches(fault: &str, expected: &str) {
    let engine = format!("planted:{fault}");
    catches(&["diff", &engine, "--cases", "60", "--jobs", "2"], expected);
}

#[test]
fn diff_agrees_with_itself() {
    let output = referee(&["diff", "sqlite", "--cases", "600", "--jobs", "4"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("600 cases"), "{text}");
}

#[test]
fn diff_catches_wrong_answers() {
    diff_catches("drops-row", "wrong number of rows");
    diff_catches("wrong-type", "wrong values");
    diff_catches("wrong-order", "wrong order");
}

#[test]
fn diff_catches_wrong_errors() {
    diff_catches("hides-error", "missed an error");
    diff_catches("wrong-class", "Unique error instead of NotNull");
    diff_catches("refuses-valid", "valid SQL refused");
}

#[test]
fn diff_catches_wrong_changes_and_files() {
    diff_catches("ignores-delete", "SELECT: wrong");
    diff_catches("damages-file", "file: SQLite finds damage");
}

#[test]
fn diff_catches_an_ended_process() {
    diff_catches("aborts", "process: ended by");
}

#[test]
fn an_unknown_engine_is_a_mistake_not_a_finding() {
    assert_eq!(referee(&["diff", "nothing"]).status.code(), Some(2));
}

const SCRIPTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/scripts");

#[test]
fn slt_agrees_with_what_was_recorded() {
    let output = referee(&["slt", "sqlite", "--scripts", SCRIPTS]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("9 records, 9 matched"), "{text}");
}

#[test]
fn slt_catches_faults() {
    for (fault, expected) in [
        ("drops-row", "wrong answer"),
        ("wrong-order", "wrong answer"),
        ("hides-error", "missed an error"),
        ("refuses-valid", "valid SQL refused"),
        ("aborts", "process: ended by"),
    ] {
        let engine = format!("planted:{fault}");
        catches(&["slt", &engine, "--scripts", SCRIPTS], expected);
    }
}

#[test]
fn slt_catches_a_query_that_never_ends() {
    let silence = ["--silence", "2"];
    let arguments = ["slt", "planted:hangs", "--scripts", SCRIPTS];
    catches(&[&arguments[..], &silence].concat(), "never ends");
}

#[test]
fn slt_without_scripts_is_a_mistake_not_a_finding() {
    let output = referee(&["slt", "sqlite", "--scripts", "/nowhere"]);
    assert_eq!(output.status.code(), Some(2));
}

/// Needs `strace`, so Linux.
#[test]
#[cfg(target_os = "linux")]
fn crash_agrees_that_sqlite_survives() {
    let output = referee(&["crash", "sqlite", "--commits", "15", "--jobs", "4"]);
    let text = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{errors}{text}");
    assert!(text.contains(", 0 not survived"), "{text}");
}

#[test]
#[cfg(target_os = "linux")]
fn crash_catches_missing_syncs() {
    let size = ["--commits", "15", "--jobs", "4"];
    let never = ["crash", "planted:never-syncs"];
    catches(&[&never[..], &size].concat(), "finds damage");
    let rarely = ["crash", "planted:syncs-rarely"];
    catches(&[&rarely[..], &size].concat(), "acknowledged commits lost");
}

/// Runs `consumers.sh` on an ES-Runtime made up of small scripts.
#[cfg(unix)]
fn consumers(name: &str, suite: &str, cargo: &str) -> (Option<i32>, String) {
    use std::os::unix::fs::PermissionsExt;
    let root = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let script = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    for package in ["drizzle", "prisma", "kysely"] {
        script(&format!("packages/{package}/test/run.sh"), suite);
    }
    script("bin/cargo", cargo);
    let path = std::env::var("PATH").unwrap();
    let output = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/consumers.sh"))
        .env("ES_RUNTIME", &root)
        .env("CONSUMER_LOGS", root.join("logs"))
        .env("PATH", format!("{}:{path}", root.join("bin").display()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    (output.status.code(), text)
}

#[test]
#[cfg(unix)]
fn consumers_pass_only_when_every_suite_says_so() {
    let good = "echo 'ok sqlite (3 checks, 0 failed)'";
    let cargo = "echo 'test result: ok. 9 passed; 0 failed'";
    let (code, text) = consumers("good", good, cargo);
    assert_eq!((code, text.matches('✓').count()), (Some(0), 4), "{text}");

    let bad = "echo 'not ok 1'; exit 1";
    let (code, text) = consumers("bad", bad, cargo);
    assert_eq!((code, text.matches('✗').count()), (Some(1), 3), "{text}");

    let (code, text) = consumers("failed", good, "echo 'test a ... FAILED'; exit 101");
    assert_eq!((code, text.matches('✗').count()), (Some(1), 1), "{text}");

    // An exit code of 0 is not enough.
    let (code, text) = consumers("empty", "echo skipped", "true");
    assert_eq!(
        (code, text.matches("ran no checks").count()),
        (Some(1), 4),
        "{text}"
    );
}

#[test]
#[cfg(unix)]
fn consumers_without_es_runtime_is_a_mistake() {
    let output = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/consumers.sh"))
        .env("ES_RUNTIME", "/nowhere")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// What is on record against another engine must be true of SQLite.
#[test]
fn slt_findings_are_what_sqlite_does() {
    let findings = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/findings");
    let output = referee(&["slt", "sqlite", "--scripts", findings]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
}
