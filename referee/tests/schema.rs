//! Random table and index definitions, read by us and by SQLite.

use sqldb_referee::schema::random;

mod common;
use common::directory;

#[test]
fn random_definitions_mean_the_same() {
    let parts = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|part| {
                scope.spawn(move || {
                    let directory = directory(&format!("schema-{part}"));
                    random(&directory, part * 100_000..part * 100_000 + 1500)
                })
            })
            .collect();
        let parts = threads.into_iter().map(|thread| thread.join().unwrap());
        parts.collect::<Vec<_>>()
    });
    for part in parts {
        match part {
            Err(difference) => panic!("{difference}"),
            // Enough of both kinds, or nothing was tried.
            Ok([made, refused]) => assert!(made > 800 && refused > 200, "{made} {refused}"),
        }
    }
}
