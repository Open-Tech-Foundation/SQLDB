//! Runs programs.

use std::collections::BTreeSet;
use std::fmt;
use std::ops::Bound;
use std::sync::Arc;

use otf_sqldb_format::{Collation, KeyPart, Places, Record};
use otf_sqldb_storage::{Changes, Cursor, MemoryStorage, Reader, Resting, Source, Storage};
use otf_sqldb_syntax::Binary;

use crate::aggregate::Groups;
use crate::error::{Error, ErrorKind, Result, Undoes, invalid};
use crate::host::Session;
use crate::json::{self, Json};
use crate::pattern::{Wildcards, matches, single};
use crate::program::{Builtin, Instruction, KeyOrder, Place, Program, Register};
use crate::resolved::{Comparison, Fixed};
use crate::scalar;
use crate::sort::{Row as Kept, RowKey, Seen, Sorter, is_json, mark, search, size};
use crate::table::Table;
use crate::time::{self, Clock};
use crate::value::{OwnedValue, arithmetic, joined};
use crate::window::Windows;

mod change;

/// The most that a statement may use while it runs.
#[derive(Debug, Clone, Copy)]
pub struct RunLimits {
    /// The bytes of a text, a blob or a row.
    pub length: usize,
    /// The bytes of a pattern for `LIKE` or `GLOB`.
    pub pattern: usize,
    /// The bytes of all values it has read or calculated and still holds.
    pub memory: usize,
    /// How many instructions it may run. Long texts count for more.
    pub steps: Option<u64>,
    /// How many triggers may run inside each other.
    pub triggers: usize,
}

impl Default for RunLimits {
    fn default() -> Self {
        Self {
            length: 256 << 20,
            pattern: 50_000,
            memory: 256 << 20,
            steps: None,
            triggers: 100,
        }
    }
}

impl RunLimits {
    /// Low limits, for SQL from someone who is not trusted.
    #[must_use]
    pub fn untrusted() -> Self {
        Self {
            length: 1_000_000,
            pattern: 50,
            memory: 16 << 20,
            steps: None,
            triggers: 10,
        }
    }
}

/// A foreign key that a row breaks for now. It is to be checked again when the
/// transaction ends.
#[derive(Debug, Clone, PartialEq)]
pub struct Later {
    /// The table that has the foreign key.
    pub child: Box<str>,
    /// Its place in [`Table::foreign_keys`](crate::Table::foreign_keys).
    pub key: usize,
    /// The table that it refers to, as it was then. It says how the values compare, also
    /// if it is dropped since.
    pub parent: Arc<Table>,
    /// The values of the key.
    pub values: Box<[OwnedValue]>,
}

/// Asked now and then whether a statement should stop, because someone cancelled it
/// or its time is over.
pub type Stop<'a> = &'a dyn Fn() -> bool;

/// A register. `made` are the bytes that count as memory of the statement: those of
/// a value it read or calculated, not of one it was given.
#[derive(Debug, Clone, Default)]
struct Slot {
    value: OwnedValue,
    made: usize,
    /// Whether it is JSON that a function made, so that others take it as JSON and not
    /// as a text.
    json: bool,
}

/// What a program runs on: a database to read, or a transaction to change.
pub trait Base {
    /// Where pages are read.
    type Source: Source;
    /// Where the pages of a transaction are.
    type Storage: Storage;

    /// To read.
    fn source(&self) -> &Self::Source;
    /// To write, if that is possible.
    fn changes(&mut self) -> Option<&mut Changes<Self::Storage>>;
}

impl<S: Source> Base for &S {
    type Source = S;
    type Storage = MemoryStorage;

    fn source(&self) -> &S {
        self
    }

    fn changes(&mut self) -> Option<&mut Changes<MemoryStorage>> {
        None
    }
}

/// A snapshot that is given up with the rows.
impl<S: Storage> Base for Reader<S> {
    type Source = Self;
    type Storage = MemoryStorage;

    fn source(&self) -> &Self {
        self
    }

    fn changes(&mut self) -> Option<&mut Changes<MemoryStorage>> {
        None
    }
}

impl<T: Storage> Base for &mut Changes<T> {
    type Source = Changes<T>;
    type Storage = T;

    fn source(&self) -> &Changes<T> {
        self
    }

    fn changes(&mut self) -> Option<&mut Changes<T>> {
        Some(self)
    }
}

/// A place in a table.
struct Scan {
    /// Always there, but while it is used.
    cursor: Option<Resting>,
    /// The record of the current row, if it was needed.
    record: Vec<u8>,
    places: Places,
    loaded: bool,
    /// Whether it stands for a row of `NULL`s.
    null: bool,
    /// How to get to the row it is to be on, if it did not go there yet.
    later: Option<Instruction>,
}

/// Rows kept to be gone through several times.
#[derive(Debug, Default)]
struct Store {
    rows: Vec<Kept>,
    /// Those that are marked.
    marks: BTreeSet<usize>,
    /// The memory it takes.
    held: usize,
}

/// What a mark counts as memory.
const MARK: usize = 16;

impl Scan {
    /// Uses the cursor.
    fn on<S: Source, T>(
        &mut self,
        source: &S,
        act: impl FnOnce(&mut Cursor<'_, S>) -> otf_sqldb_storage::Result<T>,
    ) -> Result<T> {
        let resting = self.cursor.take();
        let mut cursor = resting
            .ok_or_else(|| internal("a cursor in use"))?
            .on(source);
        let done = act(&mut cursor);
        self.cursor = Some(cursor.rest());
        Ok(done?)
    }
}

/// To the last entry before the current one, or if it is behind them all, the last.
fn step_back<S: Source>(cursor: &mut Cursor<'_, S>) -> otf_sqldb_storage::Result<bool> {
    if cursor.is_on_entry() {
        cursor.backward()
    } else {
        cursor.last()
    }
}

/// What a program had when it called another.
struct Frame<'a> {
    program: &'a Program,
    at: Place,
    registers: Vec<Slot>,
    scans: Vec<Option<Scan>>,
    returns: Vec<Place>,
    sorters: Vec<Sorter>,
    sets: Vec<Seen>,
    groups: Vec<Groups>,
    windows: Vec<Windows>,
    stores: Vec<Store>,
    memory: usize,
    changed: u64,
    before: Option<u64>,
    inserted: Option<i64>,
    /// Where it goes on if the row is to be left alone.
    leave: Place,
}

/// The rows of a running statement.
pub struct Rows<'a, B> {
    /// The statement's own program, and the one that runs.
    whole: &'a Program,
    program: &'a Program,
    /// Those that wait for it.
    frames: Vec<Frame<'a>>,
    /// How often each trigger is among them, and how many there are in all.
    active: Vec<u32>,
    depth: usize,
    /// For each foreign key the keys that have no parent, and what they take.
    keys: Vec<Seen>,
    noted: usize,
    sequences: Vec<change::Sequence>,
    base: B,
    parameters: &'a [OwnedValue],
    limits: RunLimits,
    stop: Option<Stop<'a>>,
    session: Session<'a>,
    /// The time, once it was asked for.
    now: Option<i64>,
    at: Place,
    registers: Vec<Slot>,
    scans: Vec<Option<Scan>>,
    returns: Vec<Place>,
    sorters: Vec<Sorter>,
    sets: Vec<Seen>,
    groups: Vec<Groups>,
    windows: Vec<Windows>,
    stores: Vec<Store>,
    memory: usize,
    /// Rows inserted, updated or deleted.
    changed: u64,
    /// The same of the last statement in a trigger, and of all of them.
    before: Option<u64>,
    more: u64,
    /// The number of the last row inserted.
    inserted: Option<i64>,
    later: Vec<Later>,
    /// All it has done, in instructions.
    steps: u64,
    /// When to ask again whether to stop.
    ask: u64,
    done: bool,
}

/// A row of a result. It is there until the next one is asked for.
#[derive(Debug, Clone, Copy)]
pub struct Row<'r>(&'r [Slot]);

impl<'r> Row<'r> {
    /// How many columns it has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether it has none, which no query's row does.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value of a column, from 0 on.
    #[must_use]
    pub fn value(&self, column: usize) -> Option<&'r OwnedValue> {
        self.0.get(column).map(|slot| &slot.value)
    }

    /// All values.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &'r OwnedValue> + use<'r> {
        self.0.iter().map(|slot| &slot.value)
    }
}

impl<B> fmt::Debug for Rows<'_, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rows")
            .field("at", &self.at)
            .field("steps", &self.steps)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl Program {
    /// Runs it. Nothing happens until the first row is asked for.
    ///
    /// The schema of `source` must be the one it was compiled for. A parameter that
    /// is not given is `NULL`.
    #[must_use]
    pub fn run<'a, S: Source>(
        &'a self,
        source: &'a S,
        parameters: &'a [OwnedValue],
        limits: RunLimits,
        stop: Option<Stop<'a>>,
    ) -> Rows<'a, &'a S> {
        self.run_on(source, parameters, limits, stop)
    }

    /// The same in a transaction, which it may change. If it fails, what it did
    /// until then stays there: [`Error::undoes`](crate::Error::undoes) says what to do
    /// about that.
    #[must_use]
    pub fn write<'a, T: Storage>(
        &'a self,
        changes: &'a mut Changes<T>,
        parameters: &'a [OwnedValue],
        limits: RunLimits,
        stop: Option<Stop<'a>>,
    ) -> Rows<'a, &'a mut Changes<T>> {
        self.run_on(changes, parameters, limits, stop)
    }

    /// The same on either of these.
    #[must_use]
    pub fn run_on<'a, B: Base>(
        &'a self,
        base: B,
        parameters: &'a [OwnedValue],
        limits: RunLimits,
        stop: Option<Stop<'a>>,
    ) -> Rows<'a, B> {
        Rows {
            whole: self,
            program: self,
            frames: Vec::new(),
            active: vec![0; self.triggers as usize],
            depth: 0,
            keys: vec![Seen::new(); self.links.len()],
            noted: 0,
            sequences: (0..self.sequences).map(|_| <_>::default()).collect(),
            base,
            parameters,
            limits,
            stop,
            session: Session::default(),
            now: None,
            at: 0,
            registers: vec![Slot::default(); self.registers as usize],
            scans: (0..self.cursors).map(|_| None).collect(),
            returns: Vec::new(),
            sorters: self.sorters.iter().map(|_| Sorter::default()).collect(),
            sets: vec![Seen::new(); self.sets.len()],
            groups: self.groupings.iter().map(|_| Groups::default()).collect(),
            windows: self.windowings.iter().map(|_| Windows::default()).collect(),
            stores: self.stores.iter().map(|_| Store::default()).collect(),
            memory: 0,
            changed: 0,
            before: None,
            more: 0,
            inserted: None,
            later: Vec::new(),
            steps: 0,
            ask: 0,
            done: false,
        }
    }
}

/// Between two questions whether to stop.
const PATIENCE: u64 = 1000;
/// So many bytes count as one instruction.
const BYTES: usize = 64;

/// An index has an entry for a row that is not there.
fn lost() -> Error {
    ErrorKind::Record(otf_sqldb_format::Error::Corrupt(
        "an index entry without a row",
    ))
    .into()
}

fn key_parts<'k>(program: &Program, registers: &'k [Slot], key: u32) -> Result<Vec<KeyPart<'k>>> {
    let key = program.keys.get(key as usize);
    let key = key.ok_or_else(|| internal("a key"))?.iter();
    key.map(|(register, order)| {
        let slot = registers.get(*register as usize);
        Ok(KeyPart {
            value: slot.ok_or_else(|| internal("a register"))?.value.borrowed(),
            collation: order.collation,
            descending: order.descending,
        })
    })
    .collect()
}

/// Compares rows value by value: the first that differ decide, and a `NULL` before
/// them leaves it open.
fn compare_rows(
    operator: Binary,
    how: &[Comparison],
    left: &[OwnedValue],
    right: &[OwnedValue],
) -> Option<bool> {
    let null =
        |one: &OwnedValue, two: &OwnedValue| *one == OwnedValue::Null || *two == OwnedValue::Null;
    let mut pairs = left.iter().zip(right).zip(how);
    if matches!(operator, Binary::Is | Binary::IsNot) {
        let same = pairs.all(|((one, two), how)| one.compared(two, *how).is_eq());
        return Some(same == (operator == Binary::Is));
    }
    if matches!(operator, Binary::Equal | Binary::NotEqual) {
        let mut open = false;
        for ((one, two), how) in pairs {
            if null(one, two) {
                open = true;
            } else if one.compared(two, *how).is_ne() {
                return Some(operator == Binary::NotEqual);
            }
        }
        return (!open).then_some(operator == Binary::Equal);
    }
    for ((one, two), how) in pairs {
        if null(one, two) {
            return None;
        }
        let order = one.compared(two, *how);
        if order.is_ne() {
            let less = matches!(operator, Binary::Less | Binary::LessEqual);
            return Some(order.is_lt() == less);
        }
    }
    Some(matches!(operator, Binary::LessEqual | Binary::GreaterEqual))
}

pub(crate) fn internal(what: &str) -> Error {
    ErrorKind::Internal(what.to_owned()).into()
}

/// The rows that a statement gave, when it has ended.
#[derive(Debug, Default)]
pub struct KeptRows {
    rows: Vec<Vec<Slot>>,
    /// How many were given.
    at: usize,
}

impl KeptRows {
    /// The next row, or `None` after the last.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Row<'_>> {
        let row = self.rows.get(self.at)?;
        self.at = self.at.saturating_add(1);
        Some(Row(row))
    }
}

impl<'a, B> Rows<'a, B> {
    /// Tells the statement what its functions can ask for. Without this there is no
    /// clock and no randomness, and nothing has changed.
    #[must_use]
    pub fn within(self, session: Session<'a>) -> Self {
        Self { session, ..self }
    }
}

impl<B: Base> Rows<'_, B> {
    /// The next row, or `None` after the last. After an error there are no more.
    ///
    /// # Errors
    ///
    /// When the database is damaged or cannot be read, a value is not allowed where
    /// it is used, a limit is passed, or the host stops it.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        if self.done {
            return Ok(None);
        }
        // Unless there is a row.
        self.done = true;
        let more = self.advance();
        let stays = match &more {
            Ok(more) => !more,
            Err(error) => error.undoes() == Undoes::Nothing,
        };
        if stays {
            self.keep_later();
        }
        if !more? {
            self.frames.clear();
            self.keys.clear();
            self.scans.clear();
            self.sorters.clear();
            self.sets.clear();
            self.groups.clear();
            self.windows.clear();
            self.stores.clear();
            return Ok(None);
        }
        self.done = false;
        Ok(Some(self.current()))
    }

    /// Runs to the end, and keeps the rows. They count towards the limit on memory as
    /// long as it runs.
    ///
    /// # Errors
    ///
    /// As [`next`](Self::next).
    pub fn keep(&mut self) -> Result<KeptRows> {
        let mut kept = KeptRows::default();
        while let Some(Row(row)) = self.next()? {
            kept.rows.push(row.to_vec());
        }
        Ok(kept)
    }

    /// Moves to the next row. `false` after the last.
    pub(crate) fn advance_row(&mut self) -> Result<bool> {
        Ok(self.next()?.is_some())
    }

    /// The row it is on.
    pub(crate) fn current(&self) -> Row<'_> {
        let first = self.program.first as usize;
        let row = self.registers.get(first..).unwrap_or_default();
        Row(row.get(..self.program.columns.len()).unwrap_or_default())
    }

    /// All it has done, in instructions.
    pub(crate) fn steps(&self) -> u64 {
        self.steps
    }

    /// Sets how much it may do in all.
    pub(crate) fn limit_steps(&mut self, most: Option<u64>) {
        self.limits.steps = most;
    }

    /// Hands over the keys that are to be checked later.
    fn keep_later(&mut self) {
        for of in &self.whole.later {
            let set = self.keys.get_mut(of.link as usize).map(std::mem::take);
            let keys = set.into_iter().flatten().map(|key| Later {
                child: of.child.clone(),
                key: of.key,
                parent: Arc::clone(&of.parent),
                values: key.row,
            });
            self.later.extend(keys);
        }
    }

    /// How many rows it inserted, updated or deleted. Not those it replaced or
    /// changed for a foreign key, and not those that triggers changed.
    #[must_use]
    pub fn changed(&self) -> u64 {
        // It can have failed in a trigger.
        let own = self.frames.first();
        own.map_or(self.changed, |own| own.changed)
    }

    /// The same with those of foreign keys and triggers.
    #[must_use]
    pub fn changed_in_all(&self) -> u64 {
        self.changed().saturating_add(self.more)
    }

    /// The number of the last row it inserted, if it did.
    #[must_use]
    pub fn inserted(&self) -> Option<i64> {
        let own = self.frames.first();
        own.map_or(self.inserted, |own| own.inserted)
    }

    /// The foreign keys that are to be checked when the transaction ends, if what the
    /// statement did stays. Known once there are no more rows, or an error.
    pub fn take_later(&mut self) -> Vec<Later> {
        std::mem::take(&mut self.later)
    }

    /// Counts work, and stops when there was too much.
    fn spend(&mut self, bytes: usize) -> Result<()> {
        let work = (bytes / BYTES).saturating_add(1);
        self.steps = self.steps.saturating_add(work as u64);
        if self.limits.steps.is_some_and(|most| self.steps > most) {
            return Err(ErrorKind::Limit("instructions run").into());
        }
        if self.steps >= self.ask {
            self.ask = self.steps.saturating_add(PATIENCE);
            if self.stop.is_some_and(|stop| stop()) {
                return Err(ErrorKind::Interrupted.into());
            }
        }
        Ok(())
    }

    fn get(&self, register: Register) -> Result<&OwnedValue> {
        let slot = self.registers.get(register as usize);
        slot.map(|slot| &slot.value)
            .ok_or_else(|| internal("a register"))
    }

    fn put(&mut self, to: Register, slot: Slot) -> Result<()> {
        let old = self.registers.get_mut(to as usize);
        let old = std::mem::replace(old.ok_or_else(|| internal("a register"))?, slot);
        self.memory = self.memory.saturating_sub(old.made);
        let made = self.registers.get(to as usize).map_or(0, |slot| slot.made);
        self.memory = self.memory.saturating_add(made);
        if self.memory.saturating_add(self.noted) > self.limits.memory {
            return Err(ErrorKind::Limit("memory").into());
        }
        Ok(())
    }

    /// A value it only passes on.
    fn give(&mut self, to: Register, value: OwnedValue) -> Result<()> {
        let slot = Slot {
            value,
            ..Slot::default()
        };
        self.put(to, slot)
    }

    /// A value it made.
    fn set(&mut self, to: Register, value: OwnedValue) -> Result<()> {
        let made = value.size();
        if made > 0 {
            self.spend(made)?;
        }
        let json = false;
        self.put(to, Slot { value, made, json })
    }

    /// Says whether a value is JSON.
    fn mark(&mut self, to: Register, json: bool) {
        if let Some(slot) = self.registers.get_mut(to as usize) {
            slot.json = json;
        }
    }

    fn change(
        &mut self,
        register: Register,
        change: impl FnOnce(OwnedValue) -> OwnedValue,
    ) -> Result<()> {
        let slot = self.registers.get_mut(register as usize);
        let slot = slot.ok_or_else(|| internal("a register"))?;
        let (value, made) = (std::mem::take(&mut slot.value), slot.made);
        let json = slot.json;
        // Reading a number from a text takes time too.
        let size = value.size();
        let value = change(value);
        self.spend(size)?;
        let made = if value.size() == size {
            made
        } else {
            value.size()
        };
        let json = json && matches!(value, OwnedValue::Text(_));
        self.put(register, Slot { value, made, json })
    }

    fn scan(&mut self, cursor: u32) -> Result<&mut Scan> {
        let scan = self.scans.get_mut(cursor as usize).and_then(Option::as_mut);
        scan.ok_or_else(|| internal("a cursor that is not open"))
    }

    /// Uses a cursor.
    fn on<T>(
        &mut self,
        cursor: u32,
        act: impl FnOnce(&mut Cursor<'_, B::Source>) -> otf_sqldb_storage::Result<T>,
    ) -> Result<T> {
        let scan = self.scans.get_mut(cursor as usize).and_then(Option::as_mut);
        let scan = scan.ok_or_else(|| internal("a cursor that is not open"))?;
        scan.on(self.base.source(), act)
    }

    /// Moves a cursor to another row.
    fn go<T>(
        &mut self,
        cursor: u32,
        act: impl FnOnce(&mut Cursor<'_, B::Source>) -> otf_sqldb_storage::Result<T>,
    ) -> Result<T> {
        let scan = self.scan(cursor)?;
        scan.loaded = false;
        scan.null = false;
        scan.later = None;
        self.on(cursor, act)
    }

    /// Lets another program run, and waits for it. A trigger that waits already is not
    /// run again, unless that is asked for.
    fn call(&mut self, program: u32, first: Register, leave: Place) -> Result<()> {
        let program = self.whole.called.get(program as usize);
        let program = program.ok_or_else(|| internal("a program"))?;
        if let Some(trigger) = program.trigger {
            let active = self.active.get_mut(trigger as usize);
            let active = active.ok_or_else(|| internal("a trigger"))?;
            if *active > 0 && !self.whole.recursive {
                return Ok(());
            }
            if self.depth >= self.limits.triggers {
                return Err(ErrorKind::Limit("triggers inside each other").into());
            }
            *active = active.saturating_add(1);
            self.depth = self.depth.saturating_add(1);
        }
        let first = first as usize;
        let given = self.registers.get(first..).unwrap_or_default();
        let given = given.get(..program.arguments as usize).unwrap_or_default();
        let mut registers = Vec::with_capacity(program.registers as usize);
        registers.extend_from_slice(given);
        registers.resize_with(program.registers as usize, Slot::default);
        let made: usize = given.iter().map(|slot| slot.made).sum();
        let frame = Frame {
            at: std::mem::replace(&mut self.at, 0),
            registers: std::mem::replace(&mut self.registers, registers),
            scans: std::mem::replace(
                &mut self.scans,
                (0..program.cursors).map(|_| None).collect(),
            ),
            returns: std::mem::take(&mut self.returns),
            sorters: std::mem::replace(
                &mut self.sorters,
                program.sorters.iter().map(|_| Sorter::default()).collect(),
            ),
            sets: std::mem::replace(&mut self.sets, vec![Seen::new(); program.sets.len()]),
            groups: std::mem::replace(
                &mut self.groups,
                program
                    .groupings
                    .iter()
                    .map(|_| Groups::default())
                    .collect(),
            ),
            windows: std::mem::replace(
                &mut self.windows,
                program
                    .windowings
                    .iter()
                    .map(|_| Windows::default())
                    .collect(),
            ),
            stores: std::mem::replace(
                &mut self.stores,
                program.stores.iter().map(|_| Store::default()).collect(),
            ),
            memory: self.memory,
            changed: std::mem::take(&mut self.changed),
            before: self.before,
            inserted: self.inserted,
            leave,
            program: std::mem::replace(&mut self.program, program),
        };
        self.frames.push(frame);
        let slots = (program.registers as usize).saturating_mul(size_of::<Slot>());
        let size = slots.saturating_add(size_of::<Frame<'_>>());
        self.holds(0, size.saturating_add(made))?;
        self.spend(size.saturating_add(made))
    }

    /// Goes on with the program that called this one.
    fn back(&mut self, leaves: bool) -> Result<()> {
        let frame = self.frames.pop();
        let frame = frame.ok_or_else(|| internal("a program that waits"))?;
        if let Some(trigger) = self.program.trigger {
            if let Some(active) = self.active.get_mut(trigger as usize) {
                *active = active.saturating_sub(1);
            }
            self.depth = self.depth.saturating_sub(1);
        }
        self.program = frame.program;
        self.at = if leaves { frame.leave } else { frame.at };
        self.registers = frame.registers;
        self.scans = frame.scans;
        self.returns = frame.returns;
        self.sorters = frame.sorters;
        self.sets = frame.sets;
        self.groups = frame.groups;
        self.windows = frame.windows;
        self.stores = frame.stores;
        self.memory = frame.memory;
        self.changed = frame.changed;
        self.before = frame.before;
        self.inserted = frame.inserted;
        Ok(())
    }

    /// The instructions for keys that have no parent.
    fn key(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let (I::NoteKey { link, first } | I::NextKey { link, first, .. }) = instruction else {
            return Err(internal("a step with a key"));
        };
        let wrong = || internal("a foreign key");
        let of = self.whole.links.get(link as usize).ok_or_else(wrong)?;
        if let I::NextKey { at, .. } = instruction {
            let next = self.keys.get_mut(link as usize).ok_or_else(wrong)?;
            if let Some(next) = next.pop_first() {
                self.noted = self.noted.saturating_sub(size(&next.row));
                self.unpack(first, of.width as usize, next.row)?;
                self.at = at;
            }
            return Ok(());
        }
        let row = self.row(first, of.width as usize)?;
        let count = self.keys.get(link as usize).map_or(0, Seen::len);
        self.spend(search(&row, count))?;
        let taken = size(&row);
        let orders = Arc::clone(&of.orders);
        let own = self.keys.get_mut(link as usize).ok_or_else(wrong)?;
        let old = own.replace(RowKey { row, orders });
        let old = old.map_or(0, |old| size(&old.row));
        self.noted = self.noted.saturating_sub(old).saturating_add(taken);
        self.holds(0, 0)
    }

    fn jump_if(&mut self, jump: bool, at: Place) {
        if jump {
            self.at = at;
        }
    }

    /// Runs on to the next row, and says whether there is one.
    fn advance(&mut self) -> Result<bool> {
        loop {
            let instruction = self.program.code.get(self.at as usize);
            let instruction = *instruction.ok_or_else(|| internal("the end of a program"))?;
            self.at = self.at.saturating_add(1);
            self.spend(0)?;
            match instruction {
                Instruction::Row => return Ok(true),
                Instruction::Halt if self.frames.is_empty() => return Ok(false),
                Instruction::Halt => self.back(false)?,
                other => self.step(other)?,
            }
        }
    }

    fn step(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        match instruction {
            I::Constant { constant, to } => {
                let value = self.program.constants.get(constant as usize);
                let value = value.ok_or_else(|| internal("a constant"))?.clone();
                self.give(to, value)
            }
            I::Integer { value, to } => self.give(to, OwnedValue::Integer(value)),
            I::Parameter { number, to } => {
                let place = (number as usize).checked_sub(1);
                let value = place.and_then(|place| self.parameters.get(place));
                self.give(to, value.cloned().unwrap_or_default())
            }
            I::Copy { from, to } => {
                let slot = self.registers.get(from as usize).cloned();
                self.put(to, slot.ok_or_else(|| internal("a register"))?)
            }
            I::Calculate { .. }
            | I::Compare { .. }
            | I::Logic { .. }
            | I::Not { .. }
            | I::BitNot { .. }
            | I::Minus { .. }
            | I::IsNull { .. }
            | I::IsTruth { .. }
            | I::Cast { .. }
            | I::Convert { .. }
            | I::Plain { .. }
            | I::Widen { .. }
            | I::Adapt { .. }
            | I::Call { .. } => self.calculate(instruction),
            I::Jump { at } => {
                self.at = at;
                Ok(())
            }
            I::JumpIfNull { value, at } => {
                let jump = *self.get(value)? == OwnedValue::Null;
                self.jump_if(jump, at);
                Ok(())
            }
            I::JumpUnless { value, at } => {
                let jump = self.truth(value)? != Some(true);
                self.jump_if(jump, at);
                Ok(())
            }
            I::JumpIf { value, at } => {
                let jump = self.truth(value)? == Some(true);
                self.jump_if(jump, at);
                Ok(())
            }
            I::Decide { and, value, at } => {
                let truth = self.truth(value)?;
                if truth == Some(!and) {
                    self.give(value, truth.into())?;
                    self.at = at;
                }
                Ok(())
            }
            I::Enter { at } => {
                // Each is a generated column that another needs, and none needs itself.
                if self.returns.len() > self.program.code.len() {
                    return Err(internal("routines without end"));
                }
                self.returns.push(self.at);
                self.at = at;
                Ok(())
            }
            I::Run { program, first, at } => self.call(program, first, at),
            I::Leave => self.back(true),
            I::NoteKey { .. } | I::NextKey { .. } => self.key(instruction),
            I::Return => {
                self.at = self.returns.pop().ok_or_else(|| internal("a return"))?;
                Ok(())
            }
            I::Open {
                cursor,
                root,
                keyed,
            } => {
                let place = self.scans.get_mut(cursor as usize);
                let place = place.ok_or_else(|| internal("a cursor"))?;
                // A loop in another starts often, always on the same tree.
                if place.is_some() {
                    return Ok(());
                }
                let source = self.base.source();
                let cursor = if keyed {
                    Cursor::on_index(source, root)
                } else {
                    Cursor::on_table(source, root)
                };
                *place = Some(Scan {
                    cursor: Some(cursor.rest()),
                    record: Vec::new(),
                    places: Places::default(),
                    loaded: false,
                    null: false,
                    later: None,
                });
                Ok(())
            }
            I::First { cursor, back, at } => {
                let found = self.go(
                    cursor,
                    |cursor| {
                        if back { cursor.last() } else { cursor.first() }
                    },
                )?;
                self.jump_if(!found, at);
                Ok(())
            }
            I::Next { cursor, back, at } => {
                let found = self.go(cursor, |cursor| {
                    if back {
                        cursor.backward()
                    } else {
                        cursor.forward()
                    }
                })?;
                self.jump_if(found, at);
                Ok(())
            }
            I::SeekRow { .. }
            | I::PastRow { .. }
            | I::FindRow { .. }
            | I::Seek { .. }
            | I::Past { .. }
            | I::Find { .. }
            | I::RowEdge { .. }
            | I::Gather { .. }
            | I::Item { .. } => self.look_up(instruction),
            I::Column {
                cursor,
                place,
                missing,
                to,
            } => {
                if self.scan(cursor)?.null {
                    return self.give(to, OwnedValue::Null);
                }
                self.arrive(cursor)?;
                self.load(cursor)?;
                let scan = self.scan(cursor)?;
                let value = scan.places.value(&scan.record, place as usize);
                let value = value.map_err(|error| Error::from(ErrorKind::Record(error)))?;
                let value = match value.map(OwnedValue::from) {
                    Some(value) => value,
                    None => {
                        let missing = self.program.constants.get(missing as usize);
                        missing.ok_or_else(|| internal("a constant"))?.clone()
                    }
                };
                self.set(to, value)
            }
            I::Rowid { cursor, to } => {
                if self.scan(cursor)?.null {
                    return self.give(to, OwnedValue::Null);
                }
                self.arrive(cursor)?;
                let number = self.on(cursor, |cursor| cursor.rowid())?;
                let number = number.ok_or_else(|| internal("a row without a number"))?;
                self.give(to, OwnedValue::Integer(number))
            }
            I::Clear { list } => {
                let list = self.program.lists.get(list as usize);
                for register in list.ok_or_else(|| internal("a list"))? {
                    self.give(*register, OwnedValue::Null)?;
                }
                Ok(())
            }
            I::WholeNumber { value } => {
                let whole = self.get(value)?.whole();
                let whole = whole.ok_or_else(|| invalid("datatype mismatch"))?;
                self.give(value, OwnedValue::Integer(whole))
            }
            I::Skip { value, at } => {
                let left = self.count_down(value)?;
                self.jump_if(left.is_some(), at);
                Ok(())
            }
            I::Count { value, at } => {
                let left = self.count_down(value)?;
                self.jump_if(left == Some(0), at);
                Ok(())
            }
            I::Sort { .. }
            | I::SortAdd { .. }
            | I::SortEnd { .. }
            | I::SortNext { .. }
            | I::Seen { .. }
            | I::Repeats { .. } => self.order(instruction),
            I::CountRows { cursor, to } => self.count_rows(cursor, to),
            I::Group { .. }
            | I::SameGroup { .. }
            | I::Step { .. }
            | I::UnlessKept { .. }
            | I::Keep { .. }
            | I::NextGroup { .. } => self.group(instruction),
            I::Forget { .. }
            | I::SetAdd { .. }
            | I::SetRemove { .. }
            | I::SetMove { .. }
            | I::SetNext { .. }
            | I::SetItem { .. }
            | I::Collect { .. }
            | I::SetSeek { .. }
            | I::Member { .. } => self.set_of_rows(instruction),
            I::ForgetWindows { .. }
            | I::WindowAdd { .. }
            | I::WindowEnd { .. }
            | I::WindowNext { .. } => self.window(instruction),
            I::ForgetGroups { grouping } => {
                let place = self.groups.get_mut(grouping as usize);
                let old = std::mem::take(place.ok_or_else(|| internal("groups"))?);
                self.holds(old.held(), 0)
            }
            I::CompareRows {
                operator,
                how,
                left,
                right,
                to,
            } => {
                let how = self.program.comparisons.get(how as usize);
                let how = how.ok_or_else(|| internal("comparisons"))?;
                let (left, right) = (self.row(left, how.len())?, self.row(right, how.len())?);
                self.spend(size(&left).min(size(&right)))?;
                self.give(to, compare_rows(operator, how, &left, &right).into())
            }
            I::Drop { .. }
            | I::Put { .. }
            | I::List { .. }
            | I::Json { .. }
            | I::Fetch { .. }
            | I::Mark { .. }
            | I::Unmark { .. }
            | I::IfMarked { .. } => self.store(instruction),
            I::NullRow { cursor } => {
                let scan = self.scan(cursor)?;
                scan.null = true;
                scan.later = None;
                Ok(())
            }
            I::IfNullRow { cursor, at } => {
                let null = self.scan(cursor)?.null;
                self.jump_if(null, at);
                Ok(())
            }
            I::Start { routine, at } => self.give(routine, OwnedValue::Integer(at.into())),
            I::Swap { routine } => {
                let next = u32::try_from(self.integer(routine)?);
                let next = next.map_err(|_| internal("a place"))?;
                self.give(routine, OwnedValue::Integer(self.at.into()))?;
                self.at = next;
                Ok(())
            }
            I::NotNull { .. }
            | I::Check { .. }
            | I::Fail { .. }
            | I::Conform { .. }
            | I::Raise { .. }
            | I::Counted
            | I::SequenceUsed { .. }
            | I::NewRow { .. }
            | I::RowTaken { .. }
            | I::EntryTaken { .. }
            | I::Locate { .. }
            | I::LocateKey { .. }
            | I::PutRow { .. }
            | I::PutEntry { .. }
            | I::RemoveRow { .. }
            | I::RemoveEntry { .. }
            | I::Empty { .. }
            | I::Changed { .. }
            | I::SequenceRead { .. }
            | I::SequenceWrite { .. } => self.write(instruction),
            I::Row | I::Halt => Err(internal("a step")),
        }
    }

    /// The instructions that find rows by number or key.
    fn look_up(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        match instruction {
            I::SeekRow {
                cursor,
                back,
                value,
                at,
            } => {
                let number = self.integer(value)?;
                let found = self.go(cursor, |cursor| {
                    if !cursor.seek_row(number)? && back {
                        step_back(cursor)?;
                    }
                    Ok(cursor.is_on_entry())
                })?;
                self.jump_if(!found, at);
                Ok(())
            }
            I::PastRow {
                cursor,
                back,
                value,
                at,
            } => {
                let most = self.integer(value)?;
                let number = self.on(cursor, |cursor| cursor.rowid())?;
                let number = number.ok_or_else(|| internal("a row without a number"))?;
                let past = if back { number < most } else { number > most };
                self.jump_if(past, at);
                Ok(())
            }
            I::FindRow {
                cursor,
                value,
                later,
            } => {
                if later {
                    return self.postpone(cursor, instruction);
                }
                let OwnedValue::Integer(number) = *self.get(value)? else {
                    return Err(lost());
                };
                if self.go(cursor, |cursor| cursor.seek_row(number))? {
                    Ok(())
                } else {
                    Err(lost())
                }
            }
            I::Seek {
                cursor,
                back,
                key,
                after,
                at,
            } => {
                self.seek(cursor, key, after)?;
                let found = self.go(cursor, |cursor| {
                    if back {
                        step_back(cursor)?;
                    }
                    Ok(cursor.is_on_entry())
                })?;
                self.jump_if(!found, at);
                Ok(())
            }
            I::Past {
                cursor,
                back,
                key,
                equal,
                at,
            } => {
                self.load(cursor)?;
                let key = key_parts(self.program, &self.registers, key)?;
                let scan = self.scans.get(cursor as usize).and_then(Option::as_ref);
                let scan = scan.ok_or_else(|| internal("a cursor that is not open"))?;
                let order = Record::parse(&scan.record).and_then(|record| record.compare(&key));
                let order = order.map_err(|error| Error::from(ErrorKind::Record(error)))?;
                let past = if back { order.is_lt() } else { order.is_gt() };
                self.jump_if(past || (equal && order.is_eq()), at);
                Ok(())
            }
            I::Find { cursor, key, later } => {
                if later {
                    return self.postpone(cursor, instruction);
                }
                if self.seek(cursor, key, false)? {
                    Ok(())
                } else {
                    Err(lost())
                }
            }
            I::RowEdge {
                value,
                high,
                exclusive,
                at,
            } => match self.get(value)?.row_edge(high, exclusive) {
                Some(number) => self.give(value, OwnedValue::Integer(number)),
                None => {
                    self.at = at;
                    Ok(())
                }
            },
            I::Gather {
                first,
                count,
                order,
            } => self.gather(first, count, order),
            I::Item {
                first,
                count,
                given,
                to,
                at,
            } => {
                let next = self.integer(given)?;
                let place = u32::try_from(next).ok().filter(|place| *place < count);
                let slot = place.and_then(|place| {
                    let register = first.checked_add(place)?;
                    self.registers.get(register as usize).cloned()
                });
                match slot {
                    Some(slot) if slot.value != OwnedValue::Null => {
                        self.give(given, OwnedValue::Integer(next.saturating_add(1)))?;
                        self.put(to, slot)
                    }
                    _ => {
                        self.at = at;
                        Ok(())
                    }
                }
            }
            _ => Err(internal("a way to find rows")),
        }
    }

    /// Copies registers side by side.
    fn row(&self, first: Register, width: usize) -> Result<Kept> {
        let first = first as usize;
        let slots = self.registers.get(first..first.saturating_add(width));
        let slots = slots.ok_or_else(|| internal("a row"))?;
        Ok(slots.iter().map(|slot| slot.value.clone()).collect())
    }

    /// The same, and which of them are JSON.
    fn marked_row(&self, first: Register, width: usize) -> Result<Vec<OwnedValue>> {
        let mut row = self.row(first, width)?.into_vec();
        let slots = self.registers.iter().skip(first as usize).take(width);
        mark(&mut row, slots.map(|slot| slot.json));
        Ok(row)
    }

    /// Puts a row of so many values into registers side by side.
    fn unpack(&mut self, first: Register, width: usize, row: Kept) -> Result<()> {
        let json: Vec<_> = (0..width)
            .map(|place| is_json(&row, width, place))
            .collect();
        for ((to, value), json) in (first..).zip(row).zip(json) {
            let made = value.size();
            self.put(to, Slot { value, made, json })?;
        }
        Ok(())
    }

    /// Counts what something holds now and did before as memory.
    fn holds(&mut self, before: usize, after: usize) -> Result<()> {
        self.memory = self.memory.saturating_sub(before).saturating_add(after);
        if self.memory.saturating_add(self.noted) > self.limits.memory {
            return Err(ErrorKind::Limit("memory").into());
        }
        Ok(())
    }

    /// The instructions that sort rows and leave out equal ones.
    fn order(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let program = self.program;
        let (I::Sort { sorter, .. }
        | I::SortAdd { sorter, .. }
        | I::SortEnd { sorter }
        | I::SortNext { sorter, .. }) = instruction
        else {
            let (I::Seen { set, first, at } | I::Repeats { set, first, at }) = instruction else {
                return Err(internal("a way to order rows"));
            };
            let orders = program.sets.get(set as usize);
            let of = orders.ok_or_else(|| internal("a set"))?;
            let orders = Arc::clone(&of.orders);
            if matches!(instruction, I::Repeats { .. }) {
                let last = self.sets.get(set as usize).and_then(Seen::first);
                if last.is_some_and(|last| last.is(self.values(first))) {
                    self.at = at;
                    return Ok(());
                }
                let old = self.sets.get_mut(set as usize).map(std::mem::take);
                let old = old.iter().flatten().map(|key| size(&key.row)).sum();
                self.holds(old, 0)?;
            }
            let row = self.row(first, of.width as usize)?;
            let count = self.sets.get(set as usize).map_or(0, Seen::len);
            self.spend(search(&row, count))?;
            let taken = size(&row);
            let seen = self.sets.get_mut(set as usize);
            let seen = seen.ok_or_else(|| internal("a set"))?;
            if seen.insert(RowKey { row, orders }) {
                return self.holds(0, taken);
            }
            self.at = at;
            return Ok(());
        };
        let sorting = program.sorters.get(sorter as usize);
        let sorting = sorting.ok_or_else(|| internal("a sorter"))?;
        // Taken out, so that it can count its work.
        let place = self.sorters.get_mut(sorter as usize);
        let mut own = std::mem::take(place.ok_or_else(|| internal("a sorter"))?);
        let before = own.held();
        match instruction {
            I::Sort { limit, offset, .. } => {
                let most = match limit {
                    Some(limit) => {
                        let offset = offset.map_or(Ok(0), |offset| self.integer(offset))?.max(0);
                        let limit = self.integer(limit)?;
                        // Below 0 there is none.
                        let most = (limit >= 0).then(|| limit.saturating_add(offset));
                        most.and_then(|most| usize::try_from(most).ok())
                    }
                    None => None,
                };
                own = Sorter::new(most);
            }
            I::SortAdd { first, .. } => {
                let row = self.row(first, sorting.width as usize)?;
                own.add(row, sorting, |bytes| self.spend(bytes))?;
            }
            I::SortEnd { .. } => own.finish(sorting, |bytes| self.spend(bytes))?,
            I::SortNext { first, at, .. } => {
                if let Some(row) = own.next() {
                    self.unpack(first, sorting.width as usize, row)?;
                    self.at = at;
                }
            }
            _ => return Err(internal("a way to order rows")),
        }
        let after = own.held();
        if let Some(place) = self.sorters.get_mut(sorter as usize) {
            *place = own;
        }
        self.holds(before, after)
    }

    /// The instructions about sets of rows.
    fn set_of_rows(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let (I::Forget { set }
        | I::SetAdd { set, .. }
        | I::SetRemove { set, .. }
        | I::SetMove { set, .. }
        | I::SetNext { set, .. }
        | I::SetItem { set, .. }
        | I::Collect { set, .. }
        | I::SetSeek { set, .. }
        | I::Member { set, .. }) = instruction
        else {
            return Err(internal("a step with a set"));
        };
        let program = self.program;
        let of = program.sets.get(set as usize);
        let of = of.ok_or_else(|| internal("a set"))?;
        let width = of.width as usize;
        let key = |row| RowKey {
            row,
            orders: Arc::clone(&of.orders),
        };
        let count = self.sets.get(set as usize).map_or(0, Seen::len);
        // The row it is about, if that is in registers.
        let row = match instruction {
            I::SetAdd { first, .. }
            | I::SetRemove { first, .. }
            | I::SetMove { first, .. }
            | I::Collect { first, .. }
            | I::SetSeek { first, .. }
            | I::Member { first, .. } => self.row(first, width)?,
            I::SetItem { last, .. } => self.row(last, width)?,
            _ => Kept::default(),
        };
        self.spend(search(&row, count))?;
        let own = self.sets.get_mut(set as usize);
        let own = own.ok_or_else(|| internal("a set"))?;
        match instruction {
            I::Forget { .. } => {
                let held = own.iter().map(|key| size(&key.row)).sum();
                own.clear();
                self.spend(count.saturating_mul(BYTES))?;
                self.holds(held, 0)
            }
            I::SetAdd { .. } => {
                let taken = size(&row);
                let old = own.replace(key(row)).map_or(0, |old| size(&old.row));
                self.holds(old, taken)
            }
            I::Collect { at, .. } => {
                let taken = size(&row);
                // Something is left for the rest of the statement.
                let held = self.memory.saturating_add(self.noted);
                if held.saturating_add(taken) > self.limits.memory / 2 {
                    self.at = at;
                    return Ok(());
                }
                let old = own.replace(key(row)).map_or(0, |old| size(&old.row));
                self.holds(old, taken)
            }
            I::SetSeek {
                first, keys, at, ..
            } => {
                let to = first.saturating_add(keys);
                let keys = keys as usize;
                let last = (Bound::Excluded(key(row.clone())), Bound::Unbounded);
                let next = own.range(last).next().filter(|next| {
                    let mut pairs = next.row.iter().zip(&row).zip(&*of.orders).take(keys);
                    pairs.all(|((one, two), order)| order.compare(one, two).is_eq())
                });
                match next.and_then(|next| next.row.get(keys)).cloned() {
                    Some(value) => self.give(to, value),
                    None => {
                        self.at = at;
                        Ok(())
                    }
                }
            }
            I::SetRemove { .. } => match own.take(&key(row)) {
                Some(old) => self.holds(size(&old.row), 0),
                None => Ok(()),
            },
            I::SetMove { from, .. } => {
                let from = self.sets.get_mut(from as usize);
                let found = from.ok_or_else(|| internal("a set"))?.take(&key(row));
                if let Some(found) = found
                    && let Some(own) = self.sets.get_mut(set as usize)
                {
                    own.insert(found);
                }
                Ok(())
            }
            I::SetNext { first, at, .. } => {
                if let Some(next) = own.pop_first() {
                    self.holds(size(&next.row), 0)?;
                    self.unpack(first, width, next.row)?;
                    self.at = at;
                }
                Ok(())
            }
            I::SetItem { last, to, at, .. } => {
                let after = (Bound::Excluded(key(row)), Bound::Unbounded);
                let value = own.range(after).next().and_then(|next| next.row.first());
                match value.cloned() {
                    Some(value) => {
                        self.give(last, value.clone())?;
                        self.give(to, value)
                    }
                    None => {
                        self.at = at;
                        Ok(())
                    }
                }
            }
            I::Member { to, .. } => {
                let null = |row: &[OwnedValue]| row.contains(&OwnedValue::Null);
                let truth = if own.is_empty() {
                    Some(false)
                } else if width == 1 {
                    // `NULL` is before all else.
                    let any = own.first().is_some_and(|first| null(&first.row));
                    if null(&row) {
                        None
                    } else if own.contains(&key(row)) {
                        Some(true)
                    } else {
                        (!any).then_some(false)
                    }
                } else if !null(&row) && own.contains(&key(row.clone())) {
                    Some(true)
                } else {
                    // Whether one would be the same but for `NULL`s.
                    let alike = |other: &RowKey| {
                        let mut values = row.iter().zip(&other.row).zip(of.orders.iter());
                        values.all(|((one, two), order)| {
                            *one == OwnedValue::Null
                                || *two == OwnedValue::Null
                                || order.compare(one, two).is_eq()
                        })
                    };
                    let alike = own.iter().any(alike);
                    self.spend(count.saturating_mul(BYTES))?;
                    (!alike).then_some(false)
                };
                self.give(to, truth.into())
            }
            _ => Err(internal("a step with a set")),
        }
    }

    /// The instructions about rows that are kept.
    fn store(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let (I::Drop { store }
        | I::Put { store, .. }
        | I::List { store, .. }
        | I::Json { store, .. }
        | I::Fetch { store, .. }
        | I::Mark { store, .. }
        | I::Unmark { store }
        | I::IfMarked { store, .. }) = instruction
        else {
            return Err(internal("a step with kept rows"));
        };
        let width = self.program.stores.get(store as usize);
        let width = *width.ok_or_else(|| internal("a store"))? as usize;
        // The row that was fetched last.
        let last = match instruction {
            I::Mark { place, .. } | I::IfMarked { place, .. } => {
                let last = usize::try_from(self.integer(place)?).ok();
                let last = last.and_then(|next| next.checked_sub(1));
                last.ok_or_else(|| internal("a row that was fetched"))?
            }
            _ => 0,
        };
        let row = match instruction {
            I::Put { first, .. } => self.row(first, width)?,
            I::List { listing, name, .. } => return self.list(listing, name, store),
            I::Json {
                json, path, deep, ..
            } => return self.json((json, path), deep, store),
            _ => Kept::default(),
        };
        let own = self.stores.get_mut(store as usize);
        let own = own.ok_or_else(|| internal("a store"))?;
        match instruction {
            I::Drop { .. } => {
                let old = std::mem::take(own);
                self.spend(old.rows.len().saturating_mul(BYTES))?;
                self.holds(old.held, 0)
            }
            I::Put { .. } => {
                let taken = size(&row);
                own.held = own.held.saturating_add(taken);
                own.rows.push(row);
                self.holds(0, taken)
            }
            I::Fetch {
                place, first, at, ..
            } => {
                let next = self.integer(place)?;
                let own = self.stores.get(store as usize);
                let row = own.zip(usize::try_from(next).ok());
                let Some(row) = row.and_then(|(own, next)| own.rows.get(next)).cloned() else {
                    self.at = at;
                    return Ok(());
                };
                self.give(place, OwnedValue::Integer(next.saturating_add(1)))?;
                let json: Vec<_> = (0..width)
                    .map(|place| is_json(&row, width, place))
                    .collect();
                for ((to, value), json) in (first..).zip(row).zip(json) {
                    self.give(to, value)?;
                    self.mark(to, json);
                }
                Ok(())
            }
            I::Mark { .. } => {
                if own.marks.insert(last) {
                    own.held = own.held.saturating_add(MARK);
                    self.holds(0, MARK)?;
                }
                Ok(())
            }
            I::Unmark { .. } => {
                let held = own.marks.len().saturating_mul(MARK);
                own.marks.clear();
                own.held = own.held.saturating_sub(held);
                self.spend(held)?;
                self.holds(held, 0)
            }
            I::IfMarked { at, .. } => {
                let marked = own.marks.contains(&last);
                self.jump_if(marked, at);
                Ok(())
            }
            _ => Err(internal("a step with kept rows")),
        }
    }

    fn list(&mut self, listing: u32, name: Option<Register>, store: u32) -> Result<()> {
        self.store(Instruction::Drop { store })?;
        let program = self.program;
        let listing = program.listings.get(listing as usize);
        let listing = listing.ok_or_else(|| internal("a listing"))?;
        let name = match name {
            None => None,
            Some(name) => match self.get(name)? {
                // As if it were not given.
                OwnedValue::Null if listing.lister().needs_name() => return Ok(()),
                OwnedValue::Null => None,
                value => Some(value.clone().into_bytes()),
            },
        };
        // No name in a schema is anything else.
        let Ok(name) = name.as_deref().map(std::str::from_utf8).transpose() else {
            return Ok(());
        };
        for row in listing.rows(name)? {
            self.add_row(store, row.clone().into())?;
        }
        Ok(())
    }

    /// Adds a row to a store.
    fn add_row(&mut self, store: u32, row: Kept) -> Result<()> {
        let taken = size(&row);
        self.spend(taken)?;
        let own = self.stores.get_mut(store as usize);
        let own = own.ok_or_else(|| internal("a store"))?;
        own.held = own.held.saturating_add(taken);
        own.rows.push(row);
        self.holds(0, taken)
    }

    fn json(
        &mut self,
        (json, path): (Register, Option<Register>),
        deep: bool,
        store: u32,
    ) -> Result<()> {
        self.store(Instruction::Drop { store })?;
        let path = match path {
            None => None,
            Some(path) => match self.get(path)?.clone() {
                OwnedValue::Null => return Ok(()),
                path => Some(path.into_bytes()),
            },
        };
        let path = path.as_deref().unwrap_or(b"$");
        let given = self.get(json)?.clone();
        if given == OwnedValue::Null {
            return Ok(());
        }
        // A blob can also be the text of JSON, as in SQLite.
        let blob = matches!(given, OwnedValue::Blob(_));
        let given = given.into_bytes();
        self.spend(given.len())?;
        let held = self.memory.saturating_add(self.noted);
        let left = self.limits.memory.saturating_sub(held);
        let wrong = |wrong| json::error(wrong, path);
        let known = if blob { Json::from_blob(&given) } else { None };
        let json = match known {
            Some(json) => json,
            None => Json::parse(&given, left).map_err(wrong)?,
        };
        let holds = json.size();
        self.holds(0, holds)?;
        json.each(path, deep, wrong, |mut row| {
            // The value of an array or object is JSON.
            if let [_, OwnedValue::Text(_), OwnedValue::Text(kind), ..] = &row[..]
                && matches!(&**kind, b"array" | b"object")
            {
                mark(&mut row, (0..Json::COLUMNS).map(|place| place == 1));
            }
            self.add_row(store, row.into())
        })?;
        self.holds(holds, 0)
    }

    /// The instructions about groups of rows.
    fn group(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let (I::Group { grouping, .. }
        | I::SameGroup { grouping, .. }
        | I::Step { grouping, .. }
        | I::UnlessKept { grouping, .. }
        | I::Keep { grouping, .. }
        | I::NextGroup { grouping, .. }) = instruction
        else {
            return Err(internal("a step with groups"));
        };
        let program = self.program;
        let longest = self.limits.length;
        let of = program.groupings.get(grouping as usize);
        let of = of.ok_or_else(|| internal("groups"))?;
        let place = self.groups.get_mut(grouping as usize);
        let mut own = std::mem::take(place.ok_or_else(|| internal("groups"))?);
        let before = own.held();
        match instruction {
            I::SameGroup { first, at, .. } => {
                let same = own.is_empty() || own.stays(self.values(first));
                self.jump_if(same, at);
            }
            I::Group { first, .. } if own.stays(self.values(first)) => {}
            I::Group { first, .. } => {
                let row = self.row(first, of.keys.len())?;
                own.enter(of, row, |bytes| self.spend(bytes))?;
            }
            I::Step {
                aggregate, first, ..
            } => {
                let aggregate = aggregate as usize;
                let slot = self.registers.get(first as usize);
                let slot = slot.filter(|_| {
                    of.aggregates
                        .get(aggregate)
                        .is_some_and(|of| of.arguments > 0)
                });
                if !slot.is_some_and(|slot| slot.json) {
                    let value = slot.map(|slot| &slot.value);
                    let bytes = value.map_or(0, OwnedValue::size);
                    if own.step_plain(of, aggregate, value, longest)? {
                        self.finish_group(grouping, own, before)?;
                        return self.spend(bytes);
                    }
                }
                let width = of.aggregates.get(aggregate).map_or(0, |of| of.width());
                let row = self.marked_row(first, width)?;
                if !own.step(of, aggregate, &row, longest, |bytes| self.spend(bytes))? {
                    return Err(internal("an aggregate"));
                }
            }
            I::UnlessKept { at, .. } => self.jump_if(!own.keeps(), at),
            // Groups are sorted first in SQLite, and what was sorted is no longer JSON.
            I::Keep { first, .. } if of.keys.is_empty() => {
                own.keep(self.marked_row(first, of.kept as usize)?.into());
            }
            I::Keep { first, .. } => own.keep(self.row(first, of.kept as usize)?),
            I::NextGroup { first, at, .. } => {
                if let Some(row) = own.next(of, longest, |bytes| self.spend(bytes))? {
                    let width = of.aggregates.len().saturating_add(of.kept as usize);
                    self.unpack(first, width, row.into())?;
                    self.at = at;
                }
            }
            _ => return Err(internal("a step with groups")),
        }
        self.finish_group(grouping, own, before)
    }

    /// Puts groups back that were taken out, and held so much before.
    fn finish_group(&mut self, grouping: u32, own: Groups, before: usize) -> Result<()> {
        let after = own.held();
        if let Some(place) = self.groups.get_mut(grouping as usize) {
            *place = own;
        }
        self.holds(before, after)
    }

    /// The instructions about windows.
    fn window(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        let (I::ForgetWindows { windowing }
        | I::WindowAdd { windowing, .. }
        | I::WindowEnd { windowing }
        | I::WindowNext { windowing, .. }) = instruction
        else {
            return Err(internal("a step with windows"));
        };
        let program = self.program;
        let longest = self.limits.length;
        let of = program.windowings.get(windowing as usize);
        let of = of.ok_or_else(|| internal("windows"))?;
        let width = of.width as usize;
        let place = self.windows.get_mut(windowing as usize);
        let mut own = std::mem::take(place.ok_or_else(|| internal("windows"))?);
        let before = own.held();
        match instruction {
            I::ForgetWindows { .. } => own = Windows::default(),
            I::WindowAdd { first, .. } => {
                let row = self.marked_row(first, width)?;
                own.add(of, row.into(), &mut |bytes| self.spend(bytes))?;
            }
            I::WindowEnd { .. } => {
                let most = self.limits.memory.saturating_sub(self.noted);
                let others = self.memory.saturating_sub(before);
                own.finish(of, longest, &mut |bytes| self.spend(bytes), &mut |held| {
                    if others.saturating_add(held) > most {
                        return Err(ErrorKind::Limit("memory").into());
                    }
                    Ok(())
                })?;
            }
            I::WindowNext { first, at, .. } => {
                if let Some(row) = own.next(of, longest, &mut |bytes| self.spend(bytes))? {
                    self.unpack(first, width, row)?;
                    self.at = at;
                }
            }
            _ => return Err(internal("a step with windows")),
        }
        let after = own.held();
        if let Some(place) = self.windows.get_mut(windowing as usize) {
            *place = own;
        }
        self.holds(before, after)
    }

    /// Counts the entries of a tree by its pages.
    fn count_rows(&mut self, cursor: u32, to: Register) -> Result<()> {
        self.go(cursor, |cursor| cursor.first())?;
        let mut count = 0_u64;
        loop {
            let more = self.on(cursor, |cursor| cursor.pass_page())?;
            if more == 0 {
                let count = i64::try_from(count).unwrap_or(i64::MAX);
                return self.give(to, OwnedValue::Integer(count));
            }
            count = count.saturating_add(more);
            self.spend(usize::try_from(more).unwrap_or(usize::MAX))?;
        }
    }

    /// The values from a register on.
    fn values(&self, first: Register) -> impl Iterator<Item = &OwnedValue> {
        let slots = self.registers.get(first as usize..).unwrap_or_default();
        slots.iter().map(|slot| &slot.value)
    }

    fn integer(&self, register: Register) -> Result<i64> {
        match self.get(register)? {
            OwnedValue::Integer(number) => Ok(*number),
            _ => Err(internal("a number")),
        }
    }

    /// Moves to the first entry that is not before a key, or `after` those with it.
    /// Returns whether it starts with the key.
    fn seek(&mut self, cursor: u32, key: u32, after: bool) -> Result<bool> {
        let key = key_parts(self.program, &self.registers, key)?;
        let scan = self.scans.get_mut(cursor as usize).and_then(Option::as_mut);
        let scan = scan.ok_or_else(|| internal("a cursor that is not open"))?;
        scan.loaded = false;
        scan.null = false;
        scan.later = None;
        scan.on(self.base.source(), |cursor| {
            if after {
                cursor.seek_after(&key)?;
                Ok(false)
            } else {
                cursor.seek_key(&key)
            }
        })
    }

    /// Sorts registers as a part of a key is, `NULL`s and what repeats at the end.
    fn gather(&mut self, first: Register, count: u32, order: KeyOrder) -> Result<()> {
        let end = first.saturating_add(count) as usize;
        let place = self.registers.get_mut(first as usize..end);
        let place = place.ok_or_else(|| internal("values to sort"))?;
        let mut slots: Vec<_> = place.iter_mut().map(std::mem::take).collect();
        let made = |slots: &[Slot]| slots.iter().map(|slot| slot.made).sum::<usize>();
        let before = made(&slots);
        slots.retain(|slot| slot.value != OwnedValue::Null);
        let compare = |one: &Slot, two: &Slot| {
            let (one, two) = (one.value.borrowed(), two.value.borrowed());
            let ordering = one.compare(&two, order.collation);
            if order.descending {
                ordering.reverse()
            } else {
                ordering
            }
        };
        slots.sort_by(compare);
        slots.dedup_by(|one, two| compare(one, two).is_eq());
        let bytes = slots.iter().map(|slot| slot.value.size()).sum::<usize>();
        let after = made(&slots);
        for (to, slot) in place.iter_mut().zip(slots) {
            *to = slot;
        }
        self.memory = self.memory.saturating_sub(before).saturating_add(after);
        // Each is compared about so often.
        let rounds = (count.max(2).ilog2() as usize).saturating_add(1);
        let bytes = bytes.saturating_add((count as usize).saturating_mul(BYTES));
        self.spend(bytes.saturating_mul(rounds))
    }

    /// Takes one from a number above 0. Returns what is left.
    fn count_down(&mut self, register: Register) -> Result<Option<i64>> {
        match self.get(register)? {
            OwnedValue::Integer(number) if *number > 0 => {
                let left = number.saturating_sub(1);
                self.give(register, OwnedValue::Integer(left))?;
                Ok(Some(left))
            }
            _ => Ok(None),
        }
    }

    /// Notes how to get to a row, for when it is needed.
    fn postpone(&mut self, cursor: u32, way: Instruction) -> Result<()> {
        let scan = self.scan(cursor)?;
        scan.loaded = false;
        scan.null = false;
        scan.later = Some(way);
        Ok(())
    }

    /// Goes to the row that a cursor is to be on, if it did not yet.
    fn arrive(&mut self, cursor: u32) -> Result<()> {
        use Instruction as I;
        let later = false;
        match self.scan(cursor)?.later.take() {
            Some(I::FindRow { cursor, value, .. }) => self.look_up(I::FindRow {
                cursor,
                value,
                later,
            }),
            Some(I::Find { cursor, key, .. }) => self.look_up(I::Find { cursor, key, later }),
            _ => Ok(()),
        }
    }

    /// Reads the record of the current row, once.
    fn load(&mut self, cursor: u32) -> Result<()> {
        let most = self.limits.length;
        if self.scan(cursor)?.loaded {
            return Ok(());
        }
        let scan = self.scans.get_mut(cursor as usize).and_then(Option::as_mut);
        let scan = scan.ok_or_else(|| internal("a cursor that is not open"))?;
        let mut record = std::mem::take(&mut scan.record);
        let size = scan.on(self.base.source(), |cursor| {
            cursor.read_record(&mut record, most)
        })?;
        let size = size.ok_or_else(|| internal("no row"))? as usize;
        if size > most {
            return Err(ErrorKind::Limit("the bytes of a row").into());
        }
        scan.record = record;
        let started = scan.places.start(&scan.record);
        started.map_err(|error| Error::from(ErrorKind::Record(error)))?;
        scan.loaded = true;
        self.spend(size)
    }

    /// Whether a value counts as true.
    fn truth(&mut self, register: Register) -> Result<Option<bool>> {
        let value = self.get(register)?;
        let (truth, size) = (value.truth(), value.size());
        self.spend(size)?;
        Ok(truth)
    }

    fn calculate(&mut self, instruction: Instruction) -> Result<()> {
        use Instruction as I;
        match instruction {
            I::Calculate {
                operator: Binary::Concat,
                left,
                right,
                to,
            } => {
                let value = joined(self.get(left)?, self.get(right)?, self.limits.length);
                let value = value.ok_or(ErrorKind::Limit("the bytes of a value"))?;
                self.set(to, value)
            }
            I::Calculate {
                operator,
                left,
                right,
                to,
            } => {
                let (left, right) = (self.get(left)?, self.get(right)?);
                let size = left.size().saturating_add(right.size());
                let value = arithmetic(operator, left, right);
                self.spend(size)?;
                self.give(to, value)
            }
            I::Compare {
                operator,
                how,
                left,
                right,
                to,
            } => {
                let (left, right) = (self.get(left)?, self.get(right)?);
                let size = left.size().min(right.size());
                let nulls = *left == OwnedValue::Null || *right == OwnedValue::Null;
                let exact = matches!(operator, Binary::Is | Binary::IsNot);
                let truth = if nulls && !exact {
                    None
                } else {
                    let order = left.compared(right, how);
                    Some(match operator {
                        Binary::Equal | Binary::Is => order.is_eq(),
                        Binary::NotEqual | Binary::IsNot => order.is_ne(),
                        Binary::Less => order.is_lt(),
                        Binary::LessEqual => order.is_le(),
                        Binary::Greater => order.is_gt(),
                        _ => order.is_ge(),
                    })
                };
                self.spend(size)?;
                self.give(to, truth.into())
            }
            I::Logic {
                and,
                left,
                right,
                to,
            } => {
                let (left, right) = (self.truth(left)?, self.truth(right)?);
                let decides = Some(!and);
                let truth = if left == decides || right == decides {
                    decides
                } else {
                    left.and(right)
                };
                self.give(to, truth.into())
            }
            I::Not { value, to } => {
                let truth = self.truth(value)?.map(|truth| !truth);
                self.give(to, truth.into())
            }
            I::BitNot { value, to } => {
                let value = self.get(value)?;
                let (size, value) = (value.size(), value.inverted());
                self.spend(size)?;
                self.give(to, value)
            }
            I::Minus { value, to } => {
                let value = self.get(value)?;
                let (size, value) = (value.size(), value.negated());
                self.spend(size)?;
                self.give(to, value)
            }
            I::IsNull { value, negated, to } => {
                let null = *self.get(value)? == OwnedValue::Null;
                self.give(to, Some(null != negated).into())
            }
            I::IsTruth {
                value,
                truth,
                negated,
                to,
            } => {
                let is = self.truth(value)? == Some(truth);
                self.give(to, Some(is != negated).into())
            }
            I::Cast { value, affinity } => self.change(value, |value| value.cast(affinity)),
            I::Adapt { value, affinity } => self.change(value, |value| value.adapted(affinity)),
            I::Convert { value, affinity } => self.change(value, |value| value.converted(affinity)),
            I::Plain { value } => {
                self.mark(value, false);
                Ok(())
            }
            I::Widen { value } => self.change(value, OwnedValue::into_real),
            I::Call {
                function,
                first,
                count,
                collation,
                fixed,
                to,
            } => {
                let end = first.saturating_add(count);
                let arguments = self.registers.get(first as usize..end as usize);
                let arguments = arguments.ok_or_else(|| internal("arguments"))?;
                if function.is_json() {
                    let given = arguments.iter().map(|slot| json::Given {
                        value: slot.value.clone(),
                        json: slot.json,
                    });
                    let given: Vec<_> = given.collect();
                    let held = self.memory.saturating_add(self.noted);
                    let mut work = json::Work {
                        most: self.limits.length,
                        memory: self.limits.memory.saturating_sub(held),
                        tick: &mut |bytes| self.spend(bytes),
                    };
                    let made = json::call(function, &given, &mut work)?;
                    self.set(to, made.value)?;
                    self.mark(to, made.json);
                    return Ok(());
                }
                // They give one of their arguments, which stays what it is: of equal ones
                // the first, or for `min()` the last.
                let json: Vec<_> = if matches!(function, Builtin::Max | Builtin::Min)
                    && arguments.iter().any(|slot| slot.json)
                {
                    let own = arguments.iter().map(|slot| (slot.value.clone(), slot.json));
                    own.collect()
                } else {
                    Vec::new()
                };
                let mut arguments: Vec<_> =
                    arguments.iter().map(|slot| slot.value.clone()).collect();
                match (function, &mut arguments[..]) {
                    (Builtin::Like, [pattern, text]) => {
                        self.matching(pattern, text, Wildcards::LIKE, to)
                    }
                    (Builtin::Glob, [pattern, text]) => {
                        self.matching(pattern, text, Wildcards::GLOB, to)
                    }
                    (Builtin::Like, [pattern, text, escape]) => {
                        self.pattern_fits(pattern)?;
                        if *escape == OwnedValue::Null {
                            return self.give(to, OwnedValue::Null);
                        }
                        let escape = single(&std::mem::take(escape).into_bytes());
                        let why = "ESCAPE expression must be a single character";
                        let escape = escape.ok_or_else(|| invalid(why))?;
                        self.matching(pattern, text, Wildcards::escaped(escape), to)
                    }
                    _ => {
                        let value = self.called(function, &arguments, collation, fixed)?;
                        let mut same = json.iter().filter(|(own, _)| *own == value);
                        let own = if function == Builtin::Min {
                            same.next_back()
                        } else {
                            same.next()
                        };
                        let json = own.is_some_and(|(_, json)| *json);
                        self.set(to, value)?;
                        self.mark(to, json);
                        Ok(())
                    }
                }
            }
            _ => Err(internal("a calculation")),
        }
    }

    /// The result of a function.
    fn called(
        &mut self,
        function: Builtin,
        arguments: &[OwnedValue],
        collation: Collation,
        fixed: Fixed,
    ) -> Result<OwnedValue> {
        let number = |count: u64| OwnedValue::Integer(i64::try_from(count).unwrap_or(i64::MAX));
        let size = arguments.iter().map(OwnedValue::size).sum();
        self.spend(size)?;
        let most = self.limits.length;
        match function {
            Builtin::Changes => Ok(number(self.before.unwrap_or(self.session.changes))),
            Builtin::TotalChanges => {
                let all = self.session.total_changes.saturating_add(self.more);
                Ok(number(all))
            }
            Builtin::LastRowid => {
                let own = self.inserted.unwrap_or(self.session.last_insert_rowid);
                Ok(OwnedValue::Integer(own))
            }
            Builtin::Random => {
                let mut bytes = [0; 8];
                self.random(&mut bytes)?;
                Ok(scalar::random(bytes))
            }
            Builtin::RandomBlob => {
                let size = arguments.first().ok_or_else(|| internal("arguments"))?;
                let size = scalar::random_size(size, most)?;
                self.spend(size)?;
                let mut bytes = vec![0; size];
                self.random(&mut bytes)?;
                Ok(OwnedValue::Blob(bytes.into()))
            }
            Builtin::Date
            | Builtin::Time
            | Builtin::DateTime
            | Builtin::JulianDay
            | Builtin::UnixEpoch
            | Builtin::Strftime
            | Builtin::TimeDiff => {
                let mut clock = Clock {
                    host: self.session.host,
                    now: &mut self.now,
                    name: function.time_name(),
                    fixed,
                };
                time::call(function, arguments, most, &mut clock)
            }
            _ => scalar::call(function, arguments, collation, most, &mut |bytes| {
                self.spend(bytes)
            }),
        }
    }

    fn random(&self, bytes: &mut [u8]) -> Result<()> {
        if self.session.host.is_some_and(|host| host.random(bytes)) {
            return Ok(());
        }
        let why = "random(): the program gives SQLDB no randomness";
        Err(ErrorKind::Unsupported(why.into()).into())
    }

    fn pattern_fits(&self, pattern: &mut OwnedValue) -> Result<()> {
        if *pattern != OwnedValue::Null {
            *pattern = OwnedValue::Text(std::mem::take(pattern).into_bytes());
        }
        if pattern.size() > self.limits.pattern {
            return Err(ErrorKind::Limit("the bytes of a pattern").into());
        }
        Ok(())
    }

    fn matching(
        &mut self,
        pattern: &mut OwnedValue,
        text: &mut OwnedValue,
        wildcards: Wildcards,
        to: Register,
    ) -> Result<()> {
        self.pattern_fits(pattern)?;
        if *pattern == OwnedValue::Null || *text == OwnedValue::Null {
            return self.give(to, OwnedValue::Null);
        }
        let pattern = std::mem::take(pattern).into_bytes();
        let text = std::mem::take(text).into_bytes();
        self.spend(text.len())?;
        // A character is less than an instruction.
        let mut characters = 0_u32;
        let fits = matches(&pattern, &text, wildcards, || {
            characters = characters.wrapping_add(1);
            if characters.is_multiple_of(16) {
                self.spend(0)
            } else {
                Ok(())
            }
        })?;
        self.give(to, Some(fits).into())
    }
}
