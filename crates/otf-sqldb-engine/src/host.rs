//! What the engine takes from the program around it.

use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The clock, the time zone and the randomness that SQL can ask for. What a host does
/// not have is an error for the statement that asks.
pub trait Host {
    /// The time now, in milliseconds since 1970 began in UTC. A statement asks once at
    /// most.
    fn now(&self) -> Option<i64>;

    /// How many seconds local time was or will be ahead of UTC, at a time in seconds
    /// since 1970 began in UTC. For `'localtime'` and `'utc'`.
    fn local_offset(&self, at: i64) -> Option<i64> {
        let _ = at;
        None
    }

    /// Fills the bytes for `random()` and `randomblob()`, and says whether it could.
    /// Should be fit for secrets, as SQL is used to make them.
    fn random(&self, bytes: &mut [u8]) -> bool;
}

/// What the standard library has: the system's clock and its randomness, and no time
/// zone.
///
/// The library has no generator for secrets. This makes its bytes with a keyed hash,
/// whose key comes from the system. Nobody has shown how to guess them, but the library
/// does not promise that nobody can. A program that makes tokens or keys in SQL should
/// bring its own [`Host`].
///
/// Some systems have no clock, and there the standard library panics: WebAssembly in a
/// browser is one. A program for those brings its own too.
#[derive(Default)]
pub struct System {
    key: RandomState,
    used: AtomicU64,
}

impl fmt::Debug for System {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("System")
    }
}

impl Host for System {
    fn now(&self) -> Option<i64> {
        let since = |time: std::time::Duration| i64::try_from(time.as_millis()).ok();
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(after) => since(after),
            Err(before) => since(before.duration())?.checked_neg(),
        }
    }

    fn random(&self, bytes: &mut [u8]) -> bool {
        for part in bytes.chunks_mut(8) {
            let number = self.used.fetch_add(1, Ordering::Relaxed);
            let made = self.key.hash_one(number).to_le_bytes();
            for (to, from) in part.iter_mut().zip(made) {
                *to = from;
            }
        }
        true
    }
}

/// What a connection tells the statement it runs.
#[derive(Clone, Copy, Default)]
pub struct Session<'a> {
    /// `None` has no clock and no randomness.
    pub host: Option<&'a dyn Host>,
    /// For `changes()`.
    pub changes: u64,
    /// For `total_changes()`.
    pub total_changes: u64,
    /// For `last_insert_rowid()`, until the statement inserts a row itself.
    pub last_insert_rowid: i64,
}

impl fmt::Debug for Session<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("changes", &self.changes)
            .field("total_changes", &self.total_changes)
            .field("last_insert_rowid", &self.last_insert_rowid)
            .finish_non_exhaustive()
    }
}
