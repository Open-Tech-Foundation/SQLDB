//! The tables of `docs/COMPARISON.md` say what is true.

use sqldb_referee::features::{FEATURES, Has, compare, put, table};

#[test]
fn the_comparison_is_up_to_date() {
    let found = compare(FEATURES).unwrap();
    for own in &found {
        // It may lack something, but never do it wrong.
        assert!(
            matches!(own.sqldb, Has::Yes | Has::No),
            "{}: {:?}",
            own.name,
            own.why
        );
    }
    let document = include_str!("../../docs/COMPARISON.md");
    let now = put(document, &table(&found)).unwrap();
    assert!(now == document, "run `tsr compare`");
}
