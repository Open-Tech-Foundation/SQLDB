//! `INSERT`, `UPDATE` and `DELETE`.
//!
//! `UPDATE` and `DELETE` first find all their rows and note where these are, and only
//! then change them, so they never meet a row they changed. What a query in the
//! statement reads is read before anything changes too, if it is of a table that does.
//!
//! What foreign keys do to other rows is put in a queue for each, which is emptied
//! after each row of the statement. So one that leads to itself is a loop and no
//! recursion. A key that finds no parent is noted, and looked at again when the
//! statement or the transaction ends, as it may have one by then.

use std::collections::BTreeSet;
use std::sync::Arc;

use otf_sqldb_format::PageNumber;
use otf_sqldb_syntax::{Action, Binary, Conflict};

use super::{
    Compiler, Env, Inspection, Label, Output, Routine, RowsOf, Stored, Use, count, default,
    internal, key_order, layout, unsupported,
};
use crate::affinity::Affinity;
use crate::error::{Constraint, ConstraintKind, Result, Undoes};
use crate::program::{
    CursorId, Instruction as I, KeyOrder, Later, Part, Register, Shape, ShapeColumn,
};
use crate::resolve::replaces;
use crate::resolved::{
    ExprId, Field, Item, Join, Link, Resolved, Returning, Select, SourceId, SourceKind, TableExprs,
    Unique, WriteId, WriteKind, collation, unknown_collation,
};
use crate::sort::SortOrder;
use crate::table::{Table, folded, same_name};
use crate::value::{OwnedValue, PLAIN};

/// Queries that a statement needs but nobody wrote.
#[derive(Default)]
pub(super) struct Scans {
    /// Finds the rows that are updated or deleted.
    rows: Select,
    /// For each foreign key, finds the rows that refer to one.
    children: Vec<Select>,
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
            rows,
            children: Vec::new(),
        }
    }

    /// Goes through the rows that have a foreign key.
    pub(super) fn of_children(resolved: &Resolved) -> Self {
        let children = resolved.links.iter().map(|link| Select {
            from: vec![over(link.children, Vec::new())],
            ..Select::default()
        });
        Self {
            rows: Select::default(),
            children: children.collect(),
        }
    }

    pub(super) fn new(resolved: &Resolved) -> Self {
        let mut rows = Select::default();
        if let Some(write) = resolved.root_write.map(|id| resolved.write(id)) {
            rows.from.push(over(write.target, Vec::new()));
            match &write.kind {
                WriteKind::Insert { .. } => {}
                WriteKind::Update { from, filter, .. } => {
                    rows.from.extend(from.iter().cloned());
                    rows.filter = *filter;
                }
                WriteKind::Delete { filter } => rows.filter = *filter,
            }
        }
        let children = resolved.links.iter().map(|link| Select {
            from: vec![over(link.children, link.same.clone())],
            ..Select::default()
        });
        Self {
            rows,
            children: children.collect(),
        }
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
struct How {
    /// What `OR` says.
    conflict: Option<Conflict>,
    /// Where to go on with the next row.
    next: Label,
    /// Whether rows count as changed.
    counted: bool,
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
    let by = |deletes: bool, can: bool| can && action(link, deletes) == Action::NoAction;
    link.checked || by(true, link.deletes) || by(false, link.updates)
}

impl<'a> Compiler<'a> {
    pub(super) fn write(&mut self, id: WriteId) -> Result<()> {
        let resolved = self.resolved;
        let write = resolved.write(id);
        let SourceKind::Table(table) = &resolved.source(write.target).kind else {
            return Err(unsupported("writing to views, for now"));
        };
        if !write.triggers.is_empty() {
            return Err(unsupported("triggers, for now"));
        }
        self.program.writes = true;
        let target = self.target(table)?;
        if let Some(Returning { row, columns, .. }) = &write.returning {
            let store = count(self.program.stores.len())?;
            self.program.stores.push(count(columns.len())?);
            self.program.columns = resolved.names().to_vec();
            self.program.first = self.take(columns.len())?;
            self.returning = Some((*row, columns, store));
        }
        for (place, link) in resolved.links.iter().enumerate() {
            if can_break(link) {
                let set = self.plain_set(link.columns.len())?;
                self.pending.insert(place, set);
                if link.deferred {
                    self.program.later.push(Later {
                        set,
                        child: link.child.name.clone(),
                        key: link.key,
                        parent: Arc::clone(&link.parent),
                    });
                }
            }
        }
        match &write.kind {
            WriteKind::Insert {
                fields,
                rows,
                upserts,
                ..
            } => {
                if !upserts.is_empty() {
                    return Err(unsupported("ON CONFLICT … DO, for now"));
                }
                self.insert(&target, write.target, fields, *rows, write.conflict)?;
            }
            WriteKind::Update { set, from, .. } => {
                let how = |next| How {
                    conflict: write.conflict,
                    next,
                    counted: true,
                };
                let before = !from.is_empty() || self.reads_what_it_writes(write.target, table);
                let widths: Vec<_> = set.iter().map(|set| resolved.width(set.value)).collect();
                let values = if before { widths.iter().sum() } else { 0 };
                let (row, top) = self.find_rows(&target, write.target, values, |own, mut to| {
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
                self.over(top)?;
            }
            WriteKind::Delete { filter } => {
                let all = filter.is_none() && write.returning.is_none();
                if all && !resolved.links.iter().any(|link| link.deletes) {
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
                let (row, top) = self.find_rows(&target, write.target, 0, |_, _| Ok(()))?;
                let old = match self.returning {
                    Some(_) => Some(self.old_row(&target, row, top)?),
                    None => None,
                };
                let found = self.remove(&target, row)?;
                self.emit(I::JumpUnless {
                    value: found,
                    at: top,
                })?;
                self.emit(I::Changed { inserted: None })?;
                self.drain()?;
                if let Some(old) = old {
                    self.show(old)?;
                }
                self.over(top)?;
            }
        }
        self.check_keys()?;
        let Some((_, _, store)) = self.returning else {
            return Ok(());
        };
        let top = self.loop_over(store, self.program.first)?;
        self.emit(I::Row)?;
        self.over(top)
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
        for (column, to) in (0..target.table.columns.len()).zip(old.first..) {
            self.in_env(env, |own| own.column((target.own.row, column), None, to))?;
        }
        Ok(old)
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
        let opened = self.open(&scans.rows, &[], &mut Output::none(done), done)?;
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
            next: opened.next,
            counted: false,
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
        let opened = self.open(&scans.rows, &[], &mut Output::none(done), done)?;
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
        if !self.link(link)?.orphan {
            let converted = self.as_parent(link, key)?;
            self.has_parent(link, converted, right)?;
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
        if table
            .columns
            .iter()
            .any(|column| column.generated.is_some())
        {
            return Err(unsupported("writing to generated columns, for now"));
        }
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
        })
    }

    /// Whether a query of the statement reads a table that it changes.
    fn reads_what_it_writes(&self, target: SourceId, table: &Table) -> bool {
        let resolved = self.resolved;
        let links = || resolved.links.iter();
        let changed = |name: &str| {
            let through = |link: &Link| {
                (acts(link, true) || acts(link, false)) && link.child.name.as_ref() == name
            };
            same_name(name, &table.name) || links().any(through)
        };
        // What `RETURNING` reads comes after the row is written.
        let shown = |id: SourceId| {
            let mut all = resolved
                .writes()
                .iter()
                .filter_map(|own| own.returning.as_ref());
            all.any(|own| (own.row..own.end).contains(&id))
        };
        let mut own: BTreeSet<_> = resolved.tables.iter().map(|table| table.row).collect();
        own.insert(target);
        own.extend(links().flat_map(|link| [link.children, link.of]));
        (0..)
            .map(SourceId)
            .zip(&resolved.sources)
            .any(|(id, source)| {
                matches!(&source.kind, SourceKind::Table(table) if changed(&table.name))
                    && !own.contains(&id)
                    && !shown(id)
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
        source: SourceId,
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
        let scans = self.scans;
        let several = scans.rows.from.len() > 1;
        let mut out = Output::none(done);
        let opened = self.open(&scans.rows, &[], &mut out, done)?;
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
        at: Label,
    ) -> Result<(CursorId, usize)> {
        let cursor = self.program.cursors;
        self.program.cursors = cursor.saturating_add(1);
        self.open_cursor(cursor, target.table)?;
        self.locate(target, cursor, row, at)?;
        let mut env = Env::default();
        for source in sources.iter().chain([&target.own.row]) {
            let list = count(self.program.lists.len())?;
            self.program.lists.push(Vec::new());
            let stored = Stored {
                cursor,
                table: target.table,
                own: Some(target.own),
                places: target.places.clone(),
                values: vec![None; target.places.len()],
                list,
            };
            env.stored.insert(*source, RowsOf::Table(stored));
        }
        Ok((cursor, self.new_env(env)))
    }

    fn locate(
        &mut self,
        target: &Target<'a>,
        cursor: CursorId,
        row: Register,
        at: Label,
    ) -> Result<()> {
        match self.row_key(target, row)? {
            Some(key) => self.emit(I::LocateKey { cursor, key, at }),
            None => self.emit(I::Locate {
                cursor,
                value: row,
                at,
            }),
        }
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
        how: How,
    ) -> Result<()> {
        let table = target.table;
        let values = target.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        // Those that take their default for `NULL` are checked last, as in SQLite.
        let (mut first, mut last) = (Vec::new(), Vec::new());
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
                last.push((column, value, Conflict::Abort));
            } else {
                // Without a default there is nothing to replace it with.
                let conflict = conflict.filter(|conflict| *conflict != Conflict::Replace);
                first.push((column, value, conflict.unwrap_or(Conflict::Abort)));
            }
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
        self.conform(target, new)?;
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

    fn conform(&mut self, target: &Target<'a>, new: New) -> Result<()> {
        let table = target.table;
        let columns = table.columns.iter().enumerate().map(|(place, column)| {
            let numbered = table.rowid_column == Some(place);
            (!numbered).then(|| ShapeColumn {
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
            first: new.first,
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
        how: How,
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
        let mut order: Vec<Option<usize>> = indexes.into_iter().map(Some).collect();
        if target.key.is_none() && moves {
            let last = how.conflict.is_none() && table.rowid_conflict == Some(Conflict::Replace);
            order.insert(if last { order.len() } else { 0 }, None);
        }
        let mut replaced = false;
        for unique in order {
            let (hit, free) = (self.label()?, self.label()?);
            let width = target.width();
            let row = self.take(width)?;
            let own = match unique {
                None => {
                    let value = new.rowid.ok_or_else(|| internal("a row number"))?;
                    self.emit(I::RowTaken {
                        root: target.root,
                        value,
                        at: hit,
                    })?;
                    table.rowid_conflict
                }
                Some(index) => {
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
            if let (None, Some(from)) = (unique, new.rowid) {
                self.emit(I::Copy { from, to: row })?;
            }
            if let Some((old, _)) = old {
                let same = self.same_row(target, row, old)?;
                self.emit(I::JumpIf {
                    value: same,
                    at: free,
                })?;
            }
            match how.conflict.or(own).unwrap_or(Conflict::Abort) {
                Conflict::Ignore => self.emit(I::Jump { at: how.next })?,
                Conflict::Replace => {
                    self.remove(target, row)?;
                    // Its foreign keys act before anything else is looked at.
                    self.drain()?;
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

    fn unique_failure(
        &mut self,
        target: &Target<'a>,
        unique: Option<usize>,
        conflict: Conflict,
    ) -> Result<u32> {
        let table = target.table;
        let name = |column: usize| table.columns.get(column).map(|column| column.name.clone());
        let Some(index) = unique else {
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
        source: SourceId,
        fields: &[Option<Field>],
        rows: Option<crate::resolved::QueryId>,
        conflict: Option<Conflict>,
    ) -> Result<()> {
        let table = target.table;
        let sequence = match self.resolved.sequence.filter(|_| table.autoincrement) {
            Some(root) => {
                let name = self.constant(OwnedValue::text(&table.name))?;
                let (value, row) = (self.take(1)?, self.take(1)?);
                self.emit(I::SequenceRead {
                    root,
                    table: name,
                    to: value,
                    row,
                })?;
                Some((root, name, value, row))
            }
            None => None,
        };
        // `DEFAULT VALUES` gives nothing.
        let fields = if rows.is_some() { fields } else { &[] };
        let given = self.take(fields.len())?;
        let (top, next, done) = (self.label()?, self.label()?, self.label()?);
        match rows {
            None => {}
            Some(query) if self.reads_what_it_writes(source, table) => {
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
            Some(query) => {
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
        let find = |field: Field| {
            let place = fields.iter().position(|own| *own == Some(field));
            place.map(|place| count(place).map(|place| given.saturating_add(place)))
        };
        let new = self.new_row(target)?;
        let numbered = find(Field::Rowid).transpose()?;
        if let Some(rowid) = new.rowid {
            let ready = self.label()?;
            if let Some(from) = numbered {
                let none = self.label()?;
                self.emit(I::Copy { from, to: rowid })?;
                self.emit(I::JumpIfNull {
                    value: rowid,
                    at: none,
                })?;
                self.emit(I::WholeNumber { value: rowid })?;
                self.emit(I::Jump { at: ready })?;
                self.here(none)?;
            }
            self.emit(I::NewRow {
                root: target.root,
                least: sequence.map(|(_, _, value, _)| value),
                to: rowid,
            })?;
            self.here(ready)?;
            if let Some((_, _, value, _)) = sequence {
                self.emit(I::Raise { value, by: rowid })?;
            }
        }
        let values = target.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        for (column, to) in (0..table.columns.len()).zip(new.first..) {
            if let (true, Some(from)) = (table.rowid_column == Some(column), new.rowid) {
                self.emit(I::Copy { from, to })?;
            } else if let Some(from) = find(Field::Column(column)).transpose()? {
                self.emit(I::Copy { from, to })?;
            } else if let Some(default) = values.defaults.get(column).copied().flatten() {
                self.value(default, to)?;
            } else {
                let constant = self.constant(OwnedValue::Null)?;
                self.emit(I::Constant { constant, to })?;
            }
        }
        let how = How {
            conflict,
            next,
            counted: true,
        };
        self.check_row(target, new, None, how)?;
        let entries = self.entries(target, new.env, &target.indexes())?;
        let replaced = self.check_unique(target, new, &entries, None, how)?;
        if replaced && self.affects_itself(target) {
            // What was free may be taken now.
            let how = How {
                conflict: Some(Conflict::Abort),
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
        self.here(next)?;
        if rows.is_some() {
            self.emit(I::Jump { at: top })?;
        }
        self.here(done)?;
        if let Some((root, name, value, row)) = sequence {
            self.emit(I::SequenceWrite {
                root,
                table: name,
                value,
                row,
            })?;
        }
        Ok(())
    }

    /// Whether a foreign key can change rows of a table when others of it go.
    fn affects_itself(&self, target: &Target<'a>) -> bool {
        let mut links = self.resolved.links.iter();
        links.any(|link| {
            (acts(link, true) || acts(link, false)) && link.child.name == target.table.name
        })
    }

    /// Changes the row at `row`, which a cursor is on, to have the given values.
    fn update(
        &mut self,
        target: &Target<'a>,
        env: usize,
        row: Register,
        given: &[(Field, Register)],
        how: How,
    ) -> Result<()> {
        let table = target.table;
        let mut changed = BTreeSet::new();
        for (field, _) in given {
            changed.extend(match field {
                Field::Column(column) => Some(*column),
                Field::Rowid => table.rowid_column,
            });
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
        let mut indexes = target.indexes();
        let exprs = target.own.indexes.as_ref();
        // Rows that are replaced can change this one through a foreign key. Then all of
        // it is written, and what was there is only known after that.
        let unsure = replaces(table, how.conflict) && self.affects_itself(target);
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
        let old = Some((row, moves));
        self.check_unique(target, new, &entries, old, how)?;
        if unsure {
            let again = How {
                conflict: Some(Conflict::Abort),
                ..how
            };
            self.check_unique(target, new, &entries, old, again)?;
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
        if how.counted {
            self.emit(I::Changed { inserted: None })?;
            // In the queue itself the next one comes anyway.
            self.drain()?;
            self.show(new)?;
        }
        Ok(())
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
                left: old,
                right: old.saturating_add(count(width)?),
                to: same,
            })?;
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
                match self.pending.get(&place).copied() {
                    Some(set) if action(link, deletes) == Action::NoAction => {
                        self.emit(I::SetAdd { set, first: old })?;
                    }
                    _ => self.key_failure()?,
                }
            }
            _ => {
                let set = self.queue(place, deletes)?;
                self.emit(I::SetAdd { set, first: old })?;
            }
        }
        self.here(nothing)
    }

    /// The set of the keys that are gone, for which something is still to be done.
    fn queue(&mut self, link: usize, deletes: bool) -> Result<u32> {
        if let Some(set) = self.queues.get(&(link, deletes)) {
            return Ok(*set);
        }
        let width = self.link(link)?.columns.len();
        let set = self.plain_set(width.saturating_mul(if deletes { 1 } else { 2 }))?;
        self.queues.insert((link, deletes), set);
        Ok(set)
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
            act(own, done)?;
            own.end(opened)?;
            own.here(done)
        })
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
            let affinity = column.map_or(Affinity::Blob, |column| column.affinity);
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
            let set = self.pending.get(&place).copied();
            let set = set.ok_or_else(|| internal("a foreign key"))?;
            self.emit(I::SetAdd { set, first: key })?;
            self.here(fine)?;
        }
        Ok(())
    }

    /// Does what is in the queues.
    fn drain(&mut self) -> Result<()> {
        let mut links = self.resolved.links.iter();
        if !links.any(|link| acts(link, true) || acts(link, false)) {
            return Ok(());
        }
        let label = match self.drain {
            Some(label) => label,
            None => {
                let label = self.label()?;
                self.drain = Some(label);
                self.routines.push(Routine::Drain);
                label
            }
        };
        self.emit(I::Enter { at: label })
    }

    /// Writes the routine that does so.
    pub(super) fn drain_routine(&mut self) -> Result<()> {
        let start = self.drain.ok_or_else(|| internal("a routine"))?;
        self.here(start)?;
        let mut handlers = Vec::new();
        for (place, link) in self.resolved.links.iter().enumerate() {
            for deletes in [true, false] {
                if !acts(link, deletes) {
                    continue;
                }
                let set = self.queue(place, deletes)?;
                let key = self.take(link.columns.len().saturating_mul(2))?;
                let label = self.label()?;
                self.emit(I::SetNext {
                    set,
                    first: key,
                    at: label,
                })?;
                handlers.push((place, link, deletes, key, label));
            }
        }
        self.emit(I::Return)?;
        for (place, link, deletes, key, label) in handlers {
            self.here(label)?;
            let child = self.target(&link.child)?;
            let width = child.width();
            let store = count(self.program.stores.len())?;
            self.program.stores.push(count(width)?);
            self.emit(I::Drop { store })?;
            let row = self.take(width)?;
            let parent = self.take(link.parent.columns.len())?;
            self.parent_row(place, key, parent)?;
            self.each_child(place, parent, |own, _| {
                own.place_of(&child, link.children, row)?;
                own.emit(I::Put { store, first: row })
            })?;
            let top = self.loop_over(store, row)?;
            if deletes && action(link, true) == Action::Cascade {
                self.remove(&child, row)?;
            } else {
                self.follow(&child, link, (row, key), action(link, deletes), top)?;
            }
            self.over(top)?;
            self.emit(I::Jump { at: start })?;
        }
        Ok(())
    }

    /// Changes the foreign key of a row as its parent's did.
    fn follow(
        &mut self,
        child: &Target<'a>,
        link: &'a Link,
        (row, key): (Register, Register),
        action: Action,
        next: Label,
    ) -> Result<()> {
        let (_, env) = self.opened(child, &[], row, next)?;
        let width = count(link.columns.len())?;
        let values = child.own.values.as_ref();
        let values = values.ok_or_else(|| internal("the values of a table"))?;
        let mut given = Vec::with_capacity(link.columns.len());
        for ((column, _), new) in link.columns.iter().zip(key.saturating_add(width)..) {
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
        let how = How {
            conflict: Some(Conflict::Abort),
            next,
            counted: false,
        };
        self.update(child, env, row, &given, how)
    }

    /// Whether some foreign keys are checked when the statement ends.
    fn has_checks(&self) -> bool {
        let mut pending = self.pending.keys();
        pending.any(|place| self.link(*place).is_ok_and(|link| !link.deferred))
    }

    /// Looks again at the foreign keys that had no parent, now that all is done.
    fn check_keys(&mut self) -> Result<()> {
        if self.has_checks() {
            let label = match self.checks {
                Some(label) => label,
                None => {
                    let label = self.label()?;
                    self.checks = Some(label);
                    self.routines.push(Routine::Checks);
                    label
                }
            };
            self.emit(I::Enter { at: label })?;
        }
        Ok(())
    }

    /// Writes the routine that does so.
    pub(super) fn checks_routine(&mut self) -> Result<()> {
        let label = self.checks.ok_or_else(|| internal("a routine"))?;
        self.here(label)?;
        let pending: Vec<_> = self.pending.iter().map(|own| (*own.0, *own.1)).collect();
        for (place, set) in pending {
            let link = self.link(place)?;
            if link.deferred {
                continue;
            }
            let (again, one, end) = (self.label()?, self.label()?, self.label()?);
            let key = self.take(link.columns.len())?;
            self.here(again)?;
            self.emit(I::SetNext {
                set,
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
