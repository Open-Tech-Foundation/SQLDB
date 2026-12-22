use std::sync::Mutex;

use crate::{Disk, Files, Log, Loss, Op};

/// One power cut.
#[derive(Debug)]
pub struct Cut {
    /// How many operations were done before it.
    pub at: usize,
    /// What it did to the rest.
    pub loss: Loss,
    /// The files it left.
    pub files: Files,
    /// The last mark before it, or 0: the last commit that was acknowledged.
    pub mark: u64,
}

/// A power cut that something did not survive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// How many operations were done before it.
    pub at: usize,
    /// What it did to the rest.
    pub loss: Loss,
    /// What was wrong, in the words of the check.
    pub why: String,
}

/// Cuts the power before, between and after all operations of the log: each
/// time losing nothing, everything, all but the newest, and `random` random
/// parts. `check` opens the files and says what is wrong with them. It is given
/// the number of its thread, so that each can have a directory of its own.
///
/// Returns how many cuts there were, and those that failed, in order.
///
/// # Errors
///
/// When a check panicked.
pub fn power_cuts(
    log: &Log,
    random: u64,
    threads: usize,
    check: &(dyn Fn(usize, &Cut) -> Result<(), String> + Sync),
) -> Result<(usize, Vec<Failed>), String> {
    let failed = Mutex::new(Vec::new());
    let threads = threads.max(1);
    let fixed = [Loss::Nothing, Loss::Everything, Loss::AllButNewest];
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|thread| {
                let failed = &failed;
                scope.spawn(move || {
                    let mut disk = Disk::default();
                    let mut mark = 0;
                    // Before the first operation there is nothing to look at.
                    for (index, op) in log.ops.iter().enumerate() {
                        disk.apply(op);
                        if let Op::Mark(number) = op {
                            mark = *number;
                        }
                        if index.checked_rem(threads) != Some(thread) {
                            continue;
                        }
                        let at = index.saturating_add(1);
                        // Different at each cut, and the same in every run.
                        let base = u64::try_from(at).unwrap_or(0).wrapping_mul(1_000_003);
                        let seeds = (0..random).map(|seed| Loss::Random(base.wrapping_add(seed)));
                        for loss in fixed.into_iter().chain(seeds) {
                            let files = disk.image(loss);
                            let cut = Cut {
                                at,
                                loss,
                                files,
                                mark,
                            };
                            if let Err(why) = check(thread, &cut)
                                && let Ok(mut failed) = failed.lock()
                            {
                                failed.push(Failed { at, loss, why });
                            }
                        }
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().map_err(|_| "a check panicked".to_owned()))
    })?;
    let mut failed = failed
        .into_inner()
        .map_err(|_| "a check panicked".to_owned())?;
    failed.sort_by_key(|cut| cut.at);
    let each = usize::try_from(random).unwrap_or(0).saturating_add(3);
    Ok((log.ops.len().saturating_mul(each), failed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileId;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_cut_is_checked_once_and_failures_come_in_order() {
        let file = FileId(0);
        let write = |byte| Op::Write {
            file,
            at: 0,
            bytes: vec![byte],
        };
        let log = Log {
            ops: vec![write(1), Op::Sync(file), Op::Mark(1), write(2)],
        };
        let calls = AtomicUsize::new(0);
        let check = |_: usize, cut: &Cut| {
            calls.fetch_add(1, Ordering::Relaxed);
            assert_eq!(cut.mark, u64::from(cut.at >= 3));
            match cut.files.get(&file) {
                None if cut.at >= 2 => Err("lost".to_owned()),
                Some(bytes) if bytes == &[2] => Err("two".to_owned()),
                _ => Ok(()),
            }
        };
        let (count, failed) = power_cuts(&log, 5, 3, &check).unwrap();
        assert_eq!((count, calls.into_inner()), (32, 32));
        assert!(failed.iter().all(|cut| cut.at == 4 && cut.why == "two"));
        assert!(failed.iter().any(|cut| cut.loss == Loss::Nothing));
        assert!(!failed.iter().any(|cut| cut.loss == Loss::Everything));
    }

    #[test]
    fn a_panic_in_a_check_is_an_error() {
        let log = Log {
            ops: vec![Op::Mark(1)],
        };
        assert!(power_cuts(&log, 0, 1, &|_, _| panic!("planned")).is_err());
    }
}
