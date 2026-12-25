use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use otf_sqldb_format::{Checksum, Error as FormatError, Frame, Header, PageNumber, WalHeader};

use crate::journal::roll_back;
use crate::log::{Log, Wal, read_header, to_u64};
use crate::reader::{Files, View, page_offset};
use crate::{Changes, Error, Lock, LockMode, Reader, Result, Role, Source, Storage};

/// How a [`Database`] is opened.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Options {
    /// The bytes of pages to keep in memory, for all readers together. A write
    /// transaction keeps as much again before it moves its changes to the WAL.
    pub cache: usize,
    /// Whether every commit waits for a sync.
    pub durability: Durability,
    /// How many pages the WAL may have before a commit also does a checkpoint,
    /// or `None` for never.
    pub checkpoint_after: Option<u64>,
    /// The page size of a new database: a power of two from 512 to 65536.
    pub page_size: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cache: crate::reader::CACHE,
            durability: Durability::Full,
            checkpoint_after: Some(1000),
            page_size: 4096,
        }
    }
}

/// What a power cut can undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Nothing that [`Transaction::commit`] returned for.
    Full,
    /// The last few transactions. What is left is a state that was committed.
    Normal,
}

/// How much longer than `checkpoint_after` the WAL gets before commits wait for
/// readers to make room.
const LONG: u64 = 10;
const PATIENCE: Duration = Duration::from_millis(50);

/// A database open for reading and writing, by this program alone. Threads
/// share it by reference.
///
/// Dropping it loses nothing. [`close`](Self::close) also moves everything into
/// the database file and removes the WAL.
#[derive(Debug)]
pub struct Database<S> {
    files: Arc<Files<S>>,
    shared: Arc<Shared>,
    options: Options,
}

/// What the threads of a [`Database`] agree on. The lock is never held during a
/// read, write or sync.
#[derive(Debug)]
pub(crate) struct Shared {
    state: Mutex<State>,
    /// The writer changed.
    turn: Condvar,
    /// A sync ended.
    synced: Condvar,
    /// A snapshot was dropped.
    left: Condvar,
    /// How large the WAL gets before starting it again is worth a wait.
    long: u64,
}

#[derive(Debug)]
struct State {
    /// The snapshots in use, and how many hold each. The flag is whether they
    /// have pages in the WAL.
    live: BTreeMap<(u64, bool), usize>,
    /// Who writes, and then who waits for it.
    writers: VecDeque<u64>,
    next_writer: u64,
    /// The last commit, which the next writer builds on.
    appended: Commit,
    /// The last commit that readers may see.
    published: Commit,
    /// Everything before this is synced.
    synced: u64,
    syncing: bool,
    /// Whether a sync failed.
    failed: bool,
    /// Where the next frame goes. `None` until the WAL is begun.
    tail: Option<Tail>,
    /// The header of the WAL there was before.
    previous: Option<WalHeader>,
    /// How many pages the WAL had at the last checkpoint after a commit.
    tried: u64,
}

/// A state of the database.
#[derive(Debug, Clone)]
struct Commit {
    header: Header,
    pages: u32,
    view: View,
}

/// Where a WAL goes on.
#[derive(Debug, Clone)]
pub(crate) struct Tail {
    pub(crate) header: WalHeader,
    pub(crate) checksum: Checksum,
    /// Where in the file.
    pub(crate) at: u64,
    pub(crate) wal: Arc<Wal>,
}

/// A snapshot in use. Until it is dropped, what it reads stays.
pub(crate) struct Lease {
    shared: Arc<Shared>,
    key: (u64, bool),
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a lease of {:?}", self.key)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        if let Some(count) = state.live.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.live.remove(&self.key);
            }
        }
        drop(state);
        self.shared.left.notify_all();
    }
}

/// The right to write. Dropping it hands it to whoever waits longest.
#[derive(Debug)]
struct Turn {
    shared: Arc<Shared>,
    number: u64,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.writers.retain(|number| *number != self.number);
        drop(state);
        self.shared.turn.notify_all();
    }
}

/// Marks a sync as failed if it does not get to say how it went.
struct Syncing<'a>(&'a Shared, bool);

impl Drop for Syncing<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.syncing = false;
        state.failed |= !self.1;
        drop(state);
        self.0.synced.notify_all();
    }
}

/// When to stop waiting: never, if that is too far away to say.
fn deadline(wait: Duration) -> Option<Instant> {
    Instant::now().checked_add(wait)
}

/// Waits until told, or until the deadline. Returns whether there is time left.
fn wait<'a>(
    condition: &Condvar,
    state: MutexGuard<'a, State>,
    until: Option<Instant>,
) -> (MutexGuard<'a, State>, bool) {
    let Some(until) = until else {
        let state = condition.wait(state);
        return (state.unwrap_or_else(PoisonError::into_inner), true);
    };
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return (state, false);
    }
    let (state, _) = condition
        .wait_timeout(state, left)
        .unwrap_or_else(PoisonError::into_inner);
    (state, true)
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        // Every change is complete before anything can unwind.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that a sync failed: what the disk has is no longer known.
    pub(crate) fn fail(&self) {
        self.state().failed = true;
        self.synced.notify_all();
    }

    /// A snapshot of the last commit, or of the last one that readers may see.
    fn snapshot<S: Storage>(self: &Arc<Self>, files: &Arc<Files<S>>, newest: bool) -> Reader<S> {
        let mut state = self.state();
        let commit = if newest {
            &state.appended
        } else {
            &state.published
        };
        let commit = commit.clone();
        let key = (commit.view.end, !commit.view.wal.is_empty());
        let count = state.live.entry(key).or_default();
        *count = count.saturating_add(1);
        drop(state);
        let lease = Lease {
            shared: Arc::clone(self),
            key,
        };
        Reader::at(
            Arc::clone(files),
            commit.header,
            commit.pages,
            Some(commit.view),
            Some(Arc::new(lease)),
        )
    }

    fn take_turn(self: &Arc<Self>, patience: Duration) -> Result<Turn> {
        let until = deadline(patience);
        let mut state = self.state();
        let number = state.next_writer;
        state.next_writer = number.wrapping_add(1);
        state.writers.push_back(number);
        // From here on, every way out removes it again.
        let turn = Turn {
            shared: Arc::clone(self),
            number,
        };
        loop {
            if state.failed {
                drop(state);
                return Err(Error::Stopped);
            }
            if state.writers.front() == Some(&number) {
                drop(state);
                return Ok(turn);
            }
            let (next, more) = wait(&self.turn, state, until);
            state = next;
            if !more {
                drop(state);
                return Err(Error::Busy);
            }
        }
    }

    /// Where the writer's first frame goes. If everything in the WAL is in the
    /// database, and nobody reads from the WAL, it starts again.
    pub(crate) fn begin(&self, storage: &impl Storage) -> Result<Tail> {
        let mut state = self.state();
        let moved = state.appended.view.wal.is_empty();
        let used = |state: &State| state.live.keys().any(|(_, uses)| *uses);
        if moved && state.tail.as_ref().is_some_and(|tail| tail.at >= self.long) {
            // Readers that always overlap would let it grow for ever.
            let until = deadline(PATIENCE);
            let mut more = true;
            while more && used(&state) {
                (state, more) = wait(&self.left, state, until);
            }
        }
        let idle = moved && !used(&state);
        let first = to_u64(WalHeader::SIZE);
        if let Some(tail) = &state.tail
            && (!idle || tail.at == first)
        {
            return Ok(tail.clone());
        }
        let last = state.tail.as_ref().map(|tail| &tail.header);
        let last = last.or(state.previous.as_ref());
        // Never the salts of frames that may still be in the file.
        let random = RandomState::new().hash_one(0);
        let low = u32::try_from(random & 0xffff_ffff).unwrap_or_default();
        let high = u32::try_from(random >> 32).unwrap_or_default();
        let salt = last.map_or(high, |last| last.salts.0.wrapping_add(1));
        let count = last.map_or(0, |last| last.checkpoint.wrapping_add(1));
        let header = WalHeader::new(state.appended.header.page_size, count, (salt, low));
        let base = state.appended.view.end;
        drop(state);

        storage.write(Role::Wal, 0, &header.to_bytes())?;
        // Before any old frame is overwritten. Otherwise a power cut could keep
        // the old header and part of the old frames, and they would be taken
        // for a state newer than the database's.
        if let Err(error) = storage.sync(Role::Wal) {
            self.fail();
            return Err(error);
        }
        let tail = Tail {
            checksum: header.checksum,
            header,
            at: first,
            wal: Arc::new(Wal::new(base)),
        };
        let mut state = self.state();
        state.tail = Some(tail.clone());
        state.tried = 0;
        state.appended.view.wal = Arc::clone(&tail.wal);
        state.published.view.wal = Arc::clone(&tail.wal);
        Ok(tail)
    }

    /// Returns once everything up to here is synced. Whoever finds no sync
    /// under way does one, for all commits there are.
    fn sync_to(&self, storage: &impl Storage, end: u64) -> Result<()> {
        let mut state = self.state();
        loop {
            // First, as a later sync can fail when this one did not.
            if state.synced >= end {
                return Ok(());
            }
            if state.failed {
                return Err(Error::Stopped);
            }
            if state.syncing {
                state = wait(&self.synced, state, None).0;
                continue;
            }
            state.syncing = true;
            let covered = state.appended.clone();
            drop(state);
            let mut syncing = Syncing(self, false);
            storage.sync(Role::Wal)?;
            syncing.1 = true;
            state = self.state();
            state.synced = covered.view.end;
            if state.published.view.end < covered.view.end {
                state.published = covered;
            }
            drop(state);
            drop(syncing);
            state = self.state();
        }
    }
}

impl<S: Storage> Database<S> {
    /// Opens a database, and makes a new one if there is none. What a program
    /// that died left in the WAL is moved into the database file first, and a
    /// transaction that SQLite left unfinished in a journal is undone. A file in
    /// another journal mode gets into WAL mode with the first commit.
    ///
    /// # Errors
    ///
    /// [`Error::Busy`] when another program has it open. Also when the storage
    /// has no locks, when the file is damaged, and when it is of a kind that
    /// cannot be written.
    pub fn open(storage: S, options: Options) -> Result<Self> {
        if !storage.lock(Lock::Whole, LockMode::Exclusive)? {
            return Err(Error::Busy);
        }
        // Next to an empty file it is a leftover.
        if storage.size(Role::Database)?.is_some_and(|size| size > 0) {
            roll_back(&storage)?;
        }
        if is_new(&storage)? {
            create(&storage, options.page_size)?;
        }
        let reader = Reader::with_cache(storage, options.cache)?;
        let whole = |what| Error::Page(1, what);
        let Some(reader) = reader else {
            return Err(whole(FormatError::NotADatabase("shorter than its header")));
        };
        if let Some(why) = reader.header().read_only() {
            return Err(Error::ReadOnly(why));
        }
        let Some((files, header, pages, view)) = reader.into_parts() else {
            return Err(Error::Busy);
        };
        let previous = read_header(&files.storage)?;
        if !header.wal {
            // What the last program committed may not be on the disk, nor that
            // its journal is gone. Coming back, that would undo pages below the
            // WAL. In this order, or the journal could go before the pages last.
            files.storage.sync(Role::Database)?;
            files.storage.sync(Role::Journal)?;
        }
        if let Some(view) = view {
            // Writing it once more is what makes the sync count. If one failed
            // before, the system may show what the disk never got.
            write_again(&files.storage, view.wal.place(view.end))?;
            files.storage.sync(Role::Wal)?;
            move_pages(&files, &view, header.page_size, pages)?;
        } else if pages == 1 {
            // For the same reason: whoever made it may have failed to sync it.
            // Any later page went through the WAL, which stays until it is safe.
            let length = usize::try_from(header.page_size).unwrap_or_default();
            let mut page = vec![0; length];
            let count = files.storage.read(Role::Database, 0, &mut page)?;
            let page = page.get(..count).unwrap_or_default();
            files.storage.write(Role::Database, 0, page)?;
            files.storage.sync(Role::Database)?;
        }
        let state = Commit {
            header,
            pages,
            view: View {
                wal: Arc::default(),
                end: 0,
            },
        };
        let long = options.checkpoint_after.map_or(u64::MAX, |limit| {
            let pages = limit.saturating_mul(LONG);
            pages.saturating_mul(state.header.page_size.into())
        });
        let shared = Shared {
            long,
            state: Mutex::new(State {
                live: BTreeMap::new(),
                writers: VecDeque::new(),
                next_writer: 0,
                appended: state.clone(),
                published: state,
                synced: 0,
                syncing: false,
                failed: false,
                tail: None,
                previous,
                tried: 0,
            }),
            turn: Condvar::new(),
            synced: Condvar::new(),
            left: Condvar::new(),
        };
        // Its versions are numbered from the start again.
        let files = files.with_new_cache(options.cache, &shared.state().appended.header);
        Ok(Self {
            files: Arc::new(files),
            shared: Arc::new(shared),
            options,
        })
    }

    /// Whether a sync failed. Then writing gives [`Error::Stopped`] until the
    /// database is opened again, for which this one and its snapshots have to be
    /// dropped. Reading goes on.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.shared.state().failed
    }

    /// A snapshot: the database as of the last commit. It stays as it is
    /// whatever is committed later, but a checkpoint cannot finish before those
    /// that are older are dropped.
    #[must_use]
    pub fn read(&self) -> Reader<S> {
        self.shared.snapshot(&self.files, false)
    }

    /// Begins to write. There is one writer at a time, in order of arrival;
    /// this waits up to `patience` for its turn.
    ///
    /// # Errors
    ///
    /// [`Error::Busy`] when that is over, and [`Error::Stopped`] after a failed
    /// sync.
    pub fn write(&self, patience: Duration) -> Result<Transaction<'_, S>> {
        let turn = self.shared.take_turn(patience)?;
        let base = self.shared.snapshot(&self.files, true);
        self.transaction(turn, base)
    }

    /// Why a snapshot cannot be written on. A newer one is no help after a failed sync,
    /// and what that commit wrote may be all that is newer.
    fn outdated(&self) -> Error {
        if self.is_stopped() {
            Error::Stopped
        } else {
            Error::BusySnapshot
        }
    }

    /// Begins to write on what a snapshot showed.
    ///
    /// # Errors
    ///
    /// As [`write`](Self::write), and [`Error::BusySnapshot`] when someone
    /// committed since.
    pub fn write_from(&self, base: &Reader<S>, patience: Duration) -> Result<Transaction<'_, S>> {
        let same = || base.end() == Some(self.shared.state().appended.view.end);
        // Waiting could not help.
        if !Arc::ptr_eq(base.files(), &self.files) || !same() {
            return Err(self.outdated());
        }
        let turn = self.shared.take_turn(patience)?;
        if !same() {
            return Err(self.outdated());
        }
        let base = self.shared.snapshot(&self.files, true);
        self.transaction(turn, base)
    }

    fn transaction(&self, turn: Turn, base: Reader<S>) -> Result<Transaction<'_, S>> {
        let mut changes = base.changes()?;
        changes.may_spill(Arc::clone(&self.shared), self.options.cache);
        Ok(Transaction {
            database: self,
            changes,
            turn,
        })
    }

    /// Moves what is in the WAL into the database file, so that the WAL can
    /// start again. Waits up to `patience` for the writer, and as long for
    /// snapshots older than the last commit. Returns whether it was done.
    ///
    /// # Errors
    ///
    /// As [`write`](Self::write), and when the storage fails. Nothing is lost
    /// then.
    pub fn checkpoint(&self, patience: Duration) -> Result<bool> {
        let turn = self.shared.take_turn(patience)?;
        self.checkpoint_in(&turn, patience)
    }

    fn checkpoint_in(&self, _turn: &Turn, patience: Duration) -> Result<bool> {
        let last = self.shared.state().appended.clone();
        if last.view.wal.is_empty() {
            return Ok(true);
        }
        self.shared.sync_to(&self.files.storage, last.view.end)?;
        let until = deadline(patience);
        let mut state = self.shared.state();
        // An older snapshot may need a page as the database file has it now.
        // New ones have all pages that are moved in the WAL.
        while state.live.keys().any(|(end, _)| *end < last.view.end) {
            let (next, more) = wait(&self.shared.left, state, until);
            state = next;
            if !more {
                return Ok(false);
            }
        }
        drop(state);
        let moved = move_pages(&self.files, &last.view, last.header.page_size, last.pages);
        if let Err(error) = moved {
            if error.1 {
                self.shared.fail();
            }
            return Err(error.0);
        }
        // From here on, snapshots read these from the database file.
        for key in last.view.wal.newest() {
            self.files.cache.moved(key);
        }
        let mut state = self.shared.state();
        let mut wal = Arc::default();
        if let Some(tail) = &mut state.tail {
            // The same file goes on if someone still reads from it.
            tail.wal = Arc::new(Wal::new(last.view.wal.version(0)));
            wal = Arc::clone(&tail.wal);
        }
        state.appended.view.wal = Arc::clone(&wal);
        state.published.view.wal = wal;
        Ok(true)
    }

    /// After a commit: a checkpoint if the WAL is long enough. A snapshot in the
    /// way is no reason to try at every commit.
    fn checkpoint_if_due(&self, turn: &Turn) {
        let Some(limit) = self.options.checkpoint_after else {
            return;
        };
        let state = self.shared.state();
        let Some(tail) = &state.tail else {
            return;
        };
        let frame =
            u64::from(state.appended.header.page_size).saturating_add(to_u64(Frame::HEADER));
        let pages = tail.at.checked_div(frame).unwrap_or(0);
        let due = !state.appended.view.wal.is_empty() && pages >= state.tried.saturating_add(limit);
        drop(state);
        if !due {
            return;
        }
        let long = pages >= limit.saturating_mul(LONG);
        let patience = if long { PATIENCE } else { Duration::ZERO };
        // The commit stands whatever happens here. If a sync failed, the next
        // writer is told.
        let _ = self.checkpoint_in(turn, patience);
        self.shared.state().tried = pages;
    }

    /// Moves everything into the database file and removes the WAL, so that the
    /// file alone is the database. Returns whether that could be done: not while
    /// there are snapshots. Without it nothing is lost either.
    ///
    /// # Errors
    ///
    /// As [`checkpoint`](Self::checkpoint).
    pub fn close(self) -> Result<bool> {
        let turn = self.shared.take_turn(Duration::ZERO)?;
        if !self.checkpoint_in(&turn, Duration::ZERO)? || !self.shared.state().live.is_empty() {
            return Ok(false);
        }
        let storage = &self.files.storage;
        if storage.size(Role::Wal)?.is_some() {
            storage.remove(Role::Wal)?;
            // Or it could come back beside a file that others changed since.
            storage.sync(Role::Wal)?;
        }
        Ok(true)
    }
}

/// A write transaction: [`Changes`] that can be committed. Dropping it undoes
/// them.
#[derive(Debug)]
pub struct Transaction<'d, S> {
    database: &'d Database<S>,
    changes: Changes<S>,
    turn: Turn,
}

impl<S> Deref for Transaction<'_, S> {
    type Target = Changes<S>;

    fn deref(&self) -> &Changes<S> {
        &self.changes
    }
}

impl<S> DerefMut for Transaction<'_, S> {
    fn deref_mut(&mut self) -> &mut Changes<S> {
        &mut self.changes
    }
}

impl<S: Storage> Transaction<'_, S> {
    /// Commits. The next writer can begin before this returns, so commits that
    /// overlap share a sync.
    ///
    /// # Errors
    ///
    /// When the storage fails, or a change was left half done: then nothing is
    /// committed. After a failed sync that is not certain: the transaction can
    /// be there when the database is opened again.
    pub fn commit(self) -> Result<()> {
        let Self {
            database,
            mut changes,
            turn,
        } = self;
        let shared = &database.shared;
        let storage = &database.files.storage;
        changes.seal()?;
        if changes.is_unchanged() {
            return Ok(());
        }
        let header = Header::parse(&changes.page(PageNumber::MIN)?)
            .map_err(|error| Error::Page(1, error))?;
        let pages = changes.pages();
        let (tail, added) = changes.finish()?;
        // Its own snapshot would be in the way of a checkpoint.
        drop(changes);

        tail.wal.add(added);
        let view = View {
            end: tail.wal.version(tail.at),
            wal: Arc::clone(&tail.wal),
        };
        let end = view.end;
        let mut state = shared.state();
        state.tail = Some(tail);
        state.appended = Commit {
            header,
            pages,
            view,
        };
        let full = database.options.durability == Durability::Full;
        if !full {
            state.published = state.appended.clone();
        }
        drop(state);
        database.checkpoint_if_due(&turn);
        drop(turn);
        if full {
            shared.sync_to(storage, end)?;
        }
        Ok(())
    }
}

/// Whether there is no database yet: no byte, or only zeros, which is what a
/// power cut can leave of a first page. Unless what was there is in the WAL.
fn is_new(storage: &impl Storage) -> Result<bool> {
    let size = storage.size(Role::Database)?.unwrap_or(0);
    let Some(size) = usize::try_from(size).ok().filter(|size| *size <= 65536) else {
        return Ok(false);
    };
    if size == 0 {
        return Ok(true);
    }
    let mut bytes = vec![0; size];
    storage.read(Role::Database, 0, &mut bytes)?;
    Ok(bytes.iter().all(|byte| *byte == 0) && Log::read(storage)?.is_none())
}

fn create(storage: &impl Storage, page_size: u32) -> Result<()> {
    let page = Header::new_database(page_size).map_err(|error| Error::Page(1, error))?;
    // Those next to no database are leftovers, and must not be taken for its.
    for file in [Role::Wal, Role::Journal] {
        if storage.size(file)?.is_some() {
            storage.remove(file)?;
            storage.sync(file)?;
        }
    }
    storage.truncate(Role::Database, 0)?;
    storage.write(Role::Database, 0, &page)?;
    storage.sync(Role::Database)
}

/// Writes the start of the WAL over itself.
fn write_again(storage: &impl Storage, end: u64) -> Result<()> {
    let mut bytes = vec![0; 1 << 18];
    let mut at = 0;
    while at < end {
        let left = usize::try_from(end.saturating_sub(at)).unwrap_or(usize::MAX);
        let length = left.min(bytes.len());
        let part = bytes.get_mut(..length).unwrap_or_default();
        if storage.read(Role::Wal, at, part)? < length {
            let error = FormatError::Corrupt("the WAL changed while it was read");
            return Err(Error::Page(1, error));
        }
        storage.write(Role::Wal, at, part)?;
        at = at.saturating_add(to_u64(length));
    }
    Ok(())
}

/// An error, and whether it is that of a sync.
struct Failure(Error, bool);

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self(error, false)
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        failure.0
    }
}

/// Copies the newest version of each page into the database file and syncs
/// that. The WAL must be synced already.
fn move_pages<S: Storage>(
    files: &Files<S>,
    view: &View,
    page_size: u32,
    pages: u32,
) -> std::result::Result<(), Failure> {
    let storage = &files.storage;
    let size = usize::try_from(page_size).unwrap_or_default();
    let mut bytes = vec![0; size];
    for (number, version) in view.wal.newest() {
        if number.get() > pages {
            continue;
        }
        let at = page_offset(number, page_size);
        if let Some(page) = files.cache.get((number, version)) {
            storage.write(Role::Database, at, page.whole())?;
            continue;
        }
        let count = storage.read(Role::Wal, view.wal.place(version), &mut bytes)?;
        if count < size {
            let error = FormatError::Corrupt("the WAL changed while it was read");
            return Err(Error::Page(number.get(), error).into());
        }
        storage.write(Role::Database, at, &bytes)?;
    }
    let whole = u64::from(pages).saturating_mul(page_size.into());
    if storage.size(Role::Database)? != Some(whole) {
        storage.truncate(Role::Database, whole)?;
    }
    storage
        .sync(Role::Database)
        .map_err(|error| Failure(error, true))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::MemoryStorage;

    #[test]
    fn writers_are_served_in_the_order_they_came() {
        let database = Database::open(MemoryStorage::new(), Options::default()).unwrap();
        let patience = Duration::from_secs(60);
        let first = database.write(patience).unwrap();
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for number in 0..5 {
                let (database, order) = (&database, &order);
                scope.spawn(move || {
                    let _turn = database.write(patience).unwrap();
                    order.lock().unwrap().push(number);
                });
                // The next one comes when this one waits, however long that takes.
                while database.shared.state().writers.len() < number + 2 {
                    std::thread::yield_now();
                }
            }
            drop(first);
        });
        assert_eq!(order.into_inner().unwrap(), [0, 1, 2, 3, 4]);
    }
}
