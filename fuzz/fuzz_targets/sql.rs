//! Any text as SQL: read, written from its tree, and read again.
#![no_main]

use libfuzzer_sys::fuzz_target;
use otf_sqldb_syntax::{Options, parse, print};

fuzz_target!(|bytes: &[u8]| {
    let Ok(sql) = std::str::from_utf8(bytes) else {
        return;
    };
    let mut from = 0;
    loop {
        match parse(sql, from, &Options::default()) {
            Ok(Some(parsed)) => {
                assert!(from <= parsed.at.start && parsed.at.start < parsed.at.end);
                assert!(parsed.at.end <= parsed.next && parsed.next <= sql.len());
                assert!(sql.get(parsed.at.clone()).is_some());
                let printed = print(&parsed);
                // Its brackets may nest too deeply.
                let roomy = Options {
                    nesting: 20_000,
                    ..Options::default()
                };
                match parse(&printed, 0, &roomy) {
                    Ok(Some(again)) => assert_eq!(print(&again), printed),
                    other => panic!("{printed}: {other:?}"),
                }
                from = parsed.next;
            }
            Ok(None) => break,
            Err(error) => {
                assert!(error.at.start <= error.at.end && error.at.end <= sql.len());
                let _ = error.to_string();
                break;
            }
        }
    }
    // Low limits are met earlier, and are errors as well.
    let _ = parse(sql, 0, &Options::untrusted());
});
