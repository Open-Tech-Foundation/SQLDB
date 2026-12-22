use std::collections::{BTreeMap, BTreeSet};

use crate::Rng;

/// The unit a disk writes whole. A torn write keeps some sectors and loses
/// others.
pub const SECTOR: usize = 512;

/// A file, by number. What the numbers mean is up to the adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(pub u32);

/// The files on a disk and what is in them.
pub type Files = BTreeMap<FileId, Vec<u8>>;

/// One thing an engine did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    /// Created a file, empty. Does nothing to one that exists.
    Create(FileId),
    /// Wrote bytes, creating or extending the file.
    Write {
        /// The file.
        file: FileId,
        /// From which byte.
        at: usize,
        /// What was written.
        bytes: Vec<u8>,
    },
    /// Set the size, cutting or extending with zeros.
    Truncate {
        /// The file.
        file: FileId,
        /// The new size.
        size: usize,
    },
    /// Removed the file.
    Remove(FileId),
    /// Synced the file: its content, size and existence are durable. After a
    /// `Remove`, its absence is.
    Sync(FileId),
    /// Synced the directory: which files exist is durable, their content is not.
    SyncDirectory,
    /// Something happened outside the disk, such as a commit being acknowledged.
    Mark(u64),
}

impl Op {
    fn file(&self) -> Option<FileId> {
        match self {
            Self::Create(file) | Self::Remove(file) | Self::Sync(file) => Some(*file),
            Self::Write { file, .. } | Self::Truncate { file, .. } => Some(*file),
            Self::SyncDirectory | Self::Mark(_) => None,
        }
    }
}

/// What the power cut does to everything that was not synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Loss {
    /// All of it survives. This is a program that died, not a power cut.
    Nothing,
    /// All of it is lost.
    Everything,
    /// Only the newest operation on each file survives: the disk wrote it
    /// before the older ones.
    AllButNewest,
    /// Each operation is kept, lost or torn at random, by this seed.
    Random(u64),
}

/// What an engine did, in order.
#[derive(Debug, Clone, Default)]
pub struct Log {
    /// The operations.
    pub ops: Vec<Op>,
}

impl Log {
    /// The files as they could be if the power failed after the first `cut`
    /// operations. To visit every cut, step a [`Disk`] instead: this starts
    /// from the beginning each time.
    #[must_use]
    pub fn image(&self, cut: usize, loss: Loss) -> Files {
        let mut disk = Disk::default();
        for op in self.ops.iter().take(cut) {
            disk.apply(op);
        }
        disk.image(loss)
    }
}

/// A disk that remembers what is durable and what is not yet.
#[derive(Debug, Clone, Default)]
pub struct Disk {
    durable: Files,
    pending: Vec<Op>,
}

impl Disk {
    /// A disk on which these files are already durable.
    #[must_use]
    pub fn new(durable: Files) -> Self {
        Self {
            durable,
            pending: Vec::new(),
        }
    }

    /// Does one operation.
    pub fn apply(&mut self, op: &Op) {
        match op {
            Op::Sync(file) => self.settle(*file, usize::MAX),
            Op::SyncDirectory => self.sync_directory(),
            Op::Mark(_) => {}
            _ => self.pending.push(op.clone()),
        }
    }

    /// Makes the operations on a file durable, up to an index in `pending`.
    fn settle(&mut self, file: FileId, before: usize) {
        let mut content = self.durable.remove(&file);
        let mut index = 0_usize;
        self.pending.retain(|op| {
            let settled = op.file() == Some(file) && index < before;
            index = index.saturating_add(1);
            if settled {
                perform(&mut content, op);
            }
            !settled
        });
        if let Some(content) = content {
            self.durable.insert(file, content);
        }
    }

    fn sync_directory(&mut self) {
        let files: BTreeSet<FileId> = self.pending.iter().filter_map(Op::file).collect();
        for file in files {
            // A durable removal takes everything before it along.
            let removed = self.pending.iter().rposition(|op| *op == Op::Remove(file));
            if let Some(removed) = removed {
                self.settle(file, removed.saturating_add(1));
            }
            if self.pending.iter().any(|op| op.file() == Some(file)) {
                self.durable.entry(file).or_default();
            }
        }
    }

    /// The files as they are if the power fails now.
    #[must_use]
    pub fn image(&self, loss: Loss) -> Files {
        let mut names: BTreeSet<FileId> = self.durable.keys().copied().collect();
        names.extend(self.pending.iter().filter_map(Op::file));
        let mut rng = Rng::new(match loss {
            Loss::Random(seed) => seed,
            _ => 0,
        });
        // Some disks keep nearly all, some nearly nothing.
        let kept = *[10, 50, 90].get(rng.index(3)).unwrap_or(&50);
        let mut files = Files::new();
        for file in names {
            let mut content = self.durable.get(&file).cloned();
            let ops: Vec<&Op> = self
                .pending
                .iter()
                .filter(|op| op.file() == Some(file))
                .collect();
            for (index, op) in ops.iter().enumerate() {
                let keep = match loss {
                    Loss::Nothing => true,
                    Loss::Everything => false,
                    Loss::AllButNewest => index.saturating_add(1) == ops.len(),
                    Loss::Random(_) => rng.percent(kept),
                };
                if keep {
                    perform(&mut content, op);
                } else if matches!(op, Op::Remove(_)) {
                    // The old file is still there under this name, so what was
                    // done to a new one by the same name is gone with it.
                    break;
                } else if matches!(loss, Loss::Random(_)) && rng.percent(30) {
                    tear(&mut content, op, &mut rng);
                }
            }
            if let Some(content) = content {
                files.insert(file, content);
            }
        }
        files
    }
}

/// Does one operation in full.
fn perform(content: &mut Option<Vec<u8>>, op: &Op) {
    match op {
        Op::Create(_) => {
            content.get_or_insert_default();
        }
        Op::Write { at, bytes, .. } => {
            let content = content.get_or_insert_default();
            put(content, *at, bytes);
        }
        Op::Truncate { size, .. } => content.get_or_insert_default().resize(*size, 0),
        Op::Remove(_) => *content = None,
        Op::Sync(_) | Op::SyncDirectory | Op::Mark(_) => {}
    }
}

fn put(content: &mut Vec<u8>, at: usize, bytes: &[u8]) {
    let end = at.saturating_add(bytes.len());
    if content.len() < end {
        content.resize(end, 0);
    }
    if let Some(target) = content.get_mut(at..end) {
        target.copy_from_slice(bytes);
    }
}

/// Keeps some sectors of a write. The file still gets its new size, so a lost
/// sector past the old end reads as zeros.
fn tear(content: &mut Option<Vec<u8>>, op: &Op, rng: &mut Rng) {
    let Op::Write { at, bytes, .. } = op else {
        return;
    };
    let content = content.get_or_insert_default();
    let end = at.saturating_add(bytes.len());
    if content.len() < end {
        content.resize(end, 0);
    }
    let mut from = 0_usize;
    while from < bytes.len() {
        // Up to the next sector boundary of the file, not of the write.
        let into_sector = at.saturating_add(from).checked_rem(SECTOR).unwrap_or(0);
        let to = from
            .saturating_add(SECTOR.saturating_sub(into_sector))
            .min(bytes.len());
        if let Some(sector) = bytes.get(from..to)
            && rng.percent(50)
        {
            put(content, at.saturating_add(from), sector);
        }
        from = to;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: FileId = FileId(1);

    fn write(at: usize, byte: u8, len: usize) -> Op {
        Op::Write {
            file: A,
            at,
            bytes: vec![byte; len],
        }
    }

    fn log(ops: &[Op]) -> Log {
        Log { ops: ops.to_vec() }
    }

    /// Every image a long run of seeds gives at the end of the log.
    fn images(log: &Log) -> BTreeSet<Option<Vec<u8>>> {
        (0..2000)
            .map(|seed| log.image(log.ops.len(), Loss::Random(seed)).remove(&A))
            .collect()
    }

    #[test]
    fn synced_writes_always_survive() {
        let log = log(&[write(0, 1, 4), Op::Sync(A), write(0, 2, 4)]);
        assert_eq!(log.image(3, Loss::Everything)[&A], [1; 4]);
        assert_eq!(log.image(3, Loss::Nothing)[&A], [2; 4]);
        assert_eq!(images(&log), [Some(vec![1; 4]), Some(vec![2; 4])].into());
    }

    #[test]
    fn unsynced_writes_are_lost_in_any_combination() {
        let log = log(&[write(0, 0, 3 * SECTOR), Op::Sync(A)]
            .into_iter()
            .chain((0..3).map(|n| write(n * SECTOR, 7, SECTOR)))
            .collect::<Vec<_>>());
        let seen: BTreeSet<[u8; 3]> = images(&log)
            .into_iter()
            .flatten()
            .map(|file| [file[0], file[SECTOR], file[2 * SECTOR]])
            .collect();
        assert_eq!(seen.len(), 8, "all subsets, so any order: {seen:?}");
    }

    #[test]
    fn a_write_tears_at_sector_boundaries_of_the_file() {
        let log = log(&[write(0, 0, 2 * SECTOR), Op::Sync(A), write(100, 7, SECTOR)]);
        let mut torn = 0;
        for file in images(&log).into_iter().flatten() {
            let (first, second) = (file[100], file[SECTOR]);
            assert!(file[100..SECTOR].iter().all(|byte| *byte == first));
            assert!(
                file[SECTOR..SECTOR + 100]
                    .iter()
                    .all(|byte| *byte == second)
            );
            torn += usize::from(first != second);
        }
        assert_eq!(torn, 2, "either half alone");
    }

    #[test]
    fn the_newest_write_can_survive_alone() {
        let log = log(&[write(0, 1, 1), write(1, 2, 1)]);
        assert_eq!(log.image(2, Loss::AllButNewest)[&A], [0, 2]);
    }

    #[test]
    fn existence_needs_a_sync() {
        let created = log(&[Op::Create(A)]);
        assert_eq!(images(&created), [None, Some(vec![])].into());
        let synced = log(&[Op::Create(A), Op::SyncDirectory, write(0, 1, 1)]);
        assert_eq!(synced.image(3, Loss::Everything)[&A], []);
    }

    #[test]
    fn a_removal_can_be_undone_until_synced() {
        let base = [write(0, 1, 2), Op::Sync(A), Op::Remove(A)];
        assert_eq!(images(&log(&base)), [None, Some(vec![1; 2])].into());
        for sync in [Op::SyncDirectory, Op::Sync(A)] {
            let mut ops = base.to_vec();
            ops.push(sync);
            assert_eq!(images(&log(&ops)), [None].into());
        }
    }

    #[test]
    fn a_new_file_does_not_mix_with_the_removed_one() {
        let log = log(&[write(0, 1, 2), Op::Sync(A), Op::Remove(A), write(0, 2, 1)]);
        // The new file's one sector can be lost while its size is kept.
        assert_eq!(
            images(&log),
            [None, Some(vec![0]), Some(vec![1, 1]), Some(vec![2])].into(),
            "never the new byte in the old file"
        );
    }

    #[test]
    fn syncing_one_file_leaves_another_at_risk() {
        let b = FileId(2);
        let log = log(&[write(0, 1, 1), Op::Create(b), Op::Sync(b)]);
        let files = log.image(3, Loss::Everything);
        assert!(!files.contains_key(&A));
        assert!(files.contains_key(&b));
    }

    #[test]
    fn a_truncation_is_an_operation_too() {
        let truncate = Op::Truncate { file: A, size: 1 };
        let log = log(&[write(0, 1, 3), Op::Sync(A), truncate]);
        assert_eq!(images(&log), [Some(vec![1; 3]), Some(vec![1])].into());
    }

    #[test]
    fn the_same_seed_gives_the_same_image() {
        let log = log(&[write(0, 1, 4096), write(1000, 2, 4096)]);
        assert_eq!(log.image(2, Loss::Random(5)), log.image(2, Loss::Random(5)));
    }
}
