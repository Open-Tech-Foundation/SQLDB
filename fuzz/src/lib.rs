//! What the fuzz targets share: the count of inputs that got as far as what a target is
//! for, and changes to texts that leave most of them sound. Each target says at its top
//! what counts.

pub mod text;

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use libfuzzer_sys::Corpus;

struct Tally {
    inputs: u64,
    reached: u64,
    printed: Option<Instant>,
}

static TALLY: Mutex<Tally> = Mutex::new(Tally {
    inputs: 0,
    reached: 0,
    printed: None,
});

/// Counts an input, and whether it reached what the target tests. The totals go to
/// stderr about once a second, as libFuzzer ends the process without a chance to do it
/// last. `scripts/fuzz.sh` fails a target under a fifth.
///
/// Of those that did not reach it, only one in eight may be changed further. The others
/// ran, but what is made of them would mostly fail as early.
pub fn count(reached: bool) -> Corpus {
    let mut tally = TALLY.lock().unwrap_or_else(PoisonError::into_inner);
    tally.inputs += 1;
    tally.reached += u64::from(reached);
    let due = |at: Instant| at.elapsed() >= Duration::from_secs(1);
    if tally.printed.is_none_or(due) {
        tally.printed = Some(Instant::now());
        eprintln!(
            "reach: {} of {} inputs, {}%",
            tally.reached,
            tally.inputs,
            tally.reached * 100 / tally.inputs
        );
    }
    if reached || tally.inputs % 8 == 0 {
        Corpus::Keep
    } else {
        Corpus::Reject
    }
}
