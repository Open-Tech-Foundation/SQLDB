use std::sync::{Mutex, PoisonError};

/// The kind of operation a fault is planted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Reading, or asking for the size.
    Read,
    /// Writing.
    Write,
    /// Syncing.
    Sync,
    /// Changing the size.
    Truncate,
    /// Removing.
    Remove,
    /// Locking.
    Lock,
}

impl Kind {
    /// Every kind.
    pub const ALL: [Self; 6] = [
        Self::Read,
        Self::Write,
        Self::Sync,
        Self::Truncate,
        Self::Remove,
        Self::Lock,
    ];
}

/// How often a fault happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Repeat {
    /// Once; later operations work again.
    Once,
    /// From then on, every operation of the kind fails.
    Always,
}

/// One planned fault: the `nth` operation of `kind` fails, counted from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fault {
    /// Which operations count.
    pub kind: Kind,
    /// Which of them fails first, from 0.
    pub nth: u64,
    /// Whether the ones after it fail too.
    pub repeat: Repeat,
}

/// Counts operations and says which must fail. Adapters call
/// [`check`](Self::check) before each operation.
///
/// To fail each operation of a workload in turn, run it once without a fault,
/// read the [`count`](Self::count) of each kind, and run it again for each.
#[derive(Debug, Default)]
pub struct Faults(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    counts: [u64; 6],
    planned: Option<Fault>,
}

fn slot(kind: Kind) -> usize {
    match kind {
        Kind::Read => 0,
        Kind::Write => 1,
        Kind::Sync => 2,
        Kind::Truncate => 3,
        Kind::Remove => 4,
        Kind::Lock => 5,
    }
}

impl Faults {
    /// Plans a fault, replacing any other, and starts counting again.
    pub fn plan(&self, fault: Option<Fault>) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *state = State {
            counts: [0; 6],
            planned: fault,
        };
    }

    /// How many operations of this kind there were since the last plan.
    #[must_use]
    pub fn count(&self, kind: Kind) -> u64 {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.counts.get(slot(kind)).copied().unwrap_or(0)
    }

    /// Counts one operation. Returns `true` if it must fail.
    #[must_use]
    pub fn check(&self, kind: Kind) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut nth = 0;
        if let Some(count) = state.counts.get_mut(slot(kind)) {
            nth = *count;
            *count = count.saturating_add(1);
        }
        state.planned.is_some_and(|fault| {
            fault.kind == kind
                && match fault.repeat {
                    Repeat::Once => nth == fault.nth,
                    Repeat::Always => nth >= fault.nth,
                }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failures(repeat: Repeat) -> Vec<bool> {
        let faults = Faults::default();
        faults.plan(Some(Fault {
            kind: Kind::Write,
            nth: 1,
            repeat,
        }));
        assert!(!faults.check(Kind::Sync), "other kinds are not counted");
        (0..4).map(|_| faults.check(Kind::Write)).collect()
    }

    #[test]
    fn once_fails_one_operation() {
        assert_eq!(failures(Repeat::Once), [false, true, false, false]);
    }

    #[test]
    fn always_fails_the_rest() {
        assert_eq!(failures(Repeat::Always), [false, true, true, true]);
    }

    #[test]
    fn counting_without_a_plan() {
        let faults = Faults::default();
        for kind in Kind::ALL {
            assert!(!faults.check(kind));
            assert_eq!(faults.count(kind), 1);
        }
        faults.plan(None);
        assert_eq!(faults.count(Kind::Read), 0);
    }
}
