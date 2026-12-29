//! What follows `FROM`: which rows are combined, in which order, as loops in loops.
//!
//! Tables joined without `LEFT`, `RIGHT` or `FULL` are a [`Group`], which can be gone
//! through in any order. `a RIGHT JOIN b` is `b LEFT JOIN a`. For a `FULL JOIN` the
//! rows of the right side are kept in a store, with a mark on those that found a
//! partner; the others come at the end.
//!
//! The innermost code is there once. Where an outer join needs it again, for a row of
//! `NULL`s, it jumps there, and a register says where to go on afterwards.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use otf_sqldb_syntax::Binary;

use super::{
    Compiler, CursorId, Label, Loop, Output, RowsOf, SortKey, Use, count, internal, unsupported,
};
use crate::access::{self, Access, Equal, Known, Place, ROW, ROWS, describe};
use crate::error::Result;
use crate::json::Json;
use crate::program::{Instruction, Register};
use crate::resolved::{Expr, ExprId, Item, Join, QueryId, Select, SourceId, SourceKind};
use crate::sort::SortOrder;
use crate::table::{Indexed, Table, TableKind};
use crate::value::{OwnedValue, PLAIN};

/// How many rows a listing seems to have.
const LISTED: u64 = 8;

type GroupId = usize;
type OuterId = usize;

#[derive(Clone, Copy)]
enum Node {
    Source(SourceId),
    Outer(OuterId),
}

/// What is joined so that only pairs that match remain.
#[derive(Default)]
struct Group {
    items: Vec<Node>,
    /// What must be true of a row.
    filters: Vec<ExprId>,
    /// Whether the order of the items was asked for, with `CROSS`.
    fixed: bool,
}

/// Rows of the left side stay without a partner too, and if it is `full` those of the
/// right.
struct Outer {
    full: bool,
    left: GroupId,
    right: GroupId,
    on: Vec<ExprId>,
}

#[derive(Default)]
struct Tree {
    groups: Vec<Group>,
    /// Each after those in it.
    outers: Vec<Outer>,
}

impl Tree {
    fn group(&mut self, group: Group) -> GroupId {
        self.groups.push(group);
        self.groups.len().saturating_sub(1)
    }

    /// The sources in a group.
    fn sources(&self, group: GroupId) -> BTreeSet<SourceId> {
        let mut found = BTreeSet::new();
        let mut left = vec![group];
        while let Some(group) = left.pop() {
            for item in self.groups.get(group).iter().flat_map(|group| &group.items) {
                match item {
                    Node::Source(source) => {
                        found.insert(*source);
                    }
                    Node::Outer(outer) => {
                        let outer = self.outers.get(*outer);
                        left.extend(outer.iter().flat_map(|outer| [outer.left, outer.right]));
                    }
                }
            }
        }
        found
    }
}

/// Something still to be opened.
enum Task {
    /// With conditions from outside it that its rows must meet too.
    Group(GroupId, Rc<[ExprId]>),
    /// The items of a group from `at` on, in an order that was chosen.
    Items {
        order: Vec<Node>,
        at: usize,
        /// The conditions that were not asked yet.
        filters: Vec<ExprId>,
        /// All that can help to find rows.
        terms: Rc<[ExprId]>,
    },
    /// The right side of an outer join.
    Right(OuterId, Option<Right>),
    /// What follows when both sides have a row.
    Match(OuterId, Flags, Option<Right>),
}

/// For a `FULL JOIN`: its store, where the rows go, the number of the next, and
/// whether those without a partner are being given.
#[derive(Clone, Copy)]
struct Right {
    store: u32,
    first: Register,
    place: Register,
    last: Register,
    again: Label,
    body: Label,
}

/// Of an outer join.
#[derive(Clone, Copy)]
struct Flags {
    /// Whether the row on the left found a partner.
    matched: Register,
    /// Whether it is being given without one.
    alone: Register,
    /// The code for a pair, and where to go when the row on the left is done.
    body: Label,
    over: Label,
}

/// What is to be written behind the innermost code, the last first.
enum Close {
    Loop {
        inside: Loop,
        next: Label,
        done: Label,
    },
    /// Of rows from a store or a routine.
    Again {
        top: Label,
        next: Label,
        done: Label,
    },
    /// Where a pair is done.
    Pair {
        next: Label,
        flags: Flags,
        right: Option<Right>,
    },
    /// Where all partners of a row are done.
    Partners {
        here: Label,
        flags: Flags,
        nulls: Vec<SourceId>,
    },
    /// Where all rows of the left side are done.
    Rest {
        here: Label,
        right: Right,
        nulls: Vec<SourceId>,
    },
}

/// What is known while loops are opened.
struct State {
    /// Where to go on when a row does not fit.
    fail: Label,
    closes: Vec<Close>,
    /// The sources that have no row yet.
    unbound: BTreeSet<SourceId>,
    /// Whether no loop was opened yet.
    first: bool,
    /// Whether it is still open if the rows must be sorted.
    unsorted: bool,
    /// Whether they come in the order that was wanted.
    sorted: bool,
    /// For a query of the source that depends on rows further out, whether it ran.
    loaded: Vec<(SourceId, Register)>,
    /// For a table that may get an index of its own, whether that was made, and whether
    /// it could not be.
    made: Vec<(SourceId, Register)>,
    /// How often a loop that starts now may run.
    times: u64,
}

/// The loops of a query.
pub(super) struct Opened {
    /// Where to go on with the next row.
    pub next: Label,
    pub sorted: bool,
    /// All that it reads from.
    pub sources: BTreeSet<SourceId>,
    closes: Vec<Close>,
}

impl<'a> Compiler<'a> {
    fn tree(&self, from: &'a [Join]) -> Tree {
        // Brackets that are being read, with the join they are in.
        struct Open<'a> {
            left: std::slice::Iter<'a, Join>,
            group: Group,
            inside: Option<&'a Join>,
        }
        let open = |joins: &'a [Join], inside| Open {
            left: joins.iter(),
            group: Group::default(),
            inside,
        };
        let mut tree = Tree::default();
        let mut stack = vec![open(from, None)];
        while let Some(mut own) = stack.pop() {
            let (join, item) = match own.left.next() {
                Some(join) => match &join.item {
                    Item::Source(source) => {
                        let item = Group {
                            items: vec![Node::Source(*source)],
                            ..Group::default()
                        };
                        (join, item)
                    }
                    Item::Nested(joins) => {
                        stack.push(own);
                        stack.push(open(joins, Some(join)));
                        continue;
                    }
                },
                None => match (own.inside, stack.pop()) {
                    (Some(join), Some(outside)) => {
                        let item = std::mem::replace(&mut own, outside).group;
                        (join, item)
                    }
                    _ => {
                        // The last group is the whole.
                        tree.group(own.group);
                        break;
                    }
                },
            };
            let mut on = Vec::new();
            for expr in &join.on {
                self.split(*expr, &mut on);
            }
            if join.left || join.right {
                let before = tree.group(std::mem::take(&mut own.group));
                let item = tree.group(item);
                let swapped = join.right && !join.left;
                let (left, right) = if swapped {
                    (item, before)
                } else {
                    (before, item)
                };
                tree.outers.push(Outer {
                    full: join.left && join.right,
                    left,
                    right,
                    on,
                });
                let outer = tree.outers.len().saturating_sub(1);
                own.group.items.push(Node::Outer(outer));
            } else {
                own.group.items.extend(item.items);
                own.group.filters.extend(item.filters);
                own.group.filters.extend(on);
                own.group.fixed |= item.fixed || join.cross;
            }
            stack.push(own);
        }
        tree
    }

    /// The conditions that all must be true for this one to be.
    fn split(&self, expr: ExprId, to: &mut Vec<ExprId>) {
        let mut left = vec![expr];
        while let Some(expr) = left.pop() {
            match self.resolved.expr(expr) {
                Expr::Binary(Binary::And, one, two) => left.extend([*two, *one]),
                _ => to.push(expr),
            }
        }
    }

    /// Asks conditions as early as they can be: what only is about the left side of an
    /// outer join before it, and what in an `ON` only is about the right side there.
    fn push_down(&self, tree: &mut Tree) {
        let Some(root) = tree.groups.len().checked_sub(1) else {
            return;
        };
        let own = tree.sources(root);
        let mut left = vec![root];
        while let Some(id) = left.pop() {
            let Some(group) = tree.groups.get_mut(id) else {
                continue;
            };
            let filters = std::mem::take(&mut group.filters);
            let outers: Vec<_> = group
                .items
                .iter()
                .filter_map(|item| match item {
                    Node::Outer(outer) => Some(*outer),
                    Node::Source(_) => None,
                })
                .collect();
            let sides: Vec<_> = outers
                .iter()
                .filter_map(|outer| {
                    let outer = tree.outers.get(*outer)?;
                    // A row on the left that is left out here would leave one on the
                    // right without a partner.
                    let sources = (!outer.full).then(|| tree.sources(outer.left));
                    Some((outer.left, sources.unwrap_or_default()))
                })
                .collect();
            for filter in filters {
                let uses: BTreeSet<_> = self.uses(filter).intersection(&own).copied().collect();
                let fits = |(_, sources): &&(_, BTreeSet<_>)| uses.is_subset(sources);
                let to = match sides.iter().find(fits) {
                    Some((to, _)) if !uses.is_empty() => *to,
                    _ => id,
                };
                if let Some(group) = tree.groups.get_mut(to) {
                    group.filters.push(filter);
                }
            }
            for id in outers {
                let Some(outer) = tree.outers.get_mut(id) else {
                    continue;
                };
                left.extend([outer.left, outer.right]);
                if outer.full {
                    continue;
                }
                let on = std::mem::take(&mut outer.on);
                let (outside, right) = (outer.left, outer.right);
                let outside = tree.sources(outside);
                let (both, own): (Vec<_>, Vec<_>) = on
                    .into_iter()
                    .partition(|filter| !self.uses(*filter).is_disjoint(&outside));
                if let Some(group) = tree.groups.get_mut(right) {
                    group.filters.extend(own);
                }
                if let Some(outer) = tree.outers.get_mut(id) {
                    outer.on = both;
                }
            }
        }
    }

    /// The sources that an expression uses, those of its queries included.
    fn uses(&self, expr: ExprId) -> Rc<BTreeSet<SourceId>> {
        let mut known = self.expr_uses.borrow_mut();
        let found = known
            .entry(expr)
            .or_insert_with(|| Rc::new(self.resolved.uses(vec![expr], Vec::new())));
        Rc::clone(found)
    }

    fn query_uses(&self, query: QueryId) -> Rc<BTreeSet<SourceId>> {
        let mut known = self.query_uses.borrow_mut();
        let found = known
            .entry(query)
            .or_insert_with(|| Rc::new(self.resolved.uses(Vec::new(), vec![query])));
        Rc::clone(found)
    }

    /// All tables and queries that are joined.
    pub(super) fn joined(&self, from: &'a [Join]) -> BTreeSet<SourceId> {
        let tree = self.tree(from);
        tree.sources(tree.groups.len().saturating_sub(1))
    }

    /// Starts to go through the rows that a query is about. What follows is done for
    /// each, until [`Self::close`]. If they do not come in the `wanted` order, a sorter
    /// is made for `out`.
    pub(super) fn open(
        &mut self,
        select: &'a Select,
        wanted: &[(ExprId, SortOrder)],
        out: &mut Output,
        done: Label,
    ) -> Result<Opened> {
        let mut tree = self.tree(&select.from);
        let root = tree.groups.len().saturating_sub(1);
        if let (Some(filter), Some(group)) = (select.filter, tree.groups.last_mut()) {
            self.split(filter, &mut group.filters);
        }
        self.push_down(&mut tree);
        let sources = tree.sources(root);
        let mut state = State {
            fail: done,
            closes: Vec::new(),
            unbound: sources.clone(),
            first: true,
            unsorted: false,
            sorted: false,
            loaded: Vec::new(),
            made: Vec::new(),
            times: 1,
        };
        for source in &sources {
            if let SourceKind::Query(query) = self.resolved.source(*source).kind
                && self.resolved.query(query).correlated
            {
                let loaded = self.take(1)?;
                self.emit(Instruction::Integer {
                    value: 0,
                    to: loaded,
                })?;
                state.loaded.push((*source, loaded));
            }
        }
        if self.planner.automatic && sources.len() > 1 {
            for source in &sources {
                if matches!(self.resolved.source(*source).kind, SourceKind::Table(_)) {
                    let made = self.take(2)?;
                    self.emit(Instruction::Integer { value: 0, to: made })?;
                    state.made.push((*source, made));
                }
            }
        }
        let mut stores: Vec<(OuterId, Right)> = Vec::new();
        if tree.outers.iter().any(|outer| outer.full) {
            let needed = self.needed(select, &tree, out);
            for (id, outer) in tree.outers.iter().enumerate() {
                if outer.full {
                    let right = self.keep_right(&tree, outer, &needed, &stores, &state)?;
                    stores.push((id, right));
                }
            }
        }
        state.unsorted = true;
        self.run_tasks(
            &tree,
            Task::Group(root, Rc::new([])),
            &stores,
            wanted,
            out,
            &mut state,
        )?;
        if state.unsorted {
            self.sorter(out)?;
        }
        Ok(Opened {
            next: state.fail,
            sorted: state.sorted,
            sources,
            closes: state.closes,
        })
    }

    /// The columns of sources that a query uses anywhere. Without a place, the row
    /// number.
    fn needed(
        &self,
        select: &Select,
        tree: &Tree,
        out: &Output,
    ) -> BTreeSet<(SourceId, Option<usize>)> {
        let own = select.columns.iter().chain(&select.group_by);
        let own = own.chain(&select.having).chain(&select.aggregates);
        let mut exprs: Vec<_> = own.copied().collect();
        exprs.extend(tree.groups.iter().flat_map(|group| &group.filters));
        exprs.extend(tree.outers.iter().flat_map(|outer| &outer.on));
        let root = tree.groups.len().saturating_sub(1);
        let sources = tree.sources(root);
        exprs.extend(sources.iter().flat_map(|source| self.given_to(*source)));
        exprs.extend(out.order_by.iter().filter_map(|(key, _)| match key {
            SortKey::Expr(expr) => Some(*expr),
            SortKey::Column(_) => None,
        }));
        let mut found = BTreeSet::new();
        self.resolved.walk(exprs, Vec::new(), &mut |_, expr| {
            match expr {
                Expr::Column(source, column) => found.insert((*source, Some(*column))),
                Expr::Rowid(source) => found.insert((*source, None)),
                _ => false,
            };
            true
        });
        found
    }

    /// Puts the rows of the right side of a `FULL JOIN` in a store. From then on its
    /// columns are in registers.
    fn keep_right(
        &mut self,
        tree: &Tree,
        outer: &Outer,
        needed: &BTreeSet<(SourceId, Option<usize>)>,
        stores: &[(OuterId, Right)],
        state: &State,
    ) -> Result<Right> {
        let sources = tree.sources(outer.right);
        let columns: Vec<_> = needed
            .iter()
            .filter(|(source, _)| sources.contains(source))
            .copied()
            .collect();
        let store = count(self.program.stores.len())?;
        self.program.stores.push(count(columns.len())?);
        self.program
            .plan
            .push("MATERIALIZE FOR FULL JOIN".to_owned());
        self.emit(Instruction::Drop { store })?;
        let done = self.label()?;
        let mut own = State {
            fail: done,
            closes: Vec::new(),
            unbound: state.unbound.clone(),
            first: true,
            unsorted: false,
            sorted: false,
            loaded: state.loaded.clone(),
            made: state.made.clone(),
            times: 1,
        };
        let mut none = Output::none(done);
        let inner = Task::Group(outer.right, Rc::new([]));
        // Those in it have their stores already, and their columns in registers.
        self.run_tasks(tree, inner, stores, &[], &mut none, &mut own)?;
        let first = self.take(columns.len())?;
        for ((source, column), to) in columns.iter().zip(first..) {
            match column {
                Some(column) => self.column((*source, *column), None, to)?,
                None => self.rowid(*source, None, to)?,
            }
        }
        self.emit(Instruction::Put { store, first })?;
        self.close(own.closes)?;
        self.here(done)?;
        self.nest();
        let env = self.env_mut()?;
        env.columns.extend(columns.iter().copied().zip(first..));
        env.kept.extend(sources);
        let place = self.take(2)?;
        Ok(Right {
            store,
            first,
            place,
            last: place.saturating_add(1),
            again: self.label()?,
            body: self.label()?,
        })
    }

    /// What a table function is given.
    fn given_to(&self, source: SourceId) -> &'a [ExprId] {
        match &self.resolved.source(source).kind {
            SourceKind::Listed(_, name) => name.as_slice(),
            SourceKind::Json { given, .. } => given,
            _ => &[],
        }
    }

    /// Whether nothing in an item waits for a table that has no row yet.
    fn ready(&self, tree: &Tree, node: Node, unbound: &BTreeSet<SourceId>) -> bool {
        let inside = match node {
            Node::Source(source) => BTreeSet::from([source]),
            Node::Outer(outer) => {
                let outer = tree.outers.get(outer).into_iter();
                let sides = outer.flat_map(|outer| [outer.left, outer.right]);
                sides.flat_map(|side| tree.sources(side)).collect()
            }
        };
        let mut names = inside.iter().flat_map(|source| self.given_to(*source));
        names.all(|name| {
            let uses = self.uses(*name);
            uses.iter()
                .all(|source| inside.contains(source) || !unbound.contains(source))
        })
    }

    fn bound(&self, expr: ExprId, state: &State) -> bool {
        self.uses(expr).is_disjoint(&state.unbound)
    }

    fn run_tasks(
        &mut self,
        tree: &Tree,
        task: Task,
        stores: &[(OuterId, Right)],
        wanted: &[(ExprId, SortOrder)],
        out: &mut Output,
        state: &mut State,
    ) -> Result<()> {
        let mut tasks = vec![task];
        while let Some(task) = tasks.pop() {
            match task {
                Task::Group(id, outside) => {
                    let group = tree.groups.get(id).ok_or_else(|| internal("a group"))?;
                    let terms: Rc<[_]> = group.filters.iter().chain(&*outside).copied().collect();
                    let order = self.arrange(tree, group, &terms, &state.unbound)?;
                    tasks.push(Task::Items {
                        order,
                        at: 0,
                        filters: group.filters.clone(),
                        terms,
                    });
                }
                Task::Items {
                    order,
                    at,
                    filters,
                    terms,
                } => {
                    let (now, filters): (Vec<_>, Vec<_>) = filters
                        .into_iter()
                        .partition(|filter| self.bound(*filter, state));
                    for filter in now {
                        self.filter(Some(filter), state.fail)?;
                    }
                    let Some(item) = order.get(at).copied() else {
                        if filters.is_empty() {
                            continue;
                        }
                        return Err(internal("a condition on what is not there"));
                    };
                    tasks.push(Task::Items {
                        order,
                        at: at.saturating_add(1),
                        filters,
                        terms: Rc::clone(&terms),
                    });
                    let id = match item {
                        Node::Source(source) => {
                            self.open_source(source, &terms, wanted, out, state)?;
                            state.unbound.remove(&source);
                            continue;
                        }
                        Node::Outer(id) => id,
                    };
                    let outer = tree.outers.get(id).ok_or_else(|| internal("a join"))?;
                    if !outer.full {
                        tasks.push(Task::Right(id, None));
                        tasks.push(Task::Group(outer.left, terms));
                        continue;
                    }
                    let mut stores = stores.iter();
                    let right = stores.find(|(of, _)| *of == id);
                    let right = right.ok_or_else(|| internal("a store"))?.1;
                    if std::mem::take(&mut state.unsorted) {
                        self.sorter(out)?;
                    }
                    self.emit(Instruction::Unmark { store: right.store })?;
                    self.emit(Instruction::Integer {
                        value: 0,
                        to: right.last,
                    })?;
                    let here = self.label()?;
                    state.closes.push(Close::Rest {
                        here,
                        right,
                        nulls: tree.sources(outer.left).into_iter().collect(),
                    });
                    state.fail = here;
                    tasks.push(Task::Right(id, Some(right)));
                    tasks.push(Task::Group(outer.left, Rc::new([])));
                }
                Task::Right(id, right) => {
                    let outer = tree.outers.get(id).ok_or_else(|| internal("a join"))?;
                    let matched = self.take(2)?;
                    let flags = Flags {
                        matched,
                        alone: matched.saturating_add(1),
                        body: match right {
                            Some(right) => right.body,
                            None => self.label()?,
                        },
                        over: self.label()?,
                    };
                    for to in [flags.matched, flags.alone] {
                        self.emit(Instruction::Integer { value: 0, to })?;
                    }
                    let here = self.label()?;
                    let sources = tree.sources(outer.right);
                    state.closes.push(Close::Partners {
                        here,
                        flags,
                        nulls: sources.iter().copied().collect(),
                    });
                    state.fail = here;
                    tasks.push(Task::Match(id, flags, right));
                    let Some(right) = right else {
                        let terms = outer.on.iter().copied().collect();
                        tasks.push(Task::Group(outer.right, terms));
                        continue;
                    };
                    self.fetch(right.store, right.place, right.first, state)?;
                    for source in &sources {
                        state.unbound.remove(source);
                    }
                }
                Task::Match(id, flags, right) => {
                    let outer = tree.outers.get(id).ok_or_else(|| internal("a join"))?;
                    for filter in &outer.on {
                        self.filter(Some(*filter), state.fail)?;
                    }
                    self.emit(Instruction::Integer {
                        value: 1,
                        to: flags.matched,
                    })?;
                    if let Some(Right { store, place, .. }) = right {
                        self.emit(Instruction::Mark { store, place })?;
                    }
                    self.here(flags.body)?;
                    let next = self.label()?;
                    state.closes.push(Close::Pair { next, flags, right });
                    state.fail = next;
                }
            }
        }
        Ok(())
    }

    /// Starts a loop over a store.
    fn fetch(
        &mut self,
        store: u32,
        place: Register,
        first: Register,
        state: &mut State,
    ) -> Result<()> {
        self.emit(Instruction::Integer {
            value: 0,
            to: place,
        })?;
        let (top, next, done) = (self.label()?, self.label()?, self.label()?);
        self.here(top)?;
        self.emit(Instruction::Fetch {
            store,
            place,
            first,
            at: done,
        })?;
        state.closes.push(Close::Again { top, next, done });
        state.fail = next;
        Ok(())
    }

    /// The order in which to go through the items of a group: the one that seems to
    /// cost least of those that start with each of them and go on with the cheapest.
    fn arrange(
        &self,
        tree: &Tree,
        group: &Group,
        terms: &[ExprId],
        unbound: &BTreeSet<SourceId>,
    ) -> Result<Vec<Node>> {
        /// With more items only the cheapest start is tried.
        const STARTS: usize = 8;
        let items = &group.items;
        if group.fixed || !self.planner.lookups || items.len() < 2 {
            return Ok(items.clone());
        }
        let starts = if items.len() > STARTS { 1 } else { items.len() };
        let mut best: Option<(f64, Vec<Node>)> = None;
        for start in 0..starts {
            let mut unbound = unbound.clone();
            let mut left: Vec<_> = items.iter().copied().enumerate().collect();
            let mut order = Vec::with_capacity(items.len());
            let (mut total, mut rows) = (0.0_f64, 1.0_f64);
            let mut times = 1_u64;
            while !left.is_empty() {
                let mut next = None;
                for (place, (item, node)) in left.iter().enumerate() {
                    let other = starts > 1 && order.is_empty() && *item != start;
                    if other || !self.ready(tree, *node, &unbound) {
                        continue;
                    }
                    let (each, once, found) = self.cost(tree, *node, terms, &unbound, times)?;
                    // For each row so far, as in large joins no number can hold what
                    // all come to.
                    let cost = rounded(each) + rounded(once) / rows;
                    if next.is_none_or(|(_, least, _)| cost < least) {
                        next = Some((place, cost, found));
                    }
                }
                let Some((place, cost, found)) = next else {
                    break;
                };
                total += cost * rows;
                rows *= rounded(found);
                times = times.saturating_mul(found);
                let (_, node) = left.remove(place);
                match node {
                    Node::Source(source) => {
                        unbound.remove(&source);
                    }
                    Node::Outer(id) => {
                        let outer = tree.outers.get(id).ok_or_else(|| internal("a join"))?;
                        for side in [outer.left, outer.right] {
                            for source in tree.sources(side) {
                                unbound.remove(&source);
                            }
                        }
                    }
                }
                order.push(node);
            }
            // Not all can be the first.
            let whole = left.is_empty();
            if whole && best.as_ref().is_none_or(|(least, _)| total < *least) {
                best = Some((total, order));
            }
        }
        // As written, a table comes after those it can use.
        Ok(best.map_or_else(|| items.clone(), |(_, order)| order))
    }

    /// What it costs to find the rows of an item, what that costs once if it is done
    /// so many `times`, and how many they may be.
    fn cost(
        &self,
        tree: &Tree,
        node: Node,
        terms: &[ExprId],
        unbound: &BTreeSet<SourceId>,
        times: u64,
    ) -> Result<(u64, u64, u64)> {
        let whole = (ROWS.saturating_mul(ROW), 0, ROWS);
        let mut terms = terms.to_vec();
        let source = match node {
            Node::Source(source) => source,
            Node::Outer(id) => {
                let outer = tree.outers.get(id).filter(|outer| !outer.full);
                let left = outer.and_then(|outer| tree.groups.get(outer.left));
                match left.map(|left| (&left.items[..], left)) {
                    Some(([Node::Source(source)], left)) => {
                        terms.extend(&left.filters);
                        *source
                    }
                    _ => return Ok(whole),
                }
            }
        };
        match &self.resolved.source(source).kind {
            SourceKind::Table(table) => {
                let known = Known {
                    unbound,
                    uses: &|query| self.query_uses(query),
                    used: &self.used,
                };
                let access = access::choose(
                    &Place::new(self.resolved, source, table, self.planner),
                    &terms,
                    None,
                    self.planner,
                    &known,
                    times,
                )?;
                Ok((access.cost, access.once, access.rows))
            }
            SourceKind::Query(_) => Ok((ROWS / 256 * ROW, 0, ROWS / 256)),
            SourceKind::Listed(..) | SourceKind::Json { .. } => Ok((LISTED * ROW, 0, LISTED)),
            _ => Ok((ROW, 0, 1)),
        }
    }

    /// Starts a loop over rows whose numbers are put in a set first: those that several
    /// lookups find, or all, by what the statement looks for. If that takes too much
    /// memory, it reads all of the table instead.
    fn gathered(
        &mut self,
        id: SourceId,
        cursor: CursorId,
        table: &'a Table,
        access: &Access<'a>,
        list: u32,
        state: &mut State,
    ) -> Result<()> {
        use Instruction as I;
        let plain = |collation| SortOrder::plain(collation);
        let keys = access.made.len();
        let orders = access
            .made
            .iter()
            .map(|(_, collation, _)| plain(*collation));
        let orders = orders.chain([plain(PLAIN.collation)]).collect();
        let width = keys.saturating_add(1);
        let set = self.set(orders, width)?;
        // The values that are looked for and the last row that was found.
        let row = self.take(width)?;
        let number = row.saturating_add(count(keys)?);
        let (next, done) = (self.label()?, self.label()?);
        let (top, all, body) = (self.label()?, self.label()?, self.label()?);
        let full = self.label()?;
        let whole;
        if keys == 0 {
            whole = self.take(1)?;
            self.emit(I::Integer {
                value: 0,
                to: whole,
            })?;
            self.emit(I::Forget { set })?;
            for side in &access.either {
                let (next, over) = (self.label()?, self.label()?);
                let index = side.index.and_then(|place| table.indexes.get(place));
                let inside = match index {
                    Some(index) => {
                        let inside = self.by_key((id, cursor), table, index, side, over, false)?;
                        let mut parts = index.parts.iter();
                        let place = parts.position(|part| part.value == Indexed::Rowid);
                        let place = place.ok_or_else(|| internal("the row of an entry"))?;
                        self.entry(inside.cursor, count(place)?, number)?;
                        inside
                    }
                    None => {
                        let inside = self.by_row(cursor, side, over)?;
                        self.emit(I::Rowid { cursor, to: number })?;
                        inside
                    }
                };
                self.emit(I::Collect {
                    set,
                    first: number,
                    at: full,
                })?;
                self.here(next)?;
                self.leave(&inside, over)?;
                self.here(over)?;
            }
        } else {
            let mut made = state.made.iter().filter(|(of, _)| *of == id);
            let made = made.next().ok_or_else(|| internal("an index to make"))?.1;
            whole = made.saturating_add(1);
            let (ready, fill) = (self.label()?, self.label()?);
            self.emit(I::JumpIf {
                value: made,
                at: ready,
            })?;
            for (value, to) in [(1, made), (0, whole)] {
                self.emit(I::Integer { value, to })?;
            }
            self.emit(I::Forget { set })?;
            self.emit(I::First {
                cursor,
                back: false,
                at: ready,
            })?;
            self.here(fill)?;
            for ((column, ..), to) in access.made.iter().zip(row..) {
                self.column((id, *column), None, to)?;
            }
            self.emit(I::Rowid { cursor, to: number })?;
            self.emit(I::Collect {
                set,
                first: row,
                at: full,
            })?;
            self.emit(I::Next {
                cursor,
                back: false,
                at: fill,
            })?;
            self.here(ready)?;
            self.emit(I::JumpIf {
                value: whole,
                at: all,
            })?;
            for ((_, _, equal), to) in access.made.iter().zip(row..) {
                match equal {
                    Equal::One {
                        value,
                        affinity,
                        nulls,
                    } => {
                        self.value(*value, to)?;
                        self.adapt(to, *affinity)?;
                        if !nulls {
                            self.emit(I::JumpIfNull {
                                value: to,
                                at: done,
                            })?;
                        }
                    }
                    _ => {
                        let constant = self.constant(OwnedValue::Null)?;
                        self.emit(I::Constant { constant, to })?;
                    }
                }
            }
        }
        // That is before all numbers.
        let constant = self.constant(OwnedValue::Null)?;
        self.emit(I::Constant {
            constant,
            to: number,
        })?;
        self.emit(I::Jump { at: top })?;
        self.here(full)?;
        self.emit(I::Forget { set })?;
        self.emit(I::Integer {
            value: 1,
            to: whole,
        })?;
        self.here(all)?;
        self.emit(I::First {
            cursor,
            back: false,
            at: done,
        })?;
        self.emit(I::Jump { at: body })?;
        self.here(top)?;
        let more = self.label()?;
        self.emit(I::JumpIf {
            value: whole,
            at: more,
        })?;
        self.emit(I::SetSeek {
            set,
            first: row,
            keys: count(keys)?,
            at: done,
        })?;
        self.emit(I::FindRow {
            cursor,
            value: number,
            later: true,
        })?;
        self.emit(I::Jump { at: body })?;
        self.here(more)?;
        self.emit(I::Next {
            cursor,
            back: false,
            at: body,
        })?;
        self.emit(I::Jump { at: done })?;
        self.here(body)?;
        self.emit(I::Clear { list })?;
        state.closes.push(Close::Again { top, next, done });
        state.fail = next;
        Ok(())
    }

    /// Whether what a table function is given is known by now.
    fn is_given(&self, source: SourceId, state: &State) -> Result<()> {
        let mut given = self.given_to(source).iter();
        if given.all(|given| self.bound(*given, state)) {
            return Ok(());
        }
        let what = "a table function that is asked about a table which RIGHT or FULL JOIN \
            reads later";
        Err(unsupported(what))
    }

    /// Starts a loop over the rows of one source.
    fn open_source(
        &mut self,
        id: SourceId,
        terms: &[ExprId],
        wanted: &[(ExprId, SortOrder)],
        out: &mut Output,
        state: &mut State,
    ) -> Result<()> {
        let first = std::mem::take(&mut state.first);
        let unsorted = std::mem::take(&mut state.unsorted);
        let resolved = self.resolved;
        let query = match &resolved.source(id).kind {
            SourceKind::Table(table) => {
                if matches!(table.kind, TableKind::Virtual { .. }) {
                    return Err(unsupported("virtual tables, for now"));
                }
                let known = Known {
                    unbound: &state.unbound,
                    uses: &|query| self.query_uses(query),
                    used: &self.used,
                };
                let place = Place::new(resolved, id, table, self.planner);
                let order = if unsorted && !wanted.is_empty() {
                    access::wanted(&place, wanted, out.together, &known)
                } else {
                    None
                };
                let access = access::choose(
                    &place,
                    terms,
                    order.as_deref(),
                    self.planner,
                    &known,
                    if state.made.iter().any(|(of, _)| *of == id) {
                        state.times
                    } else {
                        1
                    },
                )?;
                state.times = state.times.saturating_mul(access.rows);
                self.program.plan.extend(describe(table, &access));
                state.sorted = unsorted && access.sorted;
                if unsorted && !access.sorted {
                    self.sorter(out)?;
                }
                let (cursor, list) = self.open_table(id)?;
                let index = access.index.and_then(|place| table.indexes.get(place));
                if !access.either.is_empty() || !access.made.is_empty() {
                    return self.gathered(id, cursor, table, &access, list, state);
                }
                let (next, done) = (self.label()?, self.label()?);
                let inside = match index {
                    Some(index) => self.by_key((id, cursor), table, index, &access, done, true)?,
                    None => self.by_row(cursor, &access, done)?,
                };
                self.emit(Instruction::Clear { list })?;
                state.closes.push(Close::Loop { inside, next, done });
                state.fail = next;
                return Ok(());
            }
            SourceKind::Query(query) => *query,
            SourceKind::Recursive(query) => {
                if unsorted {
                    self.sorter(out)?;
                }
                let from = self.recursive_row(*query)?;
                let width = resolved.query(*query).columns.len();
                let to = self.registers_for(id, width)?;
                for (from, to) in (from..).zip(to..).take(width) {
                    self.emit(Instruction::Copy { from, to })?;
                }
                return Ok(());
            }
            SourceKind::Listed(listing, name) => {
                if unsorted {
                    self.sorter(out)?;
                }
                self.is_given(id, state)?;
                let columns = listing.lister().columns().len();
                let store = count(self.program.stores.len())?;
                self.program.stores.push(count(columns)?);
                let own = count(self.program.listings.len())?;
                self.program.listings.push(Arc::clone(listing));
                let pragma = listing.lister().name();
                self.program.plan.push(format!("SCAN pragma_{pragma}"));
                let name = match name {
                    None => None,
                    Some(name) => {
                        let to = self.take(1)?;
                        self.value(*name, to)?;
                        Some(to)
                    }
                };
                self.emit(Instruction::List {
                    listing: own,
                    name,
                    store,
                })?;
                let to = self.registers_for(id, columns)?;
                let place = self.take(1)?;
                return self.fetch(store, place, to, state);
            }
            SourceKind::Json { deep, given } => {
                if unsorted {
                    self.sorter(out)?;
                }
                self.is_given(id, state)?;
                let columns = Json::COLUMNS;
                let store = count(self.program.stores.len())?;
                self.program.stores.push(count(columns)?);
                let own = if *deep { "json_tree" } else { "json_each" };
                self.program.plan.push(format!("SCAN {own}"));
                let first = self.take(given.len())?;
                for (one, to) in given.iter().zip(first..) {
                    self.value(*one, to)?;
                }
                self.emit(Instruction::Json {
                    json: first,
                    path: (given.len() > 1).then_some(first.saturating_add(1)),
                    deep: *deep,
                    store,
                })?;
                let to = self.registers_for(id, columns)?;
                let place = self.take(1)?;
                return self.fetch(store, place, to, state);
            }
            SourceKind::Row(_) | SourceKind::Fired(_) => return Err(internal("a source of rows")),
        };
        if unsorted {
            self.sorter(out)?;
        }
        let of = resolved.query(query);
        let width = of.columns.len();
        // One that is needed again is better kept, but a recursive one may have no end.
        let again = self.again && !of.correlated && of.recursive.is_none();
        let kept = of.materialized == Some(true) || again;
        if first && !kept {
            // Its rows are needed once, so it can find them as they are asked for.
            self.program
                .plan
                .push(format!("CO-ROUTINE (subquery {})", query.0));
            let to = self.registers_for(id, width)?;
            let routine = self.take(2)?;
            let ended = routine.saturating_add(1);
            let start = self.coroutine(query, to, routine, ended)?;
            self.emit(Instruction::Start { routine, at: start })?;
            self.emit(Instruction::Integer {
                value: 0,
                to: ended,
            })?;
            let (top, next, done) = (self.label()?, self.label()?, self.label()?);
            self.here(top)?;
            self.emit(Instruction::Swap { routine })?;
            self.emit(Instruction::JumpIf {
                value: ended,
                at: done,
            })?;
            state.closes.push(Close::Again { top, next, done });
            state.fail = next;
            return Ok(());
        }
        self.program
            .plan
            .push(format!("SCAN (subquery {})", query.0));
        let called = self.routine(query, Use::Store)?;
        let loaded = state.loaded.iter().find(|(of, _)| *of == id);
        let ready = self.label()?;
        if let Some((_, loaded)) = loaded {
            self.emit(Instruction::JumpIf {
                value: *loaded,
                at: ready,
            })?;
        }
        self.emit(Instruction::Enter { at: called.label })?;
        if let Some((_, loaded)) = loaded {
            self.emit(Instruction::Integer {
                value: 1,
                to: *loaded,
            })?;
        }
        self.here(ready)?;
        let to = self.registers_for(id, width)?;
        let place = self.take(1)?;
        self.fetch(called.place, place, to, state)
    }

    /// Gives the columns of a source registers.
    fn registers_for(&mut self, id: SourceId, width: usize) -> Result<Register> {
        let first = self.take(width)?;
        let list = count(self.program.lists.len())?;
        let end = first.saturating_add(count(width)?);
        self.program.lists.push((first..end).collect());
        let env = self.env_mut()?;
        env.stored.insert(id, RowsOf::Registers { first, list });
        Ok(first)
    }

    /// Makes the rows of sources `NULL`s.
    fn nulls(&mut self, sources: &[SourceId]) -> Result<()> {
        for source in sources {
            let kept = self.columns_kept(*source);
            if let Some(kept) = kept {
                let list = count(self.program.lists.len())?;
                self.program.lists.push(kept);
                self.emit(Instruction::Clear { list })?;
                continue;
            }
            let (table, index, list) = match self.rows_of(*source, None)?.2 {
                RowsOf::Table(stored) => {
                    let index = stored
                        .index
                        .as_ref()
                        .map(|index| (index.cursor, index.root));
                    (Some((stored.cursor, stored.table)), index, stored.list)
                }
                RowsOf::Registers { list, .. } => (None, None, *list),
            };
            if let Some((cursor, root)) = index {
                let keyed = true;
                self.emit(Instruction::Open {
                    cursor,
                    root,
                    keyed,
                })?;
                self.emit(Instruction::NullRow { cursor })?;
            }
            if let Some((cursor, table)) = table {
                // The loops around it may never have come to where it is opened.
                self.open_cursor(cursor, table)?;
                self.emit(Instruction::NullRow { cursor })?;
            }
            self.emit(Instruction::Clear { list })?;
        }
        Ok(())
    }

    /// Ends loops.
    pub(super) fn end(&mut self, opened: Opened) -> Result<()> {
        self.close(opened.closes)
    }

    fn close(&mut self, mut closes: Vec<Close>) -> Result<()> {
        while let Some(close) = closes.pop() {
            match close {
                Close::Loop { inside, next, done } => {
                    self.here(next)?;
                    self.leave(&inside, done)?;
                    self.here(done)?;
                }
                Close::Again { top, next, done } => {
                    self.here(next)?;
                    self.emit(Instruction::Jump { at: top })?;
                    self.here(done)?;
                }
                Close::Pair { next, flags, right } => {
                    self.here(next)?;
                    if let Some(right) = right {
                        self.emit(Instruction::JumpIf {
                            value: right.last,
                            at: right.again,
                        })?;
                    }
                    self.emit(Instruction::JumpIf {
                        value: flags.alone,
                        at: flags.over,
                    })?;
                }
                Close::Partners { here, flags, nulls } => {
                    self.here(here)?;
                    self.emit(Instruction::JumpIf {
                        value: flags.matched,
                        at: flags.over,
                    })?;
                    self.emit(Instruction::Integer {
                        value: 1,
                        to: flags.alone,
                    })?;
                    self.nulls(&nulls)?;
                    self.emit(Instruction::Jump { at: flags.body })?;
                    self.here(flags.over)?;
                }
                Close::Rest { here, right, nulls } => {
                    let end = self.label()?;
                    self.here(here)?;
                    self.emit(Instruction::Integer {
                        value: 1,
                        to: right.last,
                    })?;
                    self.nulls(&nulls)?;
                    self.emit(Instruction::Integer {
                        value: 0,
                        to: right.place,
                    })?;
                    self.here(right.again)?;
                    self.emit(Instruction::Fetch {
                        store: right.store,
                        place: right.place,
                        first: right.first,
                        at: end,
                    })?;
                    self.emit(Instruction::IfMarked {
                        store: right.store,
                        place: right.place,
                        at: right.again,
                    })?;
                    self.emit(Instruction::Jump { at: right.body })?;
                    self.here(end)?;
                }
            }
        }
        Ok(())
    }
}

/// A cost, for calculations that need no exact one.
fn rounded(cost: u64) -> f64 {
    u32::try_from(cost).unwrap_or(u32::MAX).into()
}
