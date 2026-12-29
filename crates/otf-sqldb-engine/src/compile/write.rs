//! `INSERT`, `UPDATE` and `DELETE`.
//!
//! `UPDATE` and `DELETE` first find all their rows and note where these are, and only
//! then change them, so they never meet a row they changed. What a query in the
//! statement reads is read before anything changes too, if it is of a table that does.
//!
//! Each trigger is a program of its own, which is called with the old and the new row,
//! and so is what a foreign key does to the rows that refer to one. They can call each
//! other and themselves: the machine keeps those that wait, so that is no recursion
//! here or there. A key that finds no parent is noted, and looked at again when the
//! statement or the transaction ends, as it may have one by then.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use otf_sqldb_format::PageNumber;
use otf_sqldb_syntax::{Action, Binary, Conflict, TriggerTime};

use super::{
    Compiler, Env, Inspection, Label, Output, Routine, RowsOf, Stored, Use, count, default,
    internal, key_order, layout,
};
use crate::affinity::Affinity;
use crate::error::{Constraint, ConstraintKind, Result, Undoes};
use crate::program::{
    CursorId, Instruction as I, KeyOrder, Later, Part, Register, SetOf, Shape, ShapeColumn,
};
use crate::resolve::replaces;
use crate::resolved::{
    ExprId, Field, FiredId, Item, Join, Link, QueryId, Resolved, Returning, Select, Set, SourceId,
    SourceKind, Step, TableExprs, Unique, Upsert, WriteId, WriteKind, collation, unknown_collation,
};
use crate::sort::SortOrder;
use crate::table::{Table, folded, same_name};
use crate::value::{OwnedValue, PLAIN};

/// Queries that a statement needs but nobody wrote.
#[derive(Default)]
pub(super) struct Scans {
    /// For each statement that writes, finds the rows it updates or deletes.
    rows: Vec<Select>,
    /// For each foreign key, finds the rows that refer to one.
    children: Vec<Select>,
    /// The tables that count their row numbers.
    counting: Vec<Box<str>>,
    /// The programs that are called, with their numbers.
    called: RefCell<Numbers<Called>>,
    /// The names of the triggers among them. One can have several programs.
    triggers: RefCell<Numbers<Box<str>>>,
}

/// What a program that is called does.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Called {
    Trigger(FiredId),
    /// What the foreign key with this number does when a parent's row goes, or else
    /// its key changes.
    Key(usize, bool),
}

fn over(source: SourceId, on: Vec<ExprId>) -> Join {
    Join {
        left: false,
        right: false,
        cross: false,
        item: Item::Source(source),
        on,
    }
}

impl Scans {
    /// Finds the rows of the one table that is defined.
    pub(super) fn of_table(resolved: &Resolved) -> Self {
        let mut rows = Select::default();
        rows.from.extend(
            resolved
                .tables()
                .iter()
                .map(|table| over(table.row, Vec::new())),
        );
        Self {
            rows: vec![rows],
            ..Self::default()
        }
    }

    /// Goes through the rows that have a foreign key.
    pub(super) fn of_children(resolved: &Resolved) -> Self {
        let children = resolved.links.iter().map(|link| Select {
            from: vec![over(link.children, Vec::new())],
            ..Select::default()
        });
        Self {
            children: children.collect(),
            ..Self::default()
        }
    }

    pub(super) fn new(resolved: &Resolved) -> Self {
        let mut counting: Vec<Box<str>> = Vec::new();
        let rows = resolved.writes().iter().map(|write| {
            let mut rows = Select::default();
            rows.from.push(over(write.target, Vec::new()));
            match &write.kind {
                WriteKind::Insert { .. } => {
                    if let SourceKind::Table(table) = &resolved.source(write.target).kind
                        && table.autoincrement
                        && !counting.contains(&table.name)
                    {
                        counting.push(table.name.clone());
                    }
                }
                WriteKind::Update { from, filter, .. } => {
                    rows.from.extend(from.iter().cloned());
                    rows.filter = *filter;
                }
                WriteKind::Delete { filter } => rows.filter = *filter,
            }
            rows
        });
        let rows = rows.collect();
        let children = resolved.links.iter().map(|link| Select {
            from: vec![over(link.children, link.same.clone())],
            ..Select::default()
        });
        Self {
            rows,
            children: children.collect(),
            counting,
            ..Self::default()
        }
    }

    /// A program that is called, by its number.
    pub(super) fn program(&self, number: usize) -> Option<Called> {
        self.called.borrow().all.get(number).copied()
    }

    /// How many triggers there are.
    pub(super) fn triggers(&self) -> u32 {
        u32::try_from(self.triggers.borrow().all.len()).unwrap_or(u32::MAX)
    }
}

/// Things that get a number when they are first asked for.
struct Numbers<T> {
    all: Vec<T>,
    known: BTreeMap<T, u32>,
}

impl<T> Default for Numbers<T> {
    fn default() -> Self {
        Self {
            all: Vec::new(),
            known: BTreeMap::new(),
        }
    }
}

impl<T: Clone + Ord> Numbers<T> {
    fn number(&mut self, own: T) -> Result<u32> {
        if let Some(number) = self.known.get(&own) {
            return Ok(*number);
        }
        let number = count(self.all.len())?;
        self.all.push(own.clone());
        self.known.insert(own, number);
        Ok(number)
    }
}

/// A table whose rows are written.
#[derive(Clone)]
struct Target<'a> {
    table: &'a Table,
    own: &'a TableExprs,
    root: PageNumber,
    /// The place of each column in a record.
    places: Vec<Option<u32>>,
    /// Without row numbers, the place among the indexes of the key that the rows are
    /// found by, and its columns.
    key: Option<(usize, Vec<usize>)>,
    /// The generated columns with what each is made of, in an order in which each comes
    /// after those that it needs.
    generated: Vec<(usize, ExprId, BTreeSet<usize>)>,
}

impl Target<'_> {
    /// How many values say where a row is.
    fn width(&self) -> usize {
        self.key.as_ref().map_or(1, |(_, columns)| columns.len())
    }

    /// All indexes with a tree of their own.
    fn indexes(&self) -> Vec<usize> {
        let own = self.key.as_ref().map(|(place, _)| *place);
        (0..self.table.indexes.len())
            .filter(|place| Some(*place) != own)
            .collect()
    }
}

/// A row that is to be written, in registers.
#[derive(Clone, Copy)]
struct New {
    /// Unless the table has no numbers.
    rowid: Option<Register>,
    first: Register,
    env: usize,
}

/// An entry of an index, in registers.
struct Entry {
    index: usize,
    /// Says whether there is one, in a partial index.
    there: Option<Register>,
    /// All of it.
    key: u32,
    /// What no two entries may share, if it is unique.
    unique: u32,
    record: u32,
}

/// How rows that a statement gives are written.
#[derive(Clone, Copy)]
struct How<'a> {
    /// What `OR` says.
    conflict: Option<Conflict>,
    /// The triggers it sets off, and those that rows it replaces do.
    fired: &'a [FiredId],
    replaced: &'a [FiredId],
    /// What `ON CONFLICT …` says instead.
    upserts: Option<Upserts<'a>>,
    /// Where to go on with the next row.
    next: Label,
}

/// The `ON CONFLICT …` of an insert.
#[derive(Clone, Copy)]
struct Upserts<'a> {
    all: &'a [Upsert],
    /// The table, as the updates name it, and the row that is not inserted.
    table: SourceId,
    excluded: SourceId,
}

impl<'a> Upserts<'a> {
    /// The first that is about a constraint.
    fn of(&self, unique: Unique) -> Option<&'a Upsert> {
        let mut all = self.all.iter();
        all.find(|own| own.on.is_none_or(|on| on == unique))
    }

    /// Puts the constraints that are named first, in their order.
    fn sort(&self, order: &mut Vec<Unique>) {
        let mut named = Vec::new();
        for on in self.all.iter().map_while(|own| own.on) {
            if order.contains(&on) && !named.contains(&on) {
                named.push(on);
            }
        }
        order.retain(|own| !named.contains(own));
        named.append(order);
        *order = named;
    }
}

/// The routine that removes a row of a table: where it starts, where it expects the
/// place of the row, and where it says whether there was one.
#[derive(Clone, Copy)]
pub(super) struct Remover {
    label: Label,
    row: Register,
    found: Register,
}

/// The routine that looks for rows that refer to a key: where it starts, where it
/// expects a row of the parent, and where it says whether there are any.
#[derive(Clone, Copy)]
pub(super) struct Children {
    label: Label,
    row: Register,
    there: Register,
}

fn undoes(conflict: Conflict) -> Undoes {
    match conflict {
        Conflict::Rollback => Undoes::Transaction,
        Conflict::Fail => Undoes::Nothing,
        _ => Undoes::Statement,
    }
}

/// What a foreign key does when the parent's row goes, or else its key changes.
fn action(link: &Link, deletes: bool) -> Action {
    let key = link.child.foreign_keys.get(link.key);
    key.map_or(Action::NoAction, |key| {
        if deletes {
            key.on_delete
        } else {
            key.on_update
        }
    })
}

fn acts(link: &Link, deletes: bool) -> bool {
    let can = if deletes { link.deletes } else { link.updates };
    can && !matches!(action(link, deletes), Action::NoAction | Action::Restrict)
}

/// Whether it can leave a row whose parent is missing.
fn can_break(link: &Link) -> bool {
    let by = |deletes: bool, can: bool| {
        can && (action(link, deletes) == Action::NoAction || can_fail(link, deletes))
    };
    link.checked || by(true, link.deletes) || by(false, link.updates)
}

/// Whether a trigger can keep it from doing what it should.
fn can_fail(link: &Link, deletes: bool) -> bool {
    let fired = if deletes {
        &link.on_delete
    } else {
        &link.on_update
    };
    acts(link, deletes) && !fired.is_empty()
}

/// Whether the columns of a foreign key take values as those of the parent do.
fn alike(link: &Link) -> bool {
    link.columns.iter().all(|(from, to)| {
        let from = link.child.columns.get(*from);
        let to = link.parent.columns.get(*to);
        from.map(|own| own.affinity) == to.map(|own| own.affinity)
    })
}

impl<'a> Compiler<'a> {
    /// The statement itself.
    pub(super) fn statement(&mut self, id: WriteId) -> Result<()> {
        let resolved = self.resolved;
        self.links()?;
        self.program.sequences = count(self.scans.counting.len())?;
        self.sequences(|root, table, sequence| I::SequenceRead {
            root,
            table,
            sequence,
        })?;
        if let Some(Returning { row, columns, .. }) = &resolved.write(id).returning {
            let store = count(self.program.stores.len())?;
            self.program.stores.push(count(columns.len())?);
            self.program.first = self.take(columns.len())?;
            self.returning = Some((*row, columns, store));
        }
        self.write(id)?;
        self.sequences(|root, table, sequence| I::SequenceWrite {
            root,
            table,
            sequence,
        })?;
        self.check_keys()?;
        let Some((_, _, store)) = self.returning else {
            return Ok(());
        };
        let top = self.loop_over(store, self.program.first)?;
        self.emit(I::Row)?;
        self.over(top)
    }

    /// Notes the foreign keys that the statement looks after.
    pub(super) fn links(&mut self) -> Result<()> {
        for (place, link) in self.resolved.links.iter().enumerate() {
            let width = link.columns.len();
            let order = SortOrder::plain(otf_sqldb_format::Collation::Binary);
            self.program.links.push(SetOf {
                orders: vec![order; width].into(),
                width: count(width)?,
            });
            if can_break(link) && link.deferred {
                self.program.later.push(Later {
                    link: count(place)?,
                    child: link.child.name.clone(),
                    key: link.key,
                    parent: Arc::clone(&link.parent),
                });
            }
        }
        Ok(())
    }

    /// Does something for each table that counts its row numbers, the last first, as
    /// SQLite does.
    fn sequences(&mut self, does: impl Fn(PageNumber, u32, u32) -> I) -> Result<()> {
        let scans = self.scans;
        let Some(root) = self.resolved.sequence else {
            return Ok(());
        };
        for (sequence, table) in scans.counting.iter().enumerate().rev() {
            let name = self.constant(OwnedValue::text(table))?;
            self.emit(does(root, name, count(sequence)?))?;
        }
        Ok(())
    }

    /// A program that is called.
    pub(super) fn program_of(&mut self, own: Called) -> Result<()> {
        self.program.writes = true;
        match own {
            Called::Trigger(id) => self.trigger(id),
            Called::Key(link, deletes) => self.act(link, deletes),
        }
    }

    /// The program of a trigger. It gets the old row and the new one, as far as there
    /// are any, each with its number first.
    fn trigger(&mut self, id: FiredId) -> Result<()> {
        let resolved = self.resolved;
        let fired = resolved.triggers().get(id.0 as usize);
        let fired = fired.ok_or_else(|| internal("a trigger"))?;
        let name = folded(&fired.trigger.name);
        self.program.trigger = Some(self.scans.triggers.borrow_mut().number(name)?);
        let mut env = Env::default();
        for source in fired.old.iter().chain(&fired.new) {
            let SourceKind::Fired(of) = &resolved.source(*source).kind else {
                return Err(internal("the row of a trigger"));
            };
            let rowid = self.take(self.columns_of(*of)?.saturating_add(1))?;
            let list = count(self.program.lists.len())?;
            self.program.lists.push(Vec::new());
            let first = rowid.saturating_add(1);
            env.stored
                .insert(*source, RowsOf::Registers { first, list });
            env.columns.insert((*source, None), rowid);
        }
        self.program.arguments = self.next;
        // Nothing is further out than the rows.
        self.envs = vec![env];
        let mut queries = resolved
            .within(fired.when.into_iter().collect(), Vec::new())
            .queries;
        for step in &fired.steps {
            queries.extend(match step {
                Step::Query(query) => resolved.within(Vec::new(), vec![*query]).queries,
                Step::Write(write) => resolved.within_write(*write, true).queries,
            });
        }
        self.keep_results(queries)?;
        let end = self.label()?;
        if let Some(when) = fired.when {
            let value = self.take(1)?;
            self.value(when, value)?;
            self.emit(I::JumpUnless { value, at: end })?;
        }
        for step in &fired.steps {
            match step {
                Step::Query(query) => self.step_query(*query)?,
                Step::Write(write) => {
                    self.write(*write)?;
                    self.emit(I::Counted)?;
                }
            }
        }
        self.here(end)
    }

    fn step_query(&mut self, query: QueryId) -> Result<()> {
        self.query(query, super::Sink::Nowhere)
    }

    /// `RAISE`
    pub(super) fn raise(
        &mut self,
        conflict: Conflict,
        message: Option<ExprId>,
        to: Register,
    ) -> Result<()> {
        let Some(message) = message.filter(|_| conflict != Conflict::Ignore) else {
            return self.emit(I::Leave);
        };
        let mut steps = vec![super::Work::Value {
            expr: message,
            row: None,
            to,
        }];
        if conflict == Conflict::Fail
            && let Some(at) = self.checks()?
        {
            steps.push(super::Work::Emit(I::Enter { at }));
        }
        steps.push(super::Work::Emit(I::Raise {
            message: to,
            undoes: undoes(conflict),
        }));
        self.plan(steps);
        Ok(())
    }

    /// Runs the triggers of a kind, with the rows they are about.
    fn fire(
        &mut self,
        width: usize,
        fired: &[FiredId],
        time: TriggerTime,
        rows: [Option<New>; 2],
        leave: Label,
    ) -> Result<()> {
        let mut given = None;
        for id in fired {
            if !self.fires(&[*id], time)? {
                continue;
            }
            let first = match given {
                Some(first) => first,
                None => {
                    let there = rows.iter().flatten().count();
                    let first = self.take(width.saturating_add(1).saturating_mul(there))?;
                    let mut to = first;
                    for row in rows.into_iter().flatten() {
                        match row.rowid {
                            Some(from) => self.emit(I::Copy { from, to })?,
                            None => {
                                let constant = self.constant(OwnedValue::Null)?;
                                self.emit(I::Constant { constant, to })?;
                            }
                        }
                        to = to.saturating_add(1);
                        self.copy_row(row.first, to, width)?;
                        to = to.saturating_add(count(width)?);
                    }
                    *given.insert(first)
                }
            };
            self.run_program(Called::Trigger(*id), first, leave)?;
        }
        Ok(())
    }

    fn run_program(&mut self, own: Called, first: Register, at: Label) -> Result<()> {
        let program = self.scans.called.borrow_mut().number(own)?;
        self.emit(I::Run { program, first, at })
    }

    /// `INSERT`, `UPDATE` or `DELETE`, in the statement or a trigger.
    fn write(&mut self, id: WriteId) -> Result<()> {
        let resolved = self.resolved;
        let write = resolved.write(id);
        self.program.writes = true;
        let SourceKind::Table(table) = &resolved.source(write.target).kind else {
            return self.write_view(id, write);
        };
        let target = self.target(table)?;
        let scans = self.scans;
        let select = scans.rows.get(id.0 as usize);
        let select = select.ok_or_else(|| internal("a statement that writes"))?;
        let how = |next| How {
            conflict: write.conflict,
            fired: &write.triggers,
            replaced: &write.replaced,
            upserts: None,
            next,
        };
        match &write.kind {
            WriteKind::Insert {
                fields,
                rows,
                row,
                upserts,
            } => {
                // What sets off triggers must not be read while they run.
                let kept = !write.triggers.is_empty()
                    || upserts.iter().any(|own| !own.triggers.is_empty())
                    || !write.replaced.is_empty()
                    || self.reads_what_it_writes(id, table);
                let next = self.label()?;
                let how = How {
                    upserts: (!upserts.is_empty()).then_some(Upserts {
                        all: upserts,
                        table: write.target,
                        excluded: *row,
                    }),
                    ..how(next)
                };
                self.insert(&target, fields, rows.map(|rows| (rows, kept)), how)
            }
            WriteKind::Update { set, from, .. } => {
                let before = !from.is_empty() || self.reads_what_it_writes(id, table);
                let widths: Vec<_> = set.iter().map(|set| resolved.width(set.value)).collect();
                let values = if before { widths.iter().sum() } else { 0 };
                let own = (write.target, select);
                let (row, top) = self.find_rows(&target, own, values, |own, mut to| {
                    if before {
                        for (set, width) in set.iter().zip(&widths) {
                            own.value(set.value, to)?;
                            to = to.saturating_add(count(*width)?);
                        }
                    }
                    Ok(())
                })?;
                let (_, env) = self.opened(&target, &[write.target], row, top)?;
                let first = if before {
                    row.saturating_add(count(target.width())?)
                } else {
                    self.take(widths.iter().sum())?
                };
                let mut given = Vec::new();
                let mut to = first;
                for (set, width) in set.iter().zip(&widths) {
                    if !before {
                        self.in_env(env, |own| own.value(set.value, to))?;
                    }
                    for (field, from) in set.fields.iter().zip(to..) {
                        given.extend(field.map(|field| (field, from)));
                    }
                    to = to.saturating_add(count(*width)?);
                }
                self.update(&target, env, row, &given, how(top))?;
                self.over(top)
            }
            WriteKind::Delete { filter } => {
                let all =
                    filter.is_none() && write.returning.is_none() && write.triggers.is_empty();
                let referred = |link: &Link| link.deletes && link.parent.name == table.name;
                if all && !resolved.links.iter().any(referred) {
                    for index in target.indexes() {
                        let root = target.table.indexes.get(index).and_then(|index| index.root);
                        let root = root.ok_or_else(|| internal("an index that is not stored"))?;
                        self.emit(I::Empty {
                            root,
                            counted: false,
                        })?;
                    }
                    return self.emit(I::Empty {
                        root: target.root,
                        counted: true,
                    });
                }
                let own = (write.target, select);
                let (row, top) = self.find_rows(&target, own, 0, |_, _| Ok(()))?;
                self.delete(&target, row, how(top))?;
                self.over(top)
            }
        }
    }

    /// Deletes the row at a place, and all that comes with that. Goes on with the next
    /// if it is not there, or a trigger lets it stay.
    fn delete(&mut self, target: &Target<'a>, row: Register, how: How<'a>) -> Result<()> {
        let old = match (self.returning, how.fired) {
            (None, []) => None,
            _ => Some(self.old_row(target, row, how.next)?),
        };
        let rows = [old, None];
        self.fire(
            target.table.columns.len(),
            how.fired,
            TriggerTime::Before,
            rows,
            how.next,
        )?;
        let found = self.remove(target, row)?;
        self.emit(I::JumpUnless {
            value: found,
            at: how.next,
        })?;
        self.emit(I::Changed { inserted: None })?;
        if let Some(old) = old {
            self.show(old)?;
        }
        self.fire(
            target.table.columns.len(),
            how.fired,
            TriggerTime::After,
            rows,
            how.next,
        )
    }

    /// Keeps what `RETURNING` shows of a row, which was just written or removed. What
    /// it reads of the tables is as it is then.
    fn show(&mut self, row: New) -> Result<()> {
        let Some((source, columns, store)) = self.returning else {
            return Ok(());
        };
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let mut env = Env::default();
        let first = row.first;
        env.stored.insert(source, RowsOf::Registers { first, list });
        let rowid = row.rowid.map(|rowid| ((source, None), rowid));
        env.columns.extend(rowid);
        let env = self.new_env(env);
        let first = self.take(columns.len())?;
        for (column, to) in columns.iter().zip(first..) {
            self.in_env(env, |own| own.value(*column, to))?;
        }
        self.emit(I::Put { store, first })
    }

    /// Copies a row that will be removed. Jumps if it is not there any more.
    fn old_row(&mut self, target: &Target<'a>, row: Register, at: Label) -> Result<New> {
        let (_, env) = self.opened(target, &[], row, at)?;
        let old = New {
            rowid: target.key.is_none().then_some(row),
            first: self.take(target.table.columns.len())?,
            env,
        };
        self.read_row(target, old)?;
        Ok(old)
    }

    fn read_row(&mut self, target: &Target<'a>, row: New) -> Result<()> {
        for (column, to) in (0..target.table.columns.len()).zip(row.first..) {
            self.in_env(row.env, |own| {
                own.column((target.own.row, column), None, to)
            })?;
        }
        Ok(())
    }

    /// Checks one foreign key, whose values are parameters.
    pub(super) fn check_key(&mut self) -> Result<()> {
        let resolved = self.resolved;
        let link = resolved.links.first();
        let link = link.ok_or_else(|| internal("a foreign key"))?;
        let width = link.columns.len();
        let key = self.take(width)?;
        for (number, to) in (1..).zip(key..).take(width) {
            self.emit(I::Parameter { number, to })?;
        }
        let right = self.label()?;
        self.must_have_parent(0, key, right)?;
        self.here(right)
    }

    /// Makes the entries of an index that is still empty.
    pub(super) fn fill(&mut self, index: usize) -> Result<()> {
        let own = self.resolved.tables().first();
        let own = own.ok_or_else(|| internal("the definition of a table"))?;
        let target = self.target(&own.table)?;
        self.program.writes = true;
        self.nest();
        let done = self.label()?;
        let scans = self.scans;
        let rows = scans.rows.first().ok_or_else(|| internal("a table"))?;
        let opened = self.open(rows, &[], &mut Output::none(done), done)?;
        let entries = self.entries(&target, self.env, &[index])?;
        let row = self.take(target.width())?;
        self.place_of(&target, own.row, row)?;
        let new = New {
            rowid: None,
            first: row,
            env: self.env,
        };
        let how = How {
            conflict: None,
            fired: &[],
            replaced: &[],
            upserts: None,
            next: opened.next,
        };
        // The row is not new, so only the index is looked at.
        self.check_unique(&target, new, &entries, Some((row, false)), how)?;
        self.each_entry(&target, &entries, |entry, root| I::PutEntry {
            root,
            key: entry.key,
            record: entry.record,
        })?;
        self.end(opened)?;
        self.here(done)
    }

    /// Gives all there is to check about each row of a table.
    pub(super) fn inspect(&mut self) -> Result<Inspection> {
        let own = self.resolved.tables().first();
        let own = own.ok_or_else(|| internal("the definition of a table"))?;
        let table: &'a Table = &own.table;
        let (Some(indexes), Some(values)) = (&own.indexes, &own.values) else {
            return Err(internal("the definition of a table"));
        };
        let mut inspection = Inspection {
            columns: 1,
            failed: table.columns.len().saturating_add(1),
            indexes: Vec::new(),
        };
        let mut width = inspection.failed.saturating_add(1);
        for (place, index) in table.indexes.iter().enumerate() {
            if index.root != table.root {
                inspection.indexes.push((place, width));
                width = width.saturating_add(index.parts.len()).saturating_add(1);
            }
        }
        let first = self.take(width)?;
        self.program.first = first;
        self.program.columns = vec!["".into(); width];
        let at = |place: usize| Ok::<_, crate::Error>(first.saturating_add(count(place)?));
        self.nest();
        let done = self.label()?;
        let scans = self.scans;
        let rows = scans.rows.first().ok_or_else(|| internal("a table"))?;
        let opened = self.open(rows, &[], &mut Output::none(done), done)?;
        let row = own.row;
        let RowsOf::Table(stored) = self.rows_of(row, None)?.2 else {
            return Err(internal("a table"));
        };
        let (cursor, places) = (stored.cursor, stored.places.clone());
        if table.without_rowid() {
            let constant = self.constant(OwnedValue::Null)?;
            self.emit(I::Constant {
                constant,
                to: first,
            })?;
        } else {
            self.emit(I::Rowid { cursor, to: first })?;
        }
        for column in 0..table.columns.len() {
            let to = at(column.saturating_add(inspection.columns))?;
            let Some(place) = places.get(column).copied().flatten() else {
                self.column((row, column), None, to)?;
                self.run()?;
                continue;
            };
            let missing = default(table, column)?;
            let missing = self.constant(missing)?;
            // Not as the column would show it. All are read, as a row can be damaged
            // where nothing is asked of it.
            self.emit(I::Column {
                cursor,
                place,
                missing,
                to,
            })?;
        }
        let failed = at(inspection.failed)?;
        self.emit(I::Integer {
            value: 0,
            to: failed,
        })?;
        let checked = self.label()?;
        for check in &values.checks {
            let value = self.take(1)?;
            self.value(*check, value)?;
            let right = self.label()?;
            self.emit(I::JumpIfNull { value, at: right })?;
            self.emit(I::JumpIf { value, at: right })?;
            self.emit(I::Integer {
                value: 1,
                to: failed,
            })?;
            self.emit(I::Jump { at: checked })?;
            self.here(right)?;
        }
        self.here(checked)?;
        for (index, there) in &inspection.indexes {
            let own = indexes.get(*index).ok_or_else(|| internal("an index"))?;
            let there = at(*there)?;
            let none = self.label()?;
            match own.filter {
                Some(filter) => {
                    self.value(filter, there)?;
                    self.emit(I::JumpUnless {
                        value: there,
                        at: none,
                    })?;
                }
                None => self.emit(I::Integer {
                    value: 1,
                    to: there,
                })?,
            }
            for (part, to) in own.parts.iter().zip(there.saturating_add(1)..) {
                self.value(*part, to)?;
            }
            self.here(none)?;
        }
        self.emit(I::Row)?;
        self.emit(I::Jump { at: opened.next })?;
        self.end(opened)?;
        self.here(done)?;
        Ok(inspection)
    }

    /// Gives the rows that refer to a key that is not there.
    pub(super) fn broken_keys(&mut self) -> Result<()> {
        let resolved = self.resolved;
        let names = ["table", "rowid", "parent", "fkid"];
        let first = self.take(names.len())?;
        self.program.first = first;
        self.program.columns = names.iter().map(|name| (*name).into()).collect();
        let scans = self.scans;
        for (place, (link, scan)) in resolved.links.iter().zip(&scans.children).enumerate() {
            let child = &link.child;
            let own = child.foreign_keys.get(link.key);
            let own = own.ok_or_else(|| internal("a foreign key"))?;
            let id = child.foreign_keys.len().saturating_sub(link.key);
            let outside = self.env;
            self.nest();
            let done = self.label()?;
            let opened = self.open(scan, &[], &mut Output::none(done), done)?;
            let key = self.take(link.columns.len())?;
            for ((column, _), to) in link.columns.iter().zip(key..) {
                self.column((link.children, *column), None, to)?;
                self.emit(I::JumpIfNull {
                    value: to,
                    at: opened.next,
                })?;
            }
            if !link.orphan {
                let converted = self.as_parent(place, key)?;
                self.has_parent(place, converted, opened.next)?;
            }
            let mut to = first;
            for name in [&child.name, &own.table] {
                let constant = self.constant(OwnedValue::text(name))?;
                self.emit(I::Constant { constant, to })?;
                to = to.saturating_add(2);
            }
            let rowid = first.saturating_add(1);
            if child.without_rowid() {
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(I::Constant {
                    constant,
                    to: rowid,
                })?;
            } else {
                self.rowid(link.children, None, rowid)?;
            }
            self.emit(I::Integer {
                value: i64::try_from(id).unwrap_or(i64::MAX).saturating_sub(1),
                to: first.saturating_add(3),
            })?;
            self.emit(I::Row)?;
            self.end(opened)?;
            self.here(done)?;
            self.env = outside;
        }
        Ok(())
    }

    /// Fails if rows refer to this key and it is not there. Otherwise it jumps.
    fn must_have_parent(&mut self, link: usize, key: Register, right: Label) -> Result<()> {
        let key = self.as_parent(link, key)?;
        if !self.link(link)?.orphan {
            self.has_parent(link, key, right)?;
        }
        let there = self.has_children(link, key)?;
        self.emit(I::JumpUnless {
            value: there,
            at: right,
        })?;
        self.key_failure()
    }

    fn target(&self, table: &Table) -> Result<Target<'a>> {
        let mut tables = self.resolved.tables().iter();
        let own = tables.find(|own| own.table.name == table.name);
        let own = own.ok_or_else(|| internal("the definition of a table"))?;
        let table: &'a Table = &own.table;
        for part in table.indexes.iter().flat_map(|index| &index.parts) {
            if let Some(name) = &part.collation
                && collation(name).is_none()
            {
                return Err(unknown_collation(name).into());
            }
        }
        let key = table.without_rowid().then(|| {
            let mut indexes = table.indexes.iter();
            let place = indexes.position(|index| index.root == table.root);
            place.map(|place| (place, table.primary_key()))
        });
        let key = match key {
            Some(None) => return Err(internal("a table without a key")),
            key => key.flatten(),
        };
        Ok(Target {
            table,
            own,
            root: table
                .root
                .ok_or_else(|| internal("a table that is not stored"))?,
            places: layout(table)?,
            key,
            generated: self.generated_of(own)?,
        })
    }

    fn generated_of(&self, own: &TableExprs) -> Result<Vec<(usize, ExprId, BTreeSet<usize>)>> {
        let mut left = Vec::new();
        for (column, expr) in own.generated.iter().enumerate() {
            let Some(expr) = *expr else { continue };
            let mut uses = BTreeSet::new();
            self.resolved.walk(vec![expr], Vec::new(), &mut |_, expr| {
                if let crate::resolved::Expr::Column(source, used) = expr
                    && *source == own.row
                {
                    uses.insert(*used);
                }
                true
            });
            left.push((column, expr, uses));
        }
        let mut waiting: BTreeSet<usize> = left.iter().map(|(column, ..)| *column).collect();
        let mut ordered = Vec::with_capacity(left.len());
        while !left.is_empty() {
            let (ready, rest): (Vec<_>, Vec<_>) = left
                .into_iter()
                .partition(|(_, _, uses)| waiting.is_disjoint(uses));
            if ready.is_empty() {
                return Err(internal("generated columns that need each other"));
            }
            for (column, ..) in &ready {
                waiting.remove(column);
            }
            ordered.extend(ready);
            left = rest;
        }
        Ok(ordered)
    }

    /// Whether a query of a statement reads a table that it changes, itself or through
    /// foreign keys. What `RETURNING` reads comes after the row is written.
    fn reads_what_it_writes(&self, id: WriteId, table: &Table) -> bool {
        let resolved = self.resolved;
        let changed = |name: &str| {
            let through = |link: &Link| {
                (acts(link, true) || acts(link, false)) && link.child.name.as_ref() == name
            };
            same_name(name, &table.name) || resolved.links.iter().any(through)
        };
        let met = resolved.within_write(id, false);
        met.sources.iter().any(|source| {
            let kind = &resolved.source(*source).kind;
            matches!(kind, SourceKind::Table(table) if changed(&table.name))
        })
    }

    /// Does something where names mean what they do there.
    fn in_env<T>(&mut self, env: usize, act: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = std::mem::replace(&mut self.env, env);
        let done = act(self);
        self.env = before;
        done
    }

    /// A place where these names mean something, and all else what it does for the
    /// whole statement.
    fn new_env(&mut self, env: Env<'a>) -> usize {
        self.envs.push(Env {
            outside: Some(0),
            ..env
        });
        self.envs.len().saturating_sub(1)
    }

    fn plain_set(&mut self, width: usize) -> Result<u32> {
        let order = SortOrder::plain(otf_sqldb_format::Collation::Binary);
        self.set(vec![order; width], width)
    }

    /// Finds the rows to change, and starts a loop over them. Returns the registers
    /// that say where a row is, followed by those of the `values` that `also` puts
    /// there, and where the loop goes on.
    fn find_rows(
        &mut self,
        target: &Target<'a>,
        (source, select): (SourceId, &'a Select),
        values: usize,
        also: impl FnOnce(&mut Self, Register) -> Result<()>,
    ) -> Result<(Register, Label)> {
        let width = target.width().saturating_add(values);
        let store = count(self.program.stores.len())?;
        self.program.stores.push(count(width)?);
        let row = self.take(width)?;
        let outside = self.env;
        self.nest();
        let done = self.label()?;
        let several = select.from.len() > 1;
        let mut out = Output::none(done);
        let opened = self.open(select, &[], &mut out, done)?;
        self.place_of(target, source, row)?;
        if several {
            // The first row that fits decides.
            let set = self.plain_set(target.width())?;
            self.emit(I::Seen {
                set,
                first: row,
                at: opened.next,
            })?;
        }
        also(self, row.saturating_add(count(target.width())?))?;
        self.emit(I::Put { store, first: row })?;
        self.end(opened)?;
        self.here(done)?;
        self.env = outside;
        let top = self.loop_over(store, row)?;
        Ok((row, top))
    }

    /// Starts a loop over the rows of a store.
    fn loop_over(&mut self, store: u32, first: Register) -> Result<Label> {
        let place = self.take(1)?;
        self.emit(I::Integer {
            value: 0,
            to: place,
        })?;
        let (top, end) = (self.label()?, self.label()?);
        self.ends.insert(top, end);
        self.here(top)?;
        self.emit(I::Fetch {
            store,
            place,
            first,
            at: end,
        })?;
        Ok(top)
    }

    /// Ends it.
    fn over(&mut self, top: Label) -> Result<()> {
        self.emit(I::Jump { at: top })?;
        let end = self.ends.get(&top).copied();
        self.here(end.ok_or_else(|| internal("a loop"))?)
    }

    /// Notes where the current row of a source is.
    fn place_of(&mut self, target: &Target<'a>, source: SourceId, to: Register) -> Result<()> {
        match &target.key {
            None => self.rowid(source, None, to),
            Some((_, columns)) => {
                for (column, to) in columns.iter().zip(to..) {
                    self.column((source, *column), None, to)?;
                }
                Ok(())
            }
        }
    }

    /// The registers of a key, each with its order.
    fn ordered(
        &mut self,
        target: &Target<'a>,
        index: usize,
        first: Register,
    ) -> Result<(u32, u32)> {
        let index = target.table.indexes.get(index);
        let index = index.ok_or_else(|| internal("an index"))?;
        let key: Vec<(Register, KeyOrder)> =
            (first..).zip(index.parts.iter().map(key_order)).collect();
        let unique = key.get(..index.key).unwrap_or(&key).to_vec();
        Ok((self.key(key)?, self.key(unique)?))
    }

    /// The key that finds a row of a table without numbers.
    fn row_key(&mut self, target: &Target<'a>, row: Register) -> Result<Option<u32>> {
        match target.key {
            Some((index, _)) => Ok(Some(self.ordered(target, index, row)?.1)),
            None => Ok(None),
        }
    }

    /// Opens a cursor for these sources and what the table's definition is about, and
    /// moves it to a row. Jumps if that is not there any more.
    fn opened(
        &mut self,
        target: &Target<'a>,
        sources: &[SourceId],
        row: Register,
        at: impl Into<Option<Label>>,
    ) -> Result<(CursorId, usize)> {
        let cursor = self.program.cursors;
        self.program.cursors = cursor.saturating_add(1);
        self.open_cursor(cursor, target.table)?;
        self.locate(target, cursor, row, at.into())?;
        let mut env = Env::default();
        for source in sources.iter().chain([&target.own.row]) {
            let list = count(self.program.lists.len())?;
            self.program.lists.push(Vec::new());
            let stored = Stored {
                cursor,
                table: target.table,
                own: Some(target.own),
                places: target.places.clone(),
                values: self.calculated(target.table, &target.places)?,
                list,
                index: None,
            };
            self.emit(I::Clear { list })?;
            env.stored.insert(*source, RowsOf::Table(stored));
        }
        Ok((cursor, self.new_env(env)))
    }

    /// Puts a cursor on a row. Without a place to go to, it must be there.
    fn locate(
        &mut self,
        target: &Target<'a>,
        cursor: CursorId,
        row: Register,
        at: Option<Label>,
    ) -> Result<()> {
        let value = row;
        let key = self.row_key(target, row)?;
        self.emit(match (key, at) {
            (Some(key), Some(at)) => I::LocateKey { cursor, key, at },
            (Some(key), None) => I::Find {
                cursor,
                key,
                later: false,
            },
            (None, Some(at)) => I::Locate { cursor, value, at },
            (None, None) => I::FindRow {
                cursor,
                value,
                later: false,
            },
        })
    }

    /// Registers for a new row, and what the table's definition sees there.
    fn new_row(&mut self, target: &Target<'a>) -> Result<New> {
        let rowid = match target.key {
            None => Some(self.take(1)?),
            Some(_) => None,
        };
        let first = self.take(target.table.columns.len())?;
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let mut env = Env::default();
        let row = target.own.row;
        env.stored.insert(row, RowsOf::Registers { first, list });
        env.columns.extend(rowid.map(|rowid| ((row, None), rowid)));
        Ok(New {
            rowid,
            first,
            env: self.new_env(env),
        })
    }

    /// Calculates the entries of a row in some indexes.
    fn entries(&mut self, target: &Target<'a>, env: usize, which: &[usize]) -> Result<Vec<Entry>> {
        let exprs = target.own.indexes.as_ref();
        let exprs = exprs.ok_or_else(|| internal("the indexes of a table"))?;
        let mut entries = Vec::with_capacity(which.len());
        for index in which {
            let own = exprs.get(*index).ok_or_else(|| internal("an index"))?;
            let first = self.take(own.parts.len())?;
            let none = self.label()?;
            let there = match own.filter {
                Some(filter) => {
                    let there = self.take(1)?;
                    self.in_env(env, |own| own.value(filter, there))?;
                    self.emit(I::JumpUnless {
                        value: there,
                        at: none,
                    })?;
                    Some(there)
                }
                None => None,
            };
            for (part, to) in own.parts.iter().zip(first..) {
                self.in_env(env, |own| own.value(*part, to))?;
            }
            self.here(none)?;
            let (key, unique) = self.ordered(target, *index, first)?;
            let parts = (first..).take(own.parts.len()).map(Part::Register);
            entries.push(Entry {
                index: *index,
                there,
                key,
                unique,
                record: self.record(parts.collect())?,
            });
        }
        Ok(entries)
    }

    fn record(&mut self, parts: Vec<Part>) -> Result<u32> {
        let place = count(self.program.records.len())?;
        self.program.records.push(parts);
        Ok(place)
    }

    fn failure(
        &mut self,
        target: &Target<'a>,
        kind: ConstraintKind,
        columns: Vec<Box<str>>,
        name: Option<Box<str>>,
        conflict: Conflict,
    ) -> Result<u32> {
        let place = count(self.program.failures.len())?;
        self.program.failures.push(Constraint {
            kind,
            table: target.table.name.clone(),
            columns,
            name,
            undoes: undoes(conflict),
        });
        Ok(place)
    }

    /// `NOT NULL`, the types of the columns and `CHECK`, in this order. Of an update,
    /// only what is about the `changed` columns.
    fn check_row(
        &mut self,
        target: &Target<'a>,
        new: New,
        changed: Option<&BTreeSet<usize>>,
        how: How<'a>,
    ) -> Result<()> {
        let table = target.table;
        let values = target.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        // Those that take their default for `NULL` are checked last, as in SQLite.
        let (mut first, mut last) = (Vec::new(), Vec::new());
        let mut replaced = false;
        for (place, column) in table.columns.iter().enumerate() {
            let unchanged = changed.is_some_and(|changed| !changed.contains(&place));
            if !column.not_null || table.rowid_column == Some(place) || unchanged {
                continue;
            }
            let value = new.first.saturating_add(count(place)?);
            let conflict = how.conflict.or(column.null_conflict);
            let default = values.defaults.get(place).copied().flatten();
            if let (Some(Conflict::Replace), Some(default)) = (conflict, default) {
                let (null, right) = (self.label()?, self.label()?);
                self.emit(I::JumpIfNull { value, at: null })?;
                self.emit(I::Jump { at: right })?;
                self.here(null)?;
                self.value(default, value)?;
                self.here(right)?;
                replaced = true;
                last.push((column, value, Conflict::Abort));
            } else {
                // Without a default there is nothing to replace it with.
                let conflict = conflict.filter(|conflict| *conflict != Conflict::Replace);
                let list = match column.generated {
                    Some(_) => &mut last,
                    None => &mut first,
                };
                list.push((column, value, conflict.unwrap_or(Conflict::Abort)));
            }
        }
        if replaced {
            self.calculate(target, new, changed)?;
        }
        for (column, value, conflict) in first.into_iter().chain(last) {
            if conflict == Conflict::Ignore {
                self.emit(I::JumpIfNull {
                    value,
                    at: how.next,
                })?;
                continue;
            }
            let columns = vec![column.name.clone()];
            let failure = self.failure(target, ConstraintKind::NotNull, columns, None, conflict)?;
            if conflict == Conflict::Fail && self.has_checks() {
                let (null, right) = (self.label()?, self.label()?);
                self.emit(I::JumpIfNull { value, at: null })?;
                self.emit(I::Jump { at: right })?;
                self.here(null)?;
                self.refuse(failure, conflict)?;
                self.here(right)?;
                continue;
            }
            self.emit(I::NotNull { value, failure })?;
        }
        self.conform(target, new, true)?;
        let conflict = how.conflict.unwrap_or(Conflict::Abort);
        for (check, (name, text)) in values.checks.iter().zip(&table.checks) {
            if changed.is_some_and(|changed| !self.is_about(target, *check, changed)) {
                continue;
            }
            let value = self.take(1)?;
            self.in_env(new.env, |own| own.value(*check, value))?;
            if conflict == Conflict::Ignore {
                let right = self.label()?;
                self.emit(I::JumpIfNull { value, at: right })?;
                self.emit(I::JumpUnless {
                    value,
                    at: how.next,
                })?;
                self.here(right)?;
                continue;
            }
            let text = || table.definition.text(text).into();
            let name = name.clone().unwrap_or_else(text);
            let failure = self.failure(
                target,
                ConstraintKind::Check,
                Vec::new(),
                Some(name),
                conflict,
            )?;
            if conflict == Conflict::Fail && self.has_checks() {
                let right = self.label()?;
                self.emit(I::JumpIfNull { value, at: right })?;
                self.emit(I::JumpIf { value, at: right })?;
                self.refuse(failure, conflict)?;
                self.here(right)?;
                continue;
            }
            self.emit(I::Check { value, failure })?;
        }
        Ok(())
    }

    /// Calculates the generated columns of a row whose other values are known. Of an
    /// update, only the `changed` ones, as the indexes have the others as they are.
    fn calculate(
        &mut self,
        target: &Target<'a>,
        new: New,
        changed: Option<&BTreeSet<usize>>,
    ) -> Result<()> {
        let is_new = |column: usize| changed.is_none_or(|changed| changed.contains(&column));
        if target.generated.is_empty() {
            return Ok(());
        }
        // They see the others as they will be stored. SQLite looks at the types then too
        // if none of them changes.
        self.conform(target, new, false)?;
        for (column, expr, _) in &target.generated {
            if !is_new(*column) {
                continue;
            }
            let own = target.table.columns.get(*column);
            let own = own.ok_or_else(|| internal("a generated column"))?;
            let value = new.first.saturating_add(count(*column)?);
            self.in_env(new.env, |own| own.value(*expr, value))?;
            // Of a strict table, one that is not stored is refused before `NOT NULL` is
            // looked at, as in SQLite.
            let stored = own.generated.as_ref().is_some_and(|how| how.stored);
            if stored || !target.table.strict() {
                self.emit(I::Convert {
                    value,
                    affinity: own.affinity,
                })?;
            } else {
                self.shaped(target.table, vec![Some(own)], value)?;
            }
        }
        Ok(())
    }

    /// Gives values the types of their columns, or refuses them. The generated ones are
    /// left alone until they are there.
    fn conform(&mut self, target: &Target<'a>, new: New, generated: bool) -> Result<()> {
        let table = target.table;
        let columns = table.columns.iter().enumerate().map(|(place, column)| {
            let numbered = table.rowid_column == Some(place);
            let known = generated || column.generated.is_none();
            (known && !numbered).then_some(column)
        });
        self.shaped(table, columns.collect(), new.first)
    }

    fn shaped(
        &mut self,
        table: &Table,
        columns: Vec<Option<&crate::table::Column>>,
        first: Register,
    ) -> Result<()> {
        let columns = columns.into_iter().map(|column| {
            column.map(|column| ShapeColumn {
                name: column.name.clone(),
                type_name: column.type_name.clone(),
                affinity: column.affinity,
            })
        });
        let shape = Shape {
            table: table.name.clone(),
            strict: table.strict(),
            columns: columns.collect(),
        };
        let place = count(self.program.shapes.len())?;
        self.program.shapes.push(shape);
        self.emit(I::Conform {
            shape: place,
            first,
        })
    }

    /// Whether an expression of the table's definition uses one of these columns.
    fn is_about(&self, target: &Target<'a>, expr: ExprId, columns: &BTreeSet<usize>) -> bool {
        let mut found = false;
        let row = target.own.row;
        let rowid = target.table.rowid_column;
        self.resolved.walk(vec![expr], Vec::new(), &mut |_, expr| {
            use crate::resolved::Expr;
            found |= match expr {
                Expr::Column(source, column) => *source == row && columns.contains(column),
                // Without a name for it, a change of it is not among the columns.
                Expr::Rowid(source) => {
                    *source == row && rowid.is_none_or(|own| columns.contains(&own))
                }
                _ => false,
            };
            true
        });
        found
    }

    /// Looks for rows that a new one must not be with. `old` says where it was, if it
    /// is no new one, and whether that changes. Returns whether others can go for it.
    fn check_unique(
        &mut self,
        target: &Target<'a>,
        new: New,
        entries: &[Entry],
        old: Option<(Register, bool)>,
        how: How<'a>,
    ) -> Result<bool> {
        let table = target.table;
        let of = |index: usize| table.indexes.get(index);
        let moves = old.is_none_or(|(_, moves)| moves);
        let replaces =
            |index: &usize| of(*index).and_then(|index| index.conflict) == Some(Conflict::Replace);
        let mut indexes: Vec<usize> = entries.iter().map(|entry| entry.index).collect();
        indexes.extend(target.key.as_ref().filter(|_| moves).map(|(own, _)| *own));
        indexes.retain(|index| of(*index).is_some_and(|index| index.unique));
        // In SQLite's order: the newest first, and those that replace last.
        indexes.sort_by_key(|index| (replaces(index), std::cmp::Reverse(*index)));
        let mut order: Vec<Unique> = indexes.into_iter().map(Unique::Index).collect();
        let upsert = |unique| how.upserts.and_then(|own| own.of(unique));
        let last = how.conflict.is_none()
            && table.rowid_conflict == Some(Conflict::Replace)
            && upsert(Unique::Rowid).is_none();
        if target.key.is_none() && moves {
            order.insert(if last { order.len() } else { 0 }, Unique::Rowid);
        }
        if let Some(upserts) = how.upserts {
            upserts.sort(&mut order);
        }
        let mut replaced = false;
        for unique in order {
            let (hit, free) = (self.label()?, self.label()?);
            let width = target.width();
            let row = self.take(width)?;
            let own = match unique {
                Unique::Rowid => {
                    let value = new.rowid.ok_or_else(|| internal("a row number"))?;
                    self.emit(I::RowTaken {
                        root: target.root,
                        value,
                        at: hit,
                    })?;
                    table.rowid_conflict
                }
                Unique::Index(index) => {
                    let of = of(index).ok_or_else(|| internal("an index"))?;
                    let entry = entries.iter().find(|entry| entry.index == index);
                    let key = match entry {
                        Some(entry) => {
                            if let Some(value) = entry.there {
                                self.emit(I::JumpUnless { value, at: free })?;
                            }
                            entry.unique
                        }
                        None => self.new_key(target, new)?,
                    };
                    let places = self.places_of_row(target, index)?;
                    self.emit(I::EntryTaken {
                        root: of.root.ok_or_else(|| internal("an index"))?,
                        key,
                        places,
                        first: row,
                        at: hit,
                    })?;
                    of.conflict
                }
            };
            self.emit(I::Jump { at: free })?;
            self.here(hit)?;
            if let (Unique::Rowid, Some(from)) = (unique, new.rowid) {
                self.emit(I::Copy { from, to: row })?;
            }
            if let Some((old, _)) = old {
                let same = self.same_row(target, row, old)?;
                self.emit(I::JumpIf {
                    value: same,
                    at: free,
                })?;
            }
            if let (Some(upserts), Some(upsert)) = (how.upserts, upsert(unique)) {
                if let Some((set, filter)) = &upsert.update {
                    let how = How {
                        conflict: Some(Conflict::Abort),
                        fired: &upsert.triggers,
                        replaced: &[],
                        upserts: None,
                        next: how.next,
                    };
                    self.update_instead(target, new, row, (upserts, set, *filter), how)?;
                }
                self.emit(I::Jump { at: how.next })?;
                self.here(free)?;
                continue;
            }
            match how.conflict.or(own).unwrap_or(Conflict::Abort) {
                Conflict::Ignore => self.emit(I::Jump { at: how.next })?,
                Conflict::Replace => {
                    // Its foreign keys and triggers act before anything else is looked
                    // at.
                    if how.replaced.is_empty() {
                        self.remove(target, row)?;
                    } else {
                        let old = [Some(self.old_row(target, row, free)?), None];
                        self.fire(
                            target.table.columns.len(),
                            how.replaced,
                            TriggerTime::Before,
                            old,
                            free,
                        )?;
                        let found = self.remove(target, row)?;
                        self.emit(I::JumpUnless {
                            value: found,
                            at: free,
                        })?;
                        self.fire(
                            target.table.columns.len(),
                            how.replaced,
                            TriggerTime::After,
                            old,
                            free,
                        )?;
                    }
                    replaced = true;
                }
                conflict => {
                    let failure = self.unique_failure(target, unique, conflict)?;
                    self.refuse(failure, conflict)?;
                }
            }
            self.here(free)?;
        }
        Ok(replaced)
    }

    /// `DO UPDATE`: changes the row at `row`, which is in the way of a new one.
    fn update_instead(
        &mut self,
        target: &Target<'a>,
        new: New,
        row: Register,
        (upserts, set, filter): (Upserts<'a>, &'a [Set], Option<ExprId>),
        how: How<'a>,
    ) -> Result<()> {
        let (_, env) = self.opened(target, &[upserts.table], row, None)?;
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let known = self.envs.get_mut(env);
        let known = known.ok_or_else(|| internal("the names of an update"))?;
        let first = new.first;
        let excluded = upserts.excluded;
        known
            .stored
            .insert(excluded, RowsOf::Registers { first, list });
        let rowid = new.rowid.map(|rowid| ((excluded, None), rowid));
        known.columns.extend(rowid);
        if let Some(filter) = filter {
            let value = self.take(1)?;
            self.in_env(env, |own| own.value(filter, value))?;
            self.emit(I::JumpUnless {
                value,
                at: how.next,
            })?;
        }
        let mut given = Vec::new();
        for set in set {
            let first = self.take(self.resolved.width(set.value))?;
            self.in_env(env, |own| own.value(set.value, first))?;
            for (field, from) in set.fields.iter().zip(first..) {
                given.extend(field.map(|field| (field, from)));
            }
        }
        self.update(target, env, row, &given, how)
    }

    fn unique_failure(
        &mut self,
        target: &Target<'a>,
        unique: Unique,
        conflict: Conflict,
    ) -> Result<u32> {
        let table = target.table;
        let name = |column: usize| table.columns.get(column).map(|column| column.name.clone());
        let Unique::Index(index) = unique else {
            let column = table.rowid_column.and_then(name);
            let columns = vec![column.unwrap_or_else(|| "rowid".into())];
            return self.failure(target, ConstraintKind::PrimaryKey, columns, None, conflict);
        };
        let index = table.indexes.get(index);
        let index = index.ok_or_else(|| internal("an index"))?;
        let parts = index.parts.iter().take(index.key);
        let columns: Option<Vec<_>> = parts
            .map(|part| match part.value {
                crate::table::Indexed::Column(column) => name(column),
                crate::table::Indexed::Rowid => Some("rowid".into()),
                crate::table::Indexed::Expr(_) => None,
            })
            .collect();
        let kind = match index.origin {
            crate::table::Origin::PrimaryKey => ConstraintKind::PrimaryKey,
            _ => ConstraintKind::Unique,
        };
        let whole = columns.is_some();
        let name = (!whole).then(|| index.name.clone());
        self.failure(target, kind, columns.unwrap_or_default(), name, conflict)
    }

    /// Whether two places are of the same row.
    fn same_row(&mut self, target: &Target<'a>, one: Register, two: Register) -> Result<Register> {
        let to = self.take(1)?;
        let mut how = vec![PLAIN; target.width()];
        if let Some((index, _)) = target.key
            && let Some(index) = target.table.indexes.get(index)
        {
            for (how, part) in how.iter_mut().zip(&index.parts) {
                how.collation = key_order(part).collation;
            }
        }
        let place = count(self.program.comparisons.len())?;
        self.program.comparisons.push(how);
        self.emit(I::CompareRows {
            operator: Binary::Is,
            how: place,
            left: one,
            right: two,
            to,
        })?;
        Ok(to)
    }

    /// Where the entries of an index say which row they are of.
    fn places_of_row(&mut self, target: &Target<'a>, index: usize) -> Result<u32> {
        let own = target.table.indexes.get(index);
        let parts = &own.ok_or_else(|| internal("an index"))?.parts;
        let place = |wanted: crate::table::Indexed| {
            let place = parts.iter().rposition(|part| part.value == wanted);
            count(place.ok_or_else(|| internal("an index that finds no row"))?)
        };
        let places = match &target.key {
            None => vec![count(parts.len().saturating_sub(1))?],
            Some((_, columns)) => {
                let places = columns.iter();
                places
                    .map(|column| place(crate::table::Indexed::Column(*column)))
                    .collect::<Result<_>>()?
            }
        };
        let place = count(self.program.places.len())?;
        self.program.places.push(places);
        Ok(place)
    }

    /// The key of a new row in a table without numbers.
    fn new_key(&mut self, target: &Target<'a>, new: New) -> Result<u32> {
        let Some((index, columns)) = &target.key else {
            return Err(internal("the key of a table"));
        };
        let first = self.take(columns.len())?;
        for (column, to) in columns.iter().zip(first..) {
            let from = new.first.saturating_add(count(*column)?);
            self.emit(I::Copy { from, to })?;
        }
        Ok(self.ordered(target, *index, first)?.1)
    }

    /// Writes a row and its entries.
    fn put(&mut self, target: &Target<'a>, new: New, entries: &[Entry]) -> Result<()> {
        let table = target.table;
        let mut parts = Vec::new();
        for (column, place) in target.places.iter().enumerate() {
            let Some(place) = place else { continue };
            let from = new.first.saturating_add(count(column)?);
            let real = table.columns.get(column).map(|column| column.affinity);
            let part = if table.rowid_column == Some(column) {
                Part::Null
            } else if real == Some(Affinity::Real) {
                Part::Real(from)
            } else {
                Part::Register(from)
            };
            parts.push((*place, part));
        }
        parts.sort_by_key(|(place, _)| *place);
        let record = self.record(parts.into_iter().map(|(_, part)| part).collect())?;
        let root = target.root;
        match new.rowid {
            Some(rowid) => self.emit(I::PutRow {
                root,
                rowid,
                record,
            })?,
            None => {
                let key = self.new_key(target, new)?;
                self.emit(I::PutEntry { root, key, record })?;
            }
        }
        self.each_entry(target, entries, |entry, root| I::PutEntry {
            root,
            key: entry.key,
            record: entry.record,
        })
    }

    fn remove_entries(&mut self, target: &Target<'a>, entries: &[Entry]) -> Result<()> {
        self.each_entry(target, entries, |entry, root| I::RemoveEntry {
            root,
            key: entry.key,
        })
    }

    fn each_entry(
        &mut self,
        target: &Target<'a>,
        entries: &[Entry],
        does: impl Fn(&Entry, PageNumber) -> I,
    ) -> Result<()> {
        for entry in entries {
            let none = self.label()?;
            if let Some(value) = entry.there {
                self.emit(I::JumpUnless { value, at: none })?;
            }
            let root = target.table.indexes.get(entry.index);
            let root = root.and_then(|index| index.root);
            let root = root.ok_or_else(|| internal("an index that is not stored"))?;
            self.emit(does(entry, root))?;
            self.here(none)?;
        }
        Ok(())
    }

    fn insert(
        &mut self,
        target: &Target<'a>,
        fields: &[Option<Field>],
        rows: Option<(QueryId, bool)>,
        how: How<'a>,
    ) -> Result<()> {
        let table = target.table;
        let mut counting = self.scans.counting.iter();
        let sequence = counting.position(|own| *own == table.name);
        let sequence = sequence.map(count).transpose()?;
        // `DEFAULT VALUES` gives nothing.
        let fields = if rows.is_some() { fields } else { &[] };
        let next = how.next;
        let (given, top, done) = self.rows_given(fields.len(), rows)?;
        let find = |field: Field| {
            let place = fields.iter().position(|own| *own == Some(field));
            place.map(|place| count(place).map(|place| given.saturating_add(place)))
        };
        let new = self.new_row(target)?;
        let numbered = find(Field::Rowid).transpose()?;
        if let Some(rowid) = new.rowid {
            let none = self.label()?;
            match numbered {
                Some(from) => {
                    self.emit(I::Copy { from, to: rowid })?;
                    self.emit(I::JumpIfNull {
                        value: rowid,
                        at: none,
                    })?;
                    self.emit(I::WholeNumber { value: rowid })?;
                }
                None => {
                    let constant = self.constant(OwnedValue::Null)?;
                    self.emit(I::Constant {
                        constant,
                        to: rowid,
                    })?;
                }
            }
            self.here(none)?;
        }
        let values = target.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        for (column, to) in (0..table.columns.len()).zip(new.first..) {
            if table.rowid_column == Some(column) && new.rowid.is_some() {
                // Once it is known.
            } else if let Some(from) = find(Field::Column(column)).transpose()? {
                self.emit(I::Copy { from, to })?;
            } else if let Some(default) = values.defaults.get(column).copied().flatten() {
                self.value(default, to)?;
            } else {
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(I::Constant { constant, to })?;
            }
        }
        if self.fires(how.fired, TriggerTime::Before)? {
            // They see the row as it is to be, but no number that is yet to be found.
            let seen = self.new_row(target)?;
            self.copy_row(new.first, seen.first, table.columns.len())?;
            if let (Some(from), Some(to)) = (new.rowid, seen.rowid) {
                let (none, ready) = (self.label()?, self.label()?);
                self.emit(I::Copy { from, to })?;
                self.emit(I::JumpIfNull {
                    value: from,
                    at: none,
                })?;
                self.emit(I::Jump { at: ready })?;
                self.here(none)?;
                self.emit(I::Integer { value: -1, to })?;
                self.here(ready)?;
            }
            self.number_row(target, seen)?;
            self.calculate(target, seen, None)?;
            self.conform(target, seen, true)?;
            let rows = [None, Some(seen)];
            self.fire(
                target.table.columns.len(),
                how.fired,
                TriggerTime::Before,
                rows,
                next,
            )?;
        }
        if let Some(rowid) = new.rowid {
            let (none, ready) = (self.label()?, self.label()?);
            self.emit(I::JumpIfNull {
                value: rowid,
                at: none,
            })?;
            self.emit(I::Jump { at: ready })?;
            self.here(none)?;
            self.emit(I::NewRow {
                root: target.root,
                sequence,
                to: rowid,
            })?;
            self.here(ready)?;
            if let Some(sequence) = sequence {
                self.emit(I::SequenceUsed {
                    sequence,
                    by: rowid,
                })?;
            }
        }
        self.number_row(target, new)?;
        self.calculate(target, new, None)?;
        self.check_row(target, new, None, how)?;
        let entries = self.entries(target, new.env, &target.indexes())?;
        let replaced = self.check_unique(target, new, &entries, None, how)?;
        if replaced && self.affects_itself(target, how) {
            // What was free may be taken now.
            let how = How {
                conflict: Some(Conflict::Abort),
                upserts: None,
                ..how
            };
            self.check_unique(target, new, &entries, None, how)?;
        }
        self.put(target, new, &entries)?;
        self.has_new_keys(target, new, None)?;
        self.emit(I::Changed {
            inserted: new.rowid,
        })?;
        self.show(new)?;
        let written = [None, Some(new)];
        self.fire(
            target.table.columns.len(),
            how.fired,
            TriggerTime::After,
            written,
            next,
        )?;
        self.here(next)?;
        if rows.is_some() {
            self.emit(I::Jump { at: top })?;
        }
        self.here(done)
    }

    /// Starts a loop over the rows that an insert gives. Returns where their values are,
    /// where the loop goes on and where it ends.
    fn rows_given(
        &mut self,
        width: usize,
        rows: Option<(QueryId, bool)>,
    ) -> Result<(Register, Label, Label)> {
        let given = self.take(width)?;
        let (top, done) = (self.label()?, self.label()?);
        match rows {
            None => {}
            Some((query, true)) => {
                let called = self.routine(query, Use::Store)?;
                self.emit(I::Enter { at: called.label })?;
                let place = self.take(1)?;
                self.emit(I::Integer {
                    value: 0,
                    to: place,
                })?;
                self.here(top)?;
                self.emit(I::Fetch {
                    store: called.place,
                    place,
                    first: given,
                    at: done,
                })?;
            }
            Some((query, false)) => {
                let (routine, ended) = (self.take(1)?, self.take(1)?);
                let start = self.coroutine(query, given, routine, ended)?;
                self.emit(I::Start { routine, at: start })?;
                self.emit(I::Integer {
                    value: 0,
                    to: ended,
                })?;
                self.here(top)?;
                self.emit(I::Swap { routine })?;
                self.emit(I::JumpIf {
                    value: ended,
                    at: done,
                })?;
            }
        }
        Ok((given, top, done))
    }

    /// How many columns a table or a view has.
    fn columns_of(&self, source: SourceId) -> Result<usize> {
        match &self.resolved.source(source).kind {
            SourceKind::Table(table) => Ok(table.columns.len()),
            SourceKind::Query(query) => Ok(self.resolved.query(*query).columns.len()),
            _ => Err(internal("what is written to")),
        }
    }

    /// Shows whole numbers as reals in the columns of a view that are for reals, as those
    /// of a table do. That is all the types of a view do to its values.
    fn reals(&mut self, view: SourceId, first: Register) -> Result<()> {
        if let SourceKind::Query(query) = &self.resolved.source(view).kind {
            for (column, value) in self.resolved.query(*query).columns.iter().zip(first..) {
                if column.affinity == Some(Affinity::Real) {
                    self.emit(I::Widen { value })?;
                }
            }
        }
        Ok(())
    }

    /// Sets off the triggers of a view, which do all that is done.
    fn write_view(&mut self, id: WriteId, write: &'a crate::resolved::Write) -> Result<()> {
        let (view, resolved) = (write.target, self.resolved);
        let width = self.columns_of(view)?;
        let fired = &write.triggers;
        let row = |first, env| New {
            rowid: None,
            first,
            env,
        };
        let set = match &write.kind {
            WriteKind::Insert { fields, rows, .. } => {
                let fields = if rows.is_some() { &**fields } else { &[] };
                let (given, top, done) =
                    self.rows_given(fields.len(), rows.map(|rows| (rows, true)))?;
                let next = self.label()?;
                let first = self.take(width)?;
                for (column, to) in (0..width).zip(first..) {
                    let place = fields
                        .iter()
                        .position(|own| *own == Some(Field::Column(column)));
                    match place {
                        Some(place) => {
                            let from = given.saturating_add(count(place)?);
                            self.emit(I::Copy { from, to })?;
                        }
                        None => {
                            let constant = self.constant(OwnedValue::Null)?;
                            self.emit(I::Constant { constant, to })?;
                        }
                    }
                }
                self.reals(view, first)?;
                let new = row(first, self.env);
                let both = [None, Some(new)];
                self.fire(width, fired, TriggerTime::InsteadOf, both, next)?;
                self.show(new)?;
                self.here(next)?;
                if rows.is_some() {
                    self.emit(I::Jump { at: top })?;
                }
                return self.here(done);
            }
            WriteKind::Update { set, .. } => &**set,
            WriteKind::Delete { .. } => &[],
        };
        // The rows are all found before the first trigger can change what the view
        // shows, and so is what they are set to.
        let widths: Vec<_> = set.iter().map(|set| resolved.width(set.value)).collect();
        let whole = width.saturating_add(widths.iter().sum());
        let store = count(self.program.stores.len())?;
        self.program.stores.push(count(whole)?);
        let old = self.take(whole)?;
        let values = old.saturating_add(count(width)?);
        let select = self.scans.rows.get(id.0 as usize);
        let select = select.ok_or_else(|| internal("a statement that writes"))?;
        let outside = self.env;
        self.nest();
        let done = self.label()?;
        let opened = self.open(select, &[], &mut Output::none(done), done)?;
        for (column, to) in (0..width).zip(old..) {
            self.column((view, column), None, to)?;
        }
        self.reals(view, old)?;
        for (column, from) in (0..width).zip(old..) {
            self.env_mut()?.columns.insert((view, Some(column)), from);
        }
        let mut to = values;
        for (set, width) in set.iter().zip(&widths) {
            self.value(set.value, to)?;
            to = to.saturating_add(count(*width)?);
        }
        self.emit(I::Put { store, first: old })?;
        self.end(opened)?;
        self.here(done)?;
        self.env = outside;
        let top = self.loop_over(store, old)?;
        let before = row(old, self.env);
        if matches!(write.kind, WriteKind::Delete { .. }) {
            let rows = [Some(before), None];
            self.fire(width, fired, TriggerTime::InsteadOf, rows, top)?;
            self.show(before)?;
            return self.over(top);
        }
        let new = row(self.take(width)?, self.env);
        self.copy_row(old, new.first, width)?;
        let fields = set.iter().flat_map(|set| &set.fields);
        for (field, from) in fields.zip(values..) {
            if let Some(Field::Column(column)) = field {
                let to = new.first.saturating_add(count(*column)?);
                self.emit(I::Copy { from, to })?;
            }
        }
        // Unlike an insert, this gives values the types that the columns have.
        if let SourceKind::Query(query) = &resolved.source(view).kind {
            for (column, value) in resolved.query(*query).columns.iter().zip(new.first..) {
                if let Some(affinity) = column.affinity {
                    self.emit(I::Convert { value, affinity })?;
                }
            }
        }
        let rows = [Some(before), Some(new)];
        self.fire(width, fired, TriggerTime::InsteadOf, rows, top)?;
        self.show(new)?;
        self.over(top)
    }

    /// Whether some of the triggers run at this time.
    fn fires(&self, fired: &[FiredId], time: TriggerTime) -> Result<bool> {
        for id in fired {
            let own = self.resolved.triggers().get(id.0 as usize);
            let own = own.ok_or_else(|| internal("a trigger"))?;
            if own.trigger.create.time.unwrap_or(TriggerTime::Before) == time {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Lets the column that names the row number show it.
    fn number_row(&mut self, target: &Target<'a>, new: New) -> Result<()> {
        if let (Some(column), Some(from)) = (target.table.rowid_column, new.rowid) {
            let to = new.first.saturating_add(count(column)?);
            self.emit(I::Copy { from, to })?;
        }
        Ok(())
    }

    /// Whether rows of a table can change when others of it are replaced, by a foreign
    /// key or a trigger.
    fn affects_itself(&self, target: &Target<'a>, how: How<'a>) -> bool {
        let mut links = self.resolved.links.iter();
        !how.replaced.is_empty()
            || links.any(|link| {
                let own = link.child.name == target.table.name;
                let more = !link.on_delete.is_empty() || !link.on_update.is_empty();
                (acts(link, true) || acts(link, false)) && (own || more)
            })
    }

    /// Changes the row at `row`, which a cursor is on, to have the given values.
    fn update(
        &mut self,
        target: &Target<'a>,
        env: usize,
        row: Register,
        given: &[(Field, Register)],
        how: How<'a>,
    ) -> Result<()> {
        let table = target.table;
        let mut changed = BTreeSet::new();
        for (field, _) in given {
            changed.extend(match field {
                Field::Column(column) => Some(*column),
                Field::Rowid => table.rowid_column,
            });
        }
        for (column, _, uses) in &target.generated {
            if !changed.is_disjoint(uses) {
                changed.insert(*column);
            }
        }
        let numbered = given.iter().any(|(field, _)| *field == Field::Rowid);
        let moves = match &target.key {
            None => numbered,
            Some((_, columns)) => columns.iter().any(|column| changed.contains(column)),
        };
        let new = self.new_row(target)?;
        let find = |wanted: Field| {
            let mut given = given.iter();
            given.find(|(field, _)| *field == wanted).map(|own| own.1)
        };
        if let Some(rowid) = new.rowid {
            let from = find(Field::Rowid).unwrap_or(row);
            self.emit(I::Copy { from, to: rowid })?;
            if numbered {
                self.emit(I::WholeNumber { value: rowid })?;
            }
        }
        for (column, to) in (0..table.columns.len()).zip(new.first..) {
            if let (true, Some(from)) = (table.rowid_column == Some(column), new.rowid) {
                self.emit(I::Copy { from, to })?;
            } else if let Some(from) = find(Field::Column(column)) {
                self.emit(I::Copy { from, to })?;
            } else {
                self.in_env(env, |own| own.column((target.own.row, column), None, to))?;
            }
        }
        self.calculate(target, new, Some(&changed))?;
        let old = match how.fired {
            [] => None,
            _ => {
                let old = New {
                    rowid: target.key.is_none().then_some(row),
                    first: self.take(table.columns.len())?,
                    env,
                };
                self.read_row(target, old)?;
                Some(old)
            }
        };
        let env = if self.fires(how.fired, TriggerTime::Before)? {
            self.conform(target, new, true)?;
            let rows = [old, Some(new)];
            self.fire(
                target.table.columns.len(),
                how.fired,
                TriggerTime::Before,
                rows,
                how.next,
            )?;
            // They can have changed the row, or removed it.
            let (_, env) = self.opened(target, &[], row, how.next)?;
            for (column, to) in (0..table.columns.len()).zip(new.first..) {
                let numbered = table.rowid_column == Some(column) && new.rowid.is_some();
                if !numbered && find(Field::Column(column)).is_none() {
                    self.in_env(env, |own| own.column((target.own.row, column), None, to))?;
                }
            }
            self.calculate(target, new, Some(&changed))?;
            env
        } else {
            env
        };
        let mut indexes = target.indexes();
        let exprs = target.own.indexes.as_ref();
        // Rows that are replaced can change this one through a foreign key. Then all of
        // it is written, and what was there is only known after that.
        let unsure = replaces(table, how.conflict) && self.affects_itself(target, how);
        indexes.retain(|index| {
            let own = exprs.and_then(|indexes| indexes.get(*index));
            moves
                || unsure
                || own.is_none_or(|own| {
                    let mut all = own.parts.iter().chain(&own.filter);
                    all.any(|expr| self.is_about(target, *expr, &changed))
                })
        });
        let mut before = self.entries(target, env, &indexes)?;
        let mut keys = self.old_keys(target, env, Some(&changed))?;
        self.check_row(target, new, Some(&changed), how)?;
        let entries = self.entries(target, new.env, &indexes)?;
        let place = Some((row, moves));
        self.check_unique(target, new, &entries, place, how)?;
        if unsure {
            let again = How {
                conflict: Some(Conflict::Abort),
                ..how
            };
            self.check_unique(target, new, &entries, place, again)?;
            let (_, env) = self.opened(target, &[], row, how.next)?;
            before = self.entries(target, env, &indexes)?;
            keys = self.old_keys(target, env, None)?;
        }
        self.remove_entries(target, &before)?;
        if moves {
            self.remove_at(target, row)?;
        }
        self.put(target, new, &entries)?;
        for (link, block) in &keys {
            let link_is = self.link(*link)?;
            let width = link_is.columns.len();
            let to = block.saturating_add(count(width)?);
            for ((_, column), to) in link_is.columns.iter().zip(to..) {
                let from = new.first.saturating_add(count(*column)?);
                self.emit(I::Copy { from, to })?;
            }
            self.key_goes(*link, false, *block)?;
        }
        let changed = (!unsure).then_some(&changed);
        self.has_new_keys(target, new, changed)?;
        self.emit(I::Changed { inserted: None })?;
        self.show(new)?;
        let rows = [old, Some(new)];
        self.fire(
            target.table.columns.len(),
            how.fired,
            TriggerTime::After,
            rows,
            how.next,
        )
    }

    fn remove_at(&mut self, target: &Target<'a>, row: Register) -> Result<()> {
        let root = target.root;
        match self.row_key(target, row)? {
            Some(key) => self.emit(I::RemoveEntry { root, key }),
            None => self.emit(I::RemoveRow { root, rowid: row }),
        }
    }

    /// Removes the row at a place, if it is there. Returns the register that says so.
    fn remove(&mut self, target: &Target<'a>, row: Register) -> Result<Register> {
        let name = folded(&target.table.name);
        let remover = match self.removers.get(&name) {
            Some(remover) => *remover,
            None => {
                let remover = Remover {
                    label: self.label()?,
                    row: self.fixed(target.width())?,
                    found: self.fixed(1)?,
                };
                self.removers.insert(name.clone(), remover);
                self.routines.push(Routine::Remove(name));
                remover
            }
        };
        self.copy_row(row, remover.row, target.width())?;
        self.emit(I::Enter { at: remover.label })?;
        Ok(remover.found)
    }

    /// Registers that nothing else uses at any time.
    fn fixed(&mut self, number: usize) -> Result<Register> {
        self.next = self.next.max(self.program.registers);
        self.take(number)
    }

    /// Writes the routine of a [`Remover`].
    pub(super) fn remover(&mut self, name: &str) -> Result<()> {
        let mut tables = self.resolved.tables().iter();
        let own = tables.find(|own| same_name(&own.table.name, name));
        let own = own.ok_or_else(|| internal("the definition of a table"))?;
        let target = self.target(&own.table)?;
        let remover = self.removers.get(name).copied();
        let remover = remover.ok_or_else(|| internal("a routine"))?;
        let gone = self.label()?;
        self.here(remover.label)?;
        let found = |value| I::Integer {
            value,
            to: remover.found,
        };
        self.emit(found(0))?;
        let (_, env) = self.opened(&target, &[], remover.row, gone)?;
        let entries = self.entries(&target, env, &target.indexes())?;
        let keys = self.old_keys(&target, env, None)?;
        self.remove_entries(&target, &entries)?;
        self.remove_at(&target, remover.row)?;
        for (link, block) in keys {
            self.key_goes(link, true, block)?;
        }
        self.emit(found(1))?;
        self.here(gone)?;
        self.emit(I::Return)
    }

    fn link(&self, place: usize) -> Result<&'a Link> {
        let link = self.resolved.links.get(place);
        link.ok_or_else(|| internal("a foreign key"))
    }

    fn key_failure(&mut self) -> Result<()> {
        let failure = count(self.program.failures.len())?;
        self.program.failures.push(Constraint {
            kind: ConstraintKind::ForeignKey,
            table: Box::default(),
            columns: Vec::new(),
            name: None,
            undoes: Undoes::Statement,
        });
        self.emit(I::Fail { failure })
    }

    /// Notes the keys of a row that others can refer to, before it goes or, if some
    /// columns are `changed`, gets another. There is room for the new one behind each.
    fn old_keys(
        &mut self,
        target: &Target<'a>,
        env: usize,
        changed: Option<&BTreeSet<usize>>,
    ) -> Result<Vec<(usize, Register)>> {
        let mut keys = Vec::new();
        for (place, link) in self.resolved.links.iter().enumerate() {
            let about = match changed {
                None => link.deletes,
                Some(changed) => {
                    let mut columns = link.columns.iter();
                    link.updates && columns.any(|(_, column)| changed.contains(column))
                }
            };
            if !about || link.parent.name != target.table.name {
                continue;
            }
            let block = self.take(link.columns.len().saturating_mul(2))?;
            for ((_, column), to) in link.columns.iter().zip(block..) {
                self.in_env(env, |own| own.column((target.own.row, *column), None, to))?;
            }
            keys.push((place, block));
        }
        Ok(keys)
    }

    /// Does what a foreign key asks for when a key is there no more. The new one stands
    /// behind it, if there is one.
    fn key_goes(&mut self, place: usize, deletes: bool, old: Register) -> Result<()> {
        let link = self.link(place)?;
        let width = link.columns.len();
        let nothing = self.label()?;
        for value in (old..).take(width) {
            self.emit(I::JumpIfNull { value, at: nothing })?;
        }
        if !deletes {
            let same = self.same_key(place, old, old.saturating_add(count(width)?))?;
            self.emit(I::JumpIf {
                value: same,
                at: nothing,
            })?;
        }
        match action(link, deletes) {
            Action::NoAction | Action::Restrict => {
                let there = self.has_children(place, old)?;
                self.emit(I::JumpUnless {
                    value: there,
                    at: nothing,
                })?;
                if action(link, deletes) == Action::NoAction {
                    self.emit(I::NoteKey {
                        link: count(place)?,
                        first: old,
                    })?;
                } else {
                    self.key_failure()?;
                }
            }
            // Only an update that puts back what an action changed comes here.
            _ if !acts(link, deletes) => {}
            _ => {
                if can_fail(link, deletes) {
                    // It may leave a row alone, or stop before it is done.
                    let there = self.has_children(place, old)?;
                    self.emit(I::JumpUnless {
                        value: there,
                        at: nothing,
                    })?;
                    self.emit(I::NoteKey {
                        link: count(place)?,
                        first: old,
                    })?;
                }
                self.run_program(Called::Key(place, deletes), old, nothing)?;
            }
        }
        self.here(nothing)
    }

    /// Says in the register returned whether rows refer to a key.
    fn has_children(&mut self, link: usize, key: Register) -> Result<Register> {
        let children = match self.children.get(&link) {
            Some(children) => *children,
            None => {
                let children = Children {
                    label: self.label()?,
                    row: self.fixed(self.link(link)?.parent.columns.len())?,
                    there: self.fixed(1)?,
                };
                self.children.insert(link, children);
                self.routines.push(Routine::Children(link));
                children
            }
        };
        self.parent_row(link, key, children.row)?;
        self.emit(I::Enter { at: children.label })?;
        Ok(children.there)
    }

    /// Puts a key into a row of the parent.
    fn parent_row(&mut self, link: usize, key: Register, row: Register) -> Result<()> {
        let columns = &self.link(link)?.columns;
        for ((_, column), from) in columns.iter().zip(key..) {
            let to = row.saturating_add(count(*column)?);
            self.emit(I::Copy { from, to })?;
        }
        Ok(())
    }

    /// Goes through the rows that refer to a key, which stands in a row of the parent.
    fn each_child(
        &mut self,
        place: usize,
        row: Register,
        act: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let link = self.link(place)?;
        let scans = self.scans;
        let select = scans.children.get(place);
        let select = select.ok_or_else(|| internal("a foreign key"))?;
        let list = count(self.program.lists.len())?;
        self.program.lists.push(Vec::new());
        let mut env = Env::default();
        env.stored
            .insert(link.row, RowsOf::Registers { first: row, list });
        let env = self.new_env(env);
        self.in_env(env, |own| {
            let done = own.label()?;
            let mut out = Output::none(done);
            let opened = own.open(select, &[], &mut out, done)?;
            own.is_child(place, row, opened.next)?;
            act(own, done)?;
            own.end(opened)?;
            own.here(done)
        })
    }

    /// Goes on with the next row if this one does not refer to the key. That is found
    /// with the types of both columns, but the parent alone says what is equal: 1.0 is
    /// '1' for a column of reals, and no key of that in one without a type.
    fn is_child(&mut self, place: usize, row: Register, next: Label) -> Result<()> {
        let link = self.link(place)?;
        if alike(link) {
            return Ok(());
        }
        let width = link.columns.len();
        let (key, own) = (self.take(width)?, self.take(width)?);
        for (((from, to), key), own) in link.columns.iter().zip(key..).zip(own..) {
            self.emit(I::Copy {
                from: row.saturating_add(count(*to)?),
                to: key,
            })?;
            self.column((link.children, *from), None, own)?;
        }
        let own = self.as_parent(place, own)?;
        let same = self.same_key(place, key, own)?;
        self.emit(I::JumpUnless {
            value: same,
            at: next,
        })
    }

    /// Says in the register returned whether two keys are equal for the parent.
    fn same_key(&mut self, place: usize, left: Register, right: Register) -> Result<Register> {
        let link = self.link(place)?;
        let how = link.columns.iter().map(|(_, column)| {
            let own = link.parent.columns.get(*column);
            let name = own.and_then(|own| own.collation.as_deref());
            crate::resolved::Comparison {
                collation: name.and_then(collation).unwrap_or_default(),
                ..PLAIN
            }
        });
        let how = how.collect();
        let comparison = count(self.program.comparisons.len())?;
        self.program.comparisons.push(how);
        let same = self.take(1)?;
        self.emit(I::CompareRows {
            operator: Binary::Is,
            how: comparison,
            left,
            right,
            to: same,
        })?;
        Ok(same)
    }

    /// Writes the routine of [`Children`].
    pub(super) fn children_routine(&mut self, link: usize) -> Result<()> {
        let children = self.children.get(&link).copied();
        let children = children.ok_or_else(|| internal("a routine"))?;
        self.here(children.label)?;
        let there = |value| I::Integer {
            value,
            to: children.there,
        };
        self.emit(there(0))?;
        self.each_child(link, children.row, |own, done| {
            own.emit(there(1))?;
            own.emit(I::Jump { at: done })
        })?;
        self.emit(I::Return)
    }

    /// A key of the child as the parent would have it.
    fn as_parent(&mut self, link: usize, key: Register) -> Result<Register> {
        let link = self.link(link)?;
        let converted = self.take(link.columns.len())?;
        for (((_, column), from), to) in link.columns.iter().zip(key..).zip(converted..) {
            self.emit(I::Copy { from, to })?;
            let column = link.parent.columns.get(*column);
            let affinity = match column.map(|column| column.affinity) {
                None => Affinity::Blob,
                // An integer that no real number is equal to stays what it is.
                Some(Affinity::Real) => Affinity::Numeric,
                Some(affinity) => affinity,
            };
            if affinity != Affinity::Blob {
                self.emit(I::Convert {
                    value: to,
                    affinity,
                })?;
            }
        }
        Ok(converted)
    }

    /// Jumps if the parent has a key.
    fn has_parent(&mut self, link: usize, key: Register, at: Label) -> Result<()> {
        let link = self.link(link)?;
        let parent = &link.parent;
        match link.to {
            Unique::Rowid => self.emit(I::RowTaken {
                root: parent
                    .root
                    .ok_or_else(|| internal("a table that is not stored"))?,
                value: key,
                at,
            }),
            Unique::Index(place) => {
                let index = parent.indexes.get(place);
                let index = index.ok_or_else(|| internal("an index"))?;
                for part in &index.parts {
                    if let Some(name) = &part.collation
                        && collation(name).is_none()
                    {
                        return Err(unknown_collation(name).into());
                    }
                }
                let parts = index.parts.iter().take(index.key).map(key_order);
                let of = self.key((key..).zip(parts).collect())?;
                let places = count(self.program.places.len())?;
                self.program.places.push(Vec::new());
                self.emit(I::EntryTaken {
                    root: index
                        .root
                        .ok_or_else(|| internal("an index that is not stored"))?,
                    key: of,
                    places,
                    first: key,
                    at,
                })
            }
        }
    }

    /// Notes the foreign keys of a new row that have no parent.
    fn has_new_keys(
        &mut self,
        target: &Target<'a>,
        new: New,
        changed: Option<&BTreeSet<usize>>,
    ) -> Result<()> {
        for (place, link) in self.resolved.links.iter().enumerate() {
            let mut columns = link.columns.iter();
            let about =
                changed.is_none_or(|changed| columns.any(|(column, _)| changed.contains(column)));
            if !link.checked || !about || link.child.name != target.table.name {
                continue;
            }
            let fine = self.label()?;
            let key = self.take(link.columns.len())?;
            for ((column, _), to) in link.columns.iter().zip(key..) {
                let from = new.first.saturating_add(count(*column)?);
                self.emit(I::Copy { from, to })?;
                self.emit(I::JumpIfNull {
                    value: to,
                    at: fine,
                })?;
            }
            let converted = self.as_parent(place, key)?;
            self.has_parent(place, converted, fine)?;
            self.emit(I::NoteKey {
                link: count(place)?,
                first: key,
            })?;
            self.here(fine)?;
        }
        Ok(())
    }

    /// The program that does what a foreign key asks for. It gets the old key and, if
    /// that only changes, the new one.
    fn act(&mut self, place: usize, deletes: bool) -> Result<()> {
        let link = self.link(place)?;
        let width = link.columns.len();
        let key = self.take(width.saturating_mul(if deletes { 1 } else { 2 }))?;
        self.program.arguments = self.next;
        let child = self.target(&link.child)?;
        let store = count(self.program.stores.len())?;
        self.program.stores.push(count(child.width())?);
        let row = self.take(child.width())?;
        let parent = self.take(link.parent.columns.len())?;
        self.parent_row(place, key, parent)?;
        self.each_child(place, parent, |own, _| {
            own.place_of(&child, link.children, row)?;
            own.emit(I::Put { store, first: row })
        })?;
        let top = self.loop_over(store, row)?;
        let how = How {
            conflict: Some(Conflict::Abort),
            fired: if deletes {
                &link.on_delete
            } else {
                &link.on_update
            },
            replaced: &[],
            upserts: None,
            next: top,
        };
        if deletes && action(link, true) == Action::Cascade {
            self.delete(&child, row, how)?;
        } else {
            let does = action(link, deletes);
            self.follow(&child, link, (row, key), does, how)?;
        }
        self.over(top)?;
        self.emit(I::Counted)
    }

    /// Changes the foreign key of a row as its parent's did.
    fn follow(
        &mut self,
        child: &Target<'a>,
        link: &'a Link,
        (row, key): (Register, Register),
        action: Action,
        how: How<'a>,
    ) -> Result<()> {
        let next = how.next;
        let (_, env) = self.opened(child, &[], row, next)?;
        let width = count(link.columns.len())?;
        let values = child.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        let mut given = Vec::with_capacity(link.columns.len());
        for ((column, _), new) in link.columns.iter().zip(key.saturating_add(width)..) {
            let own = child.table.columns.get(*column);
            if let Some(own) = own.filter(|own| own.generated.is_some()) {
                let why = format!(
                    "a foreign key cannot change the generated column {}.{}",
                    child.table.name, own.name
                );
                let constant = self.constant(OwnedValue::Text(why.into_bytes().into()))?;
                let message = self.take(1)?;
                self.emit(I::Constant {
                    constant,
                    to: message,
                })?;
                return self.emit(I::Raise {
                    message,
                    undoes: Undoes::Statement,
                });
            }
            let default = values.defaults.get(*column).copied().flatten();
            let from = match (action, default) {
                (Action::Cascade, _) => new,
                (Action::SetDefault, Some(default)) => {
                    let to = self.take(1)?;
                    self.value(default, to)?;
                    to
                }
                _ => {
                    let (to, constant) = (self.take(1)?, self.constant(OwnedValue::Null)?);
                    self.emit(I::Constant { constant, to })?;
                    to
                }
            };
            let numbered = child.table.rowid_column == Some(*column);
            let field = if numbered {
                Field::Rowid
            } else {
                Field::Column(*column)
            };
            given.push((field, from));
        }
        self.update(child, env, row, &given, how)
    }

    /// Whether some foreign keys are checked when the statement ends.
    fn has_checks(&self) -> bool {
        let mut links = self.resolved.links.iter();
        links.any(|link| can_break(link) && !link.deferred)
    }

    /// Looks again at the foreign keys that had no parent, now that all is done.
    fn check_keys(&mut self) -> Result<()> {
        match self.checks()? {
            Some(at) => self.emit(I::Enter { at }),
            None => Ok(()),
        }
    }

    /// The routine that does so, if there is something to check.
    fn checks(&mut self) -> Result<Option<Label>> {
        if self.checks.is_none() && self.has_checks() {
            self.checks = Some(self.label()?);
            self.routines.push(Routine::Checks);
        }
        Ok(self.checks)
    }

    /// Writes the routine that does so.
    pub(super) fn checks_routine(&mut self) -> Result<()> {
        let label = self.checks.ok_or_else(|| internal("a routine"))?;
        self.here(label)?;
        for (place, link) in self.resolved.links.iter().enumerate() {
            if link.deferred || !can_break(link) {
                continue;
            }
            let (again, one, end) = (self.label()?, self.label()?, self.label()?);
            let key = self.take(link.columns.len())?;
            self.here(again)?;
            self.emit(I::NextKey {
                link: count(place)?,
                first: key,
                at: one,
            })?;
            self.emit(I::Jump { at: end })?;
            self.here(one)?;
            self.must_have_parent(place, key, again)?;
            self.here(end)?;
        }
        self.emit(I::Return)
    }

    /// Fails for a constraint. If the rows before this one stay, they must not break a
    /// foreign key either.
    fn refuse(&mut self, failure: u32, conflict: Conflict) -> Result<()> {
        if conflict == Conflict::Fail {
            self.check_keys()?;
        }
        self.emit(I::Fail { failure })
    }
}
