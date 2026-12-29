//! Queries: their parts and how they are put together, their order, and their groups.

use std::rc::Rc;

use otf_sqldb_syntax::{Binary, Compound};

use super::{Compiler, Label, Output, Routine, Sink, SortKey, Use, count, internal, unsupported};
use crate::access;
use crate::affinity::Affinity;
use crate::aggregate::{Aggregate, Function, Grouping};
use crate::error::Result;
use crate::program::{Instruction, Register, SetOf};
use crate::resolved::{
    Expr, ExprId, Item, Key, Part, Query, QueryId, Select, SourceId, SourceKind,
};
use crate::sort::{SortOrder, Sorting};
use crate::value::PLAIN;

/// A routine that was asked for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Called {
    pub label: Label,
    /// Its set or store, or the first register of its result.
    pub place: u32,
}

/// What a part of a query does with the rows of those before it.
#[derive(Debug, Clone, Copy)]
enum Step {
    Add(u32),
    /// Adds only what is not there.
    Fresh(u32),
    Keep {
        from: u32,
        to: u32,
    },
    Remove(u32),
}

type Parts<'a> = &'a [(Option<Compound>, Part)];

impl<'a> Compiler<'a> {
    /// The routine that finds the rows of a query, for this use of them. One that does
    /// not depend on rows further out does so only once.
    pub(super) fn routine(&mut self, query: QueryId, kind: Use) -> Result<Called> {
        let of = self.resolved.query(query);
        let env = if of.correlated { self.env } else { 0 };
        if let Some(called) = self.called.get(&(query, env, kind)) {
            return Ok(*called);
        }
        let label = self.label()?;
        let result = self.results.get(&query).copied();
        let ran = result.ok_or_else(|| internal("a query"))?;
        let first = ran.saturating_add(1);
        let (place, sink) = match kind {
            Use::Store => {
                let store = count(self.program.stores.len())?;
                self.program.stores.push(count(of.columns.len())?);
                (store, Sink::Store(store))
            }
            Use::Value => (first, Sink::First(first)),
            Use::Exists => (first, Sink::Exists(first)),
            Use::Set(value) => {
                let how = self.resolved.members(value, query)?;
                let orders = how.iter().map(|how| SortOrder::plain(how.collation));
                let set = self.set(orders.collect(), how.len())?;
                let adapt = how.iter().map(|how| how.affinity).collect();
                (set, Sink::Set { set, adapt })
            }
        };
        let called = Called { label, place };
        self.called.insert((query, env, kind), called);
        self.routines.push(Routine::Query {
            query,
            env,
            label,
            sink,
            ran: (!of.correlated).then_some(ran),
            routine: None,
        });
        Ok(called)
    }

    /// The start of a routine that gives a row each time it is asked, and then says
    /// that it `ended`.
    pub(super) fn coroutine(
        &mut self,
        query: QueryId,
        first: Register,
        routine: Register,
        ended: Register,
    ) -> Result<Label> {
        let label = self.label()?;
        self.routines.push(Routine::Query {
            query,
            env: self.env,
            label,
            sink: Sink::Yield { first, routine },
            ran: None,
            routine: Some((routine, ended)),
        });
        Ok(label)
    }

    /// Writes the routine of a query.
    pub(super) fn query_routine(
        &mut self,
        query: QueryId,
        label: Label,
        sink: Sink,
        ran: Option<Register>,
        routine: Option<(Register, Register)>,
    ) -> Result<()> {
        use Instruction as I;
        self.again = self.resolved.query(query).correlated;
        let end = self.label()?;
        self.here(label)?;
        if let Some(value) = ran {
            self.emit(I::JumpIf { value, at: end })?;
        }
        match &sink {
            Sink::Store(store) => self.emit(I::Drop { store: *store })?,
            Sink::Set { set, .. } => self.emit(I::Forget { set: *set })?,
            Sink::Exists(to) => self.emit(I::Integer { value: 0, to: *to })?,
            Sink::First(first) => {
                let constant = self.constant(crate::value::OwnedValue::Null)?;
                let width = self.resolved.query(query).columns.len();
                for to in (*first..).take(width) {
                    self.emit(I::Constant { constant, to })?;
                }
            }
            _ => {}
        }
        self.query(query, sink)?;
        if let Some((routine, ended)) = routine {
            self.emit(I::Integer {
                value: 1,
                to: ended,
            })?;
            let last = self.label()?;
            self.here(last)?;
            self.emit(I::Swap { routine })?;
            self.emit(I::Jump { at: last })?;
            return self.here(end);
        }
        if let Some(to) = ran {
            self.emit(I::Integer { value: 1, to })?;
        }
        self.here(end)?;
        self.emit(I::Return)
    }

    pub(super) fn set(&mut self, orders: Vec<SortOrder>, width: usize) -> Result<u32> {
        let set = count(self.program.sets.len())?;
        self.program.sets.push(SetOf {
            orders: orders.into(),
            width: count(width)?,
        });
        Ok(set)
    }

    /// A set for the rows of a query, compared as `UNION` does.
    fn set_of(&mut self, query: &Query) -> Result<u32> {
        let orders = query.columns.iter();
        let orders = orders.map(|column| SortOrder::plain(column.collation.unwrap_or_default()));
        let set = self.set(orders.collect(), query.columns.len())?;
        self.emit(Instruction::Forget { set })?;
        Ok(set)
    }

    pub(super) fn query(&mut self, id: QueryId, sink: Sink) -> Result<()> {
        let query = self.resolved.query(id);
        let end = self.label()?;
        let limit = match query.limit {
            Some(limit) => {
                let to = self.take(1)?;
                self.value(limit, to)?;
                self.emit(Instruction::WholeNumber { value: to })?;
                self.emit(Instruction::JumpUnless { value: to, at: end })?;
                Some(to)
            }
            None => None,
        };
        let offset = match query.offset {
            Some(offset) => {
                let to = self.take(1)?;
                self.value(offset, to)?;
                self.emit(Instruction::WholeNumber { value: to })?;
                Some(to)
            }
            None => None,
        };
        let mut order_by = Vec::new();
        for order in &query.order_by {
            let (key, collation) = match order.key {
                Key::Expr(expr) => (SortKey::Expr(expr), self.own_collation(expr)?),
                Key::Column(column, collation) => {
                    let own = query
                        .columns
                        .get(column)
                        .and_then(|column| column.collation);
                    let collation = collation.or(own).unwrap_or_default();
                    (SortKey::Column(column), collation)
                }
            };
            let order = SortOrder {
                collation,
                descending: order.descending,
                nulls_first: order.nulls_first,
            };
            order_by.push((key, order));
        }
        let mut out = Output {
            width: query.columns.len(),
            limit,
            offset,
            order_by,
            sink,
            ..Output::none(end)
        };
        // The result, and behind it what else it is sorted by.
        out.first = self.take(out.width.saturating_add(out.order_by.len()))?;
        if matches!(out.sink, Sink::Host) {
            self.program.first = out.first;
        }
        if let Some(recursive) = query.recursive {
            self.recursive(id, recursive, out)?;
            return self.here(end);
        }
        self.prepare_sorter(&mut out)?;
        // Whether an index can give the order is known only once the table is opened.
        let keys = |(key, _): &(SortKey, _)| matches!(key, SortKey::Expr(_));
        let single = match &query.parts[..] {
            [(_, Part::Select(select))] if !select.windows.is_empty() => false,
            [(_, Part::Select(select))] if select.grouped => self.in_order(select, &out)?,
            [(_, Part::Select(_))] => out.order_by.iter().all(keys),
            _ => false,
        };
        if !single {
            self.sorter(&mut out)?;
        }
        self.parts(query, &query.parts, &mut out)?;
        if let Some(sorter) = out.sorter {
            self.emit(Instruction::SortEnd { sorter })?;
            let (top, row) = (self.label()?, self.label()?);
            self.here(top)?;
            self.emit(Instruction::SortNext {
                sorter,
                first: out.first,
                at: row,
            })?;
            self.emit(Instruction::Jump { at: end })?;
            self.here(row)?;
            self.give(&out, top)?;
            self.emit(Instruction::Jump { at: top })?;
        }
        self.here(end)
    }

    /// Finds the rows of parts of a query, one part after the other. Those up to the
    /// last that is not added by `UNION ALL` have no row twice, so they are collected
    /// first.
    fn parts(&mut self, query: &'a Query, parts: Parts<'a>, out: &mut Output) -> Result<()> {
        let sets = parts
            .iter()
            .rposition(|(compound, _)| !matches!(compound, None | Some(Compound::UnionAll)));
        let (collected, rest) = parts.split_at(sets.map_or(0, |last| last.saturating_add(1)));
        let mut set = 0;
        for (place, (compound, part)) in collected.iter().enumerate() {
            // Of equal values, SQLite shows the first of what `EXCEPT` takes away from.
            let rest = collected.iter().skip(place.saturating_add(1));
            let mut rest = rest.filter_map(|(compound, _)| *compound);
            let next = rest.find(|compound| *compound != Compound::UnionAll);
            let first = next == Some(Compound::Except);
            let step = match compound {
                _ if place == 0 => {
                    set = self.set_of(query)?;
                    if first {
                        Step::Fresh(set)
                    } else {
                        Step::Add(set)
                    }
                }
                Some(Compound::UnionAll) if first => Step::Fresh(set),
                None | Some(Compound::Union | Compound::UnionAll) => Step::Add(set),
                Some(Compound::Except) => Step::Remove(set),
                Some(Compound::Intersect) => {
                    let from = std::mem::replace(&mut set, self.set_of(query)?);
                    Step::Keep { from, to: set }
                }
            };
            let done = self.label()?;
            let mut own = Output {
                first: self.take(out.width)?,
                width: out.width,
                sink: match step {
                    Step::Add(set) => Sink::Add(set),
                    Step::Fresh(set) => Sink::Fresh(set),
                    Step::Keep { from, to } => Sink::Keep { from, to },
                    Step::Remove(set) => Sink::Remove(set),
                },
                ..Output::none(done)
            };
            self.part(part, &mut own)?;
            self.here(done)?;
        }
        if !collected.is_empty() {
            self.program
                .plan
                .push("USE TEMP B-TREE FOR COMPOUND QUERY".to_owned());
            let (top, row, done) = (self.label()?, self.label()?, self.label()?);
            self.here(top)?;
            self.emit(Instruction::SetNext {
                set,
                first: out.first,
                at: row,
            })?;
            self.emit(Instruction::Jump { at: done })?;
            self.here(row)?;
            self.arrive(&[], out, top)?;
            self.emit(Instruction::Jump { at: top })?;
            self.here(done)?;
        }
        for (_, part) in rest {
            self.part(part, out)?;
        }
        Ok(())
    }

    fn part(&mut self, part: &'a Part, out: &mut Output) -> Result<()> {
        match part {
            Part::Values(rows) => {
                out.set = None;
                for row in rows {
                    let next = self.label()?;
                    self.row(row, out, next)?;
                    self.here(next)?;
                }
                Ok(())
            }
            Part::Select(select) => self.select(select, out),
        }
    }

    /// `WITH RECURSIVE`: rows wait in a queue. Each that is taken out belongs to the
    /// result, and those found from it are added.
    fn recursive(&mut self, id: QueryId, first: usize, mut out: Output) -> Result<()> {
        let query = self.resolved.query(id);
        let (setup, parts) = query
            .parts
            .split_at_checked(first)
            .ok_or_else(|| internal("a recursive query"))?;
        let distinct = matches!(query.parts.last(), Some((Some(Compound::Union), _)));
        let mut keys = Vec::new();
        let mut orders = Vec::new();
        for (key, order) in std::mem::take(&mut out.order_by) {
            let SortKey::Column(column) = key else {
                return Err(internal("the order of a recursive query"));
            };
            keys.push(count(column)?);
            orders.push(order);
        }
        // Of equal ones the first.
        orders.push(SortOrder::plain(PLAIN.collation));
        let before = orders.len();
        let set = self.set(orders, before.saturating_add(out.width))?;
        self.emit(Instruction::Forget { set })?;
        let seen = if distinct {
            Some(self.set_of(query)?)
        } else {
            None
        };
        let number = self.take(2)?;
        for (value, to) in [(0, number), (1, number.saturating_add(1))] {
            self.emit(Instruction::Integer { value, to })?;
        }
        let sink = Sink::Queue {
            set,
            seen,
            number,
            keys: keys.into(),
        };
        let done = self.label()?;
        let mut into = Output {
            first: self.take(out.width)?,
            width: out.width,
            sink,
            ..Output::none(done)
        };
        self.parts(query, setup, &mut into)?;
        self.here(done)?;
        let block = self.take(before.saturating_add(out.width))?;
        let current = block.saturating_add(count(before)?);
        let (top, row, more) = (self.label()?, self.label()?, self.label()?);
        self.here(top)?;
        self.emit(Instruction::SetNext {
            set,
            first: block,
            at: row,
        })?;
        self.emit(Instruction::Jump { at: out.end })?;
        self.here(row)?;
        for (from, to) in (current..).zip(out.first..).take(out.width) {
            self.emit(Instruction::Copy { from, to })?;
        }
        self.give(&out, more)?;
        self.here(more)?;
        let outside = self.env;
        self.nest();
        self.env_mut()?.recursive.insert(id, current);
        let again = std::mem::replace(&mut self.again, true);
        for (_, part) in parts {
            if let Part::Select(select) = part
                && select.grouped
            {
                let what = "recursive aggregate queries not supported";
                return Err(crate::error::invalid(what));
            }
            let done = self.label()?;
            into.end = done;
            self.part(part, &mut into)?;
            self.here(done)?;
        }
        self.again = again;
        self.env = outside;
        self.emit(Instruction::Jump { at: top })
    }

    /// The collation that an expression is sorted and grouped by.
    pub(super) fn own_collation(&self, expr: ExprId) -> Result<otf_sqldb_format::Collation> {
        self.narrow(expr)?;
        Ok(self.resolved.collation(expr)?.unwrap_or_default())
    }

    /// Makes what the rows of a query can be sorted with, if it has an order.
    fn prepare_sorter(&mut self, out: &mut Output) -> Result<()> {
        if out.order_by.is_empty() {
            return Ok(());
        }
        let mut by = Vec::new();
        for (place, (key, order)) in out.order_by.iter().enumerate() {
            let place = match key {
                SortKey::Column(column) => *column,
                SortKey::Expr(_) => out.width.saturating_add(place),
            };
            by.push((count(place)?, *order));
        }
        let sorter = count(self.program.sorters.len())?;
        self.program.sorters.push(Sorting {
            by,
            width: count(out.width.saturating_add(out.order_by.len()))?,
        });
        out.spare = Some(sorter);
        self.emit(Instruction::Sort {
            sorter,
            limit: out.limit,
            offset: out.offset,
        })
    }

    /// Lets the rows of a query be sorted, if it has an order.
    #[allow(clippy::unnecessary_wraps)]
    pub(super) fn sorter(&mut self, out: &mut Output) -> Result<()> {
        if let Some(sorter) = out.spare.take() {
            self.program
                .plan
                .push("USE TEMP B-TREE FOR ORDER BY".to_owned());
            out.sorter = Some(sorter);
        }
        Ok(())
    }

    /// Finds one row, and then goes on at `next`.
    pub(super) fn row(&mut self, values: &[ExprId], out: &Output, next: Label) -> Result<()> {
        let early = out.set.is_none() && out.sorter.is_none();
        if early && let Some(value) = out.offset {
            // It need not be calculated.
            self.emit(Instruction::Skip { value, at: next })?;
        }
        for (value, to) in values.iter().zip(out.first..) {
            self.narrow(*value)?;
            self.value(*value, to)?;
            // Outside a subquery JSON is a text, as in SQLite, but for a column that the
            // subquery only passes on.
            let inside = matches!(out.sink, Sink::Yield { .. } | Sink::First(_));
            let passed = matches!(
                self.resolved.expr(*value),
                Expr::Column(..) | Expr::Rowid(_) | Expr::Literal(_) | Expr::Parameter(_)
            );
            if inside && (!passed || out.set.is_some()) {
                self.emit(Instruction::Plain { value: to })?;
            }
        }
        if let Some(set) = out.set {
            let first = out.first;
            self.emit(if out.adjacent {
                Instruction::Repeats {
                    set,
                    first,
                    at: next,
                }
            } else {
                Instruction::Seen {
                    set,
                    first,
                    at: next,
                }
            })?;
        }
        if early {
            self.deliver(out, next)?;
            return self.counted(out);
        }
        self.arrive(values, out, next)
    }

    /// Sorts a row that is ready, or gives it.
    fn arrive(&mut self, values: &[ExprId], out: &Output, next: Label) -> Result<()> {
        let Some(sorter) = out.sorter else {
            return self.give(out, next);
        };
        let keys = out.first.saturating_add(count(out.width)?);
        for ((key, _), to) in out.order_by.iter().zip(keys..) {
            let SortKey::Expr(expr) = *key else {
                continue;
            };
            // Often it is a column of the result.
            let same = values
                .iter()
                .zip(out.first..)
                .find(|(value, _)| **value == expr);
            match same {
                Some((_, from)) => self.emit(Instruction::Copy { from, to })?,
                None => self.value(expr, to)?,
            }
        }
        self.emit(Instruction::SortAdd {
            sorter,
            first: out.first,
        })
    }

    /// Gives away the row that is ready, unless `OFFSET` skips it. If `LIMIT` is
    /// reached that was the last.
    fn give(&mut self, out: &Output, next: Label) -> Result<()> {
        if let Some(value) = out.offset {
            self.emit(Instruction::Skip { value, at: next })?;
        }
        self.deliver(out, next)?;
        self.counted(out)
    }

    fn counted(&mut self, out: &Output) -> Result<()> {
        match out.limit {
            Some(value) => self.emit(Instruction::Count { value, at: out.end }),
            None => Ok(()),
        }
    }

    /// Brings the row to where it goes.
    fn deliver(&mut self, out: &Output, next: Label) -> Result<()> {
        use Instruction as I;
        let first = out.first;
        match &out.sink {
            Sink::Host => self.emit(I::Row),
            Sink::Nowhere => Ok(()),
            Sink::Yield { first: to, routine } => {
                self.copy_row(first, *to, out.width)?;
                self.emit(I::Swap { routine: *routine })
            }
            Sink::Store(store) => self.emit(I::Put {
                store: *store,
                first,
            }),
            Sink::Set { set, adapt } => {
                for (value, affinity) in (first..).zip(adapt.iter()) {
                    self.adapt(value, *affinity)?;
                }
                self.emit(I::SetAdd { set: *set, first })
            }
            Sink::First(to) => {
                self.copy_row(first, *to, out.width)?;
                self.emit(I::Jump { at: out.end })
            }
            Sink::Exists(to) => {
                self.emit(I::Integer { value: 1, to: *to })?;
                self.emit(I::Jump { at: out.end })
            }
            Sink::Add(set) => self.emit(I::SetAdd { set: *set, first }),
            Sink::Fresh(set) => self.emit(I::Seen {
                set: *set,
                first,
                at: next,
            }),
            Sink::Remove(set) => self.emit(I::SetRemove { set: *set, first }),
            Sink::Keep { from, to } => {
                // SQLite shows the values of the left side.
                self.emit(I::SetMove {
                    from: *from,
                    set: *to,
                    first,
                })
            }
            Sink::Queue {
                set,
                seen,
                number,
                keys,
            } => {
                if let Some(set) = seen {
                    self.emit(I::Seen {
                        set: *set,
                        first,
                        at: next,
                    })?;
                }
                let before = self.next;
                let block = self.take(keys.len().saturating_add(1).saturating_add(out.width))?;
                for (column, to) in keys.iter().zip(block..) {
                    let from = first.saturating_add(*column);
                    self.emit(I::Copy { from, to })?;
                }
                self.emit(I::Calculate {
                    operator: Binary::Add,
                    left: *number,
                    right: number.saturating_add(1),
                    to: *number,
                })?;
                let to = block.saturating_add(count(keys.len())?);
                self.emit(I::Copy { from: *number, to })?;
                self.copy_row(first, to.saturating_add(1), out.width)?;
                self.emit(I::SetAdd {
                    set: *set,
                    first: block,
                })?;
                self.next = before;
                Ok(())
            }
        }
    }

    pub(super) fn copy_row(&mut self, from: Register, to: Register, width: usize) -> Result<()> {
        for (from, to) in (from..).zip(to..).take(width) {
            self.emit(Instruction::Copy { from, to })?;
        }
        Ok(())
    }

    fn select(&mut self, select: &'a Select, out: &mut Output) -> Result<()> {
        out.set = None;
        out.adjacent = false;
        out.together = false;
        let mut distinct = Vec::new();
        if select.distinct {
            let orders = select.columns.iter();
            let orders = orders.map(|column| Ok(SortOrder::plain(self.own_collation(*column)?)));
            let orders = orders.collect::<Result<Vec<_>>>()?;
            let own = select.columns.iter().copied().zip(orders.iter().copied());
            // What is the same in all rows makes no difference.
            distinct.extend(own.filter(|(expr, _)| {
                let expr = self.resolved.expr(*expr);
                !matches!(expr, Expr::Literal(_) | Expr::Parameter(_))
            }));
            let set = self.set(orders, select.columns.len())?;
            self.emit(Instruction::Forget { set })?;
            out.set = Some(set);
        }
        let outside = self.env;
        self.nest();
        if !select.windows.is_empty() {
            self.windowed(select, out)?;
        } else if select.grouped {
            self.grouped(select, out)?;
        } else {
            let mut wanted = Vec::new();
            for (key, order) in &out.order_by {
                // A sorter that others share is there already.
                if let (SortKey::Expr(expr), Some(_)) = (key, out.spare) {
                    wanted.push((*expr, *order));
                }
            }
            if !self.planner.grouping {
                distinct.clear();
            } else if out.order_by.is_empty() {
                wanted.clone_from(&distinct);
                out.together = true;
            }
            let done = self.label()?;
            let opened = self.open(select, &wanted, out, done)?;
            let alike = |(one, own): &(ExprId, SortOrder), (two, order): &(ExprId, SortOrder)| {
                self.same_column(*one, *two) && own.collation == order.collation
            };
            // Equal rows follow each other if the order is by just these columns.
            out.adjacent = opened.sorted
                && !distinct.is_empty()
                && wanted.len() <= distinct.len()
                && (distinct.iter()).all(|own| wanted.iter().any(|key| alike(own, key)))
                && (wanted.iter()).all(|key| distinct.iter().any(|own| alike(own, key)));
            if !out.adjacent {
                self.plan_distinct(select);
            }
            self.row(&select.columns, out, opened.next)?;
            self.end(opened)?;
            self.here(done)?;
        }
        self.env = outside;
        Ok(())
    }

    /// Whether two expressions are the same column.
    fn same_column(&self, one: ExprId, two: ExprId) -> bool {
        let (one, two) = (self.resolved.expr(one), self.resolved.expr(two));
        matches!(one, Expr::Column(..) | Expr::Rowid(_)) && one == two
    }

    /// Whether the groups of a query come in the order it wants, as they are sorted by
    /// their keys.
    fn in_order(&self, select: &Select, out: &Output) -> Result<bool> {
        if !self.planner.grouping {
            return Ok(false);
        }
        // Behind all the keys nothing can matter, as no two groups have the same.
        for ((key, order), group) in out.order_by.iter().zip(&select.group_by) {
            let expr = match key {
                SortKey::Expr(expr) => Some(*expr),
                SortKey::Column(column) => select.columns.get(*column).copied(),
            };
            let plain = SortOrder::plain(self.own_collation(*group)?);
            if *order != plain || !expr.is_some_and(|expr| self.same_column(expr, *group)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `count(*)` of all rows of a table, which needs none of them. Returns whether the
    /// query is just that.
    fn count_all(&mut self, select: &'a Select, out: &mut Output) -> Result<bool> {
        let resolved = self.resolved;
        let whole = |expr: &ExprId| match resolved.expr(*expr) {
            Expr::Aggregate(call) => {
                call.function.name == "count" && call.arguments.is_empty() && call.filter.is_none()
            }
            _ => false,
        };
        let [join] = &select.from[..] else {
            return Ok(false);
        };
        let Item::Source(id) = join.item else {
            return Ok(false);
        };
        let source = resolved.source(id);
        let SourceKind::Table(table) = &source.kind else {
            return Ok(false);
        };
        let sources = std::collections::BTreeSet::from([id]);
        let fits = self.planner.counting
            && !matches!(table.kind, crate::table::TableKind::Virtual { .. })
            && source.indexed.is_none()
            && select.group_by.is_empty()
            && select.filter.is_none()
            && join.on.is_empty()
            && !select.aggregates.is_empty()
            && select.aggregates.iter().all(whole)
            && self.columns_of_groups(select, &sources, out).is_empty();
        if !fits {
            return Ok(false);
        }
        let index = access::smallest(table).and_then(|place| table.indexes.get(place));
        let cursor = self.program.cursors;
        self.program.cursors = cursor.saturating_add(1);
        let mut plan = format!("SCAN {}", table.name);
        match index.and_then(|index| Some((index, index.root?))) {
            Some((index, root)) => {
                plan += &format!(" USING COVERING INDEX {}", index.name);
                let keyed = true;
                self.emit(Instruction::Open {
                    cursor,
                    root,
                    keyed,
                })?;
            }
            None => self.open_cursor(cursor, table)?,
        }
        self.program.plan.push(plan);
        self.plan_distinct(select);
        let to = self.take(1)?;
        self.emit(Instruction::CountRows { cursor, to })?;
        self.nest();
        let calls = select.aggregates.iter();
        self.env_mut()?.ready.extend(calls.map(|call| (*call, to)));
        let end = self.label()?;
        self.filter(select.having, end)?;
        self.row(&select.columns, out, end)?;
        self.here(end)?;
        Ok(true)
    }

    pub(super) fn plan_distinct(&mut self, select: &Select) {
        if select.distinct {
            self.program
                .plan
                .push("USE TEMP B-TREE FOR DISTINCT".to_owned());
        }
    }

    /// Goes on at `next` with a row for which the condition is not true.
    pub(super) fn filter(&mut self, filter: Option<ExprId>, next: Label) -> Result<()> {
        if let Some(filter) = filter {
            self.narrow(filter)?;
            let before = self.next;
            let value = self.take(1)?;
            self.truth(filter, value)?;
            self.emit(Instruction::JumpUnless { value, at: next })?;
            self.next = before;
        }
        Ok(())
    }

    /// `GROUP BY`, or aggregates without it.
    pub(super) fn grouped(&mut self, select: &'a Select, out: &mut Output) -> Result<()> {
        if out.windows.is_none() && self.count_all(select, out)? {
            return Ok(());
        }
        let resolved = self.resolved;
        let grouping = count(self.program.groupings.len())?;
        let keys = select.group_by.iter();
        let keys = keys.map(|key| Ok(SortOrder::plain(self.own_collation(*key)?)));
        let keys = keys.collect::<Result<Vec<_>>>()?;
        let mut calls = Vec::new();
        for expr in &select.aggregates {
            let Expr::Aggregate(call) = resolved.expr(*expr) else {
                return Err(internal("an aggregate"));
            };
            calls.push(&**call);
        }
        let mut aggregates = Vec::new();
        for call in &calls {
            let name = call.function.name;
            let function = Function::named(name)
                .ok_or_else(|| unsupported(format!("the function {name}(), for now")))?;
            let own = match call.arguments.first() {
                Some(argument) => self.own_collation(*argument)?,
                None => PLAIN.collation,
            };
            let mut by = Vec::new();
            for (order, place) in call.order_by.iter().zip(call.arguments.len()..) {
                let Key::Expr(expr) = order.key else {
                    return Err(internal("the order of an aggregate"));
                };
                by.push((
                    count(place)?,
                    SortOrder {
                        collation: self.own_collation(expr)?,
                        descending: order.descending,
                        nulls_first: order.nulls_first,
                    },
                ));
            }
            aggregates.push(Aggregate {
                function,
                arguments: count(call.arguments.len())?,
                distinct: call.distinct,
                own: [SortOrder::plain(own)].into(),
                sorting: Sorting {
                    by,
                    width: count(call.arguments.len().saturating_add(call.order_by.len()))?,
                },
            });
        }
        // Without groups, the first row in the order of an index is enough for one.
        let wanted = match (&aggregates[..], &calls[..]) {
            ([one], [call]) if one.chooses() && keys.is_empty() && call.filter.is_none() => {
                let descending = one.function == Function::Greatest;
                let order = one.own.first().map(|own| SortOrder {
                    descending,
                    nulls_first: !descending,
                    ..*own
                });
                call.arguments.first().copied().zip(order)
            }
            _ => None,
        };
        let by_group = !keys.is_empty();
        let mut wanted: Vec<_> = wanted.into_iter().collect();
        if by_group && self.planner.grouping {
            let exprs = select.group_by.iter().copied();
            wanted = exprs.zip(keys.iter().copied()).collect();
        }
        let key = self.take(keys.len())?;
        self.program.groupings.push(Grouping {
            keys: keys.into(),
            aggregates,
            kept: 0,
        });
        self.emit(Instruction::ForgetGroups { grouping })?;
        let done = self.label()?;
        let mut none = Output::none(done);
        // If the groups are sorted again, or need no order, any that keeps them is good.
        none.together = by_group && (out.order_by.is_empty() || out.sorter.is_some());
        let opened = self.open(select, &wanted, &mut none, done)?;
        let sorted = opened.sorted && !wanted.is_empty();
        // Then a group is over when another starts.
        let (first_only, one_by_one) = (sorted && !by_group, sorted && by_group);
        let kept = self.columns_of_groups(select, &opened.sources, out);
        if let Some(own) = self.program.groupings.get_mut(grouping as usize) {
            own.kept = count(kept.len())?;
        }
        if by_group && !one_by_one {
            self.program
                .plan
                .push("USE TEMP B-TREE FOR GROUP BY".to_owned());
        }
        self.plan_distinct(select);
        for (expr, to) in select.group_by.iter().zip(key..) {
            self.value(*expr, to)?;
        }
        let before = self.next;
        if one_by_one {
            let same = self.label()?;
            self.emit(Instruction::SameGroup {
                grouping,
                first: key,
                at: same,
            })?;
            let env = self.env;
            self.groups(select, grouping, &kept, out)?;
            self.env = env;
            self.next = before;
            self.here(same)?;
        }
        self.emit(Instruction::Group {
            first: key,
            grouping,
        })?;
        let mut seen = None;
        for (call, aggregate) in calls.iter().zip(0..) {
            let skip = self.label()?;
            self.filter(call.filter, skip)?;
            let order = call.order_by.iter().filter_map(|order| match order.key {
                Key::Expr(expr) => Some(expr),
                Key::Column(..) => None,
            });
            let values: Vec<_> = call.arguments.iter().copied().chain(order).collect();
            let first = self.take(values.len())?;
            for (value, to) in values.iter().zip(first..) {
                self.narrow(*value)?;
                self.value(*value, to)?;
            }
            self.emit(Instruction::Step {
                grouping,
                aggregate,
                first,
            })?;
            self.here(skip)?;
            if first_only {
                // Its value is needed once more.
                seen = Some(first);
            } else {
                self.next = before;
            }
        }
        if !kept.is_empty() {
            let skip = self.label()?;
            self.emit(Instruction::UnlessKept { grouping, at: skip })?;
            let first = self.take(kept.len())?;
            for ((source, column), to) in kept.iter().zip(first..) {
                match column {
                    Some(column) => self.column((*source, *column), None, to)?,
                    None => self.rowid(*source, None, to)?,
                }
            }
            self.emit(Instruction::Keep { grouping, first })?;
            self.here(skip)?;
        }
        if let Some(value) = seen {
            self.emit(Instruction::JumpIfNull {
                value,
                at: opened.next,
            })?;
            self.emit(Instruction::Jump { at: done })?;
        }
        self.next = before;
        self.end(opened)?;
        self.here(done)?;
        if !by_group {
            // There is one group even without a row.
            self.emit(Instruction::Group {
                first: key,
                grouping,
            })?;
        }
        self.groups(select, grouping, &kept, out)
    }

    /// Gives a row for each group there is.
    fn groups(
        &mut self,
        select: &'a Select,
        grouping: u32,
        kept: &[(SourceId, Option<usize>)],
        out: &Output,
    ) -> Result<()> {
        let calls = select.aggregates.len();
        let first = self.take(calls.saturating_add(kept.len()))?;
        self.nest();
        let env = self.env_mut()?;
        env.ready
            .extend(select.aggregates.iter().copied().zip(first..));
        let after = first.saturating_add(count(calls)?);
        env.columns.extend(kept.iter().copied().zip(after..));
        let (top, row, end) = (self.label()?, self.label()?, self.label()?);
        self.here(top)?;
        self.emit(Instruction::NextGroup {
            grouping,
            first,
            at: row,
        })?;
        self.emit(Instruction::Jump { at: end })?;
        self.here(row)?;
        self.filter(select.having, top)?;
        if let Some(windows) = out.windows.clone() {
            self.collect(&windows)?;
        } else {
            self.row(&select.columns, out, top)?;
        }
        self.emit(Instruction::Jump { at: top })?;
        self.here(end)
    }

    /// The columns that the results of a group use outside its aggregates. Without a
    /// place, the row number.
    fn columns_of_groups(
        &self,
        select: &Select,
        sources: &std::collections::BTreeSet<SourceId>,
        out: &Output,
    ) -> Vec<(SourceId, Option<usize>)> {
        let own = select.columns.iter().chain(&select.having);
        let mut exprs: Vec<_> = own.copied().collect();
        exprs.extend(out.order_by.iter().filter_map(|(key, _)| match key {
            SortKey::Expr(expr) => Some(*expr),
            SortKey::Column(_) => None,
        }));
        let aggregates: std::collections::BTreeSet<_> = select.aggregates.iter().collect();
        let mut found = std::collections::BTreeSet::new();
        self.resolved.walk(exprs, Vec::new(), &mut |id, expr| {
            match expr {
                Expr::Column(source, column) if sources.contains(source) => {
                    found.insert((*source, Some(*column)));
                }
                Expr::Rowid(source) if sources.contains(source) => {
                    found.insert((*source, None));
                }
                _ => {}
            }
            !aggregates.contains(&id)
        });
        found.into_iter().collect()
    }
}

/// What a set makes of the values of a row before it compares them.
pub(super) type Adapted = Rc<[Option<Affinity>]>;
