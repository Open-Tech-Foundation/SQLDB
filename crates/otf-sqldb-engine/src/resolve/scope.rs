//! Which names can be seen where, and what they stand for.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use otf_sqldb_syntax::{self as syntax, ExprId as Written, Name, Quote};

use super::{Context, Resolver, Rule};
use crate::error::{ErrorKind, Result};
use crate::policy::Action;
use crate::resolved::{Expr, ExprId, QueryId, SourceId};
use crate::table::{Table, folded, is_truth, same_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ScopeId(usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WithId(usize);

impl WithId {
    pub(super) fn place(self) -> usize {
        self.0
    }
}

/// A `WITH` clause.
pub(super) struct With<'a> {
    pub(super) with: &'a syntax::With,
    pub(super) parent: Option<WithId>,
    /// Those whose own query is being resolved, and what using them now is.
    pub(super) busy: BTreeMap<usize, Busy>,
}

/// Why a common table expression cannot be used just now.
#[derive(Clone)]
pub(super) enum Busy {
    /// Its first parts are being resolved.
    First,
    /// Its recursive parts are, which may use it once each, after `FROM`.
    Recursive(QueryId, Rc<[Box<str>]>),
}

/// The names of the columns of a source.
#[derive(Clone)]
pub(super) enum SourceNames {
    Table(Arc<Table>),
    Query {
        names: Rc<[Box<str>]>,
        /// The first of each name, in lower case.
        places: Rc<BTreeMap<Box<str>, usize>>,
        /// The view, or the common table expression.
        name: Option<Box<str>>,
        view: bool,
    },
    /// One row of another, and whether the host is asked about reading it.
    Row(Rc<SourceNames>, bool),
}

impl SourceNames {
    pub(super) fn of_query(names: Rc<[Box<str>]>, name: Option<Box<str>>, view: bool) -> Self {
        let mut places = BTreeMap::new();
        for (place, name) in names.iter().enumerate() {
            places.entry(folded(name)).or_insert(place);
        }
        Self::Query {
            names,
            places: Rc::new(places),
            name,
            view,
        }
    }

    pub(super) fn column(&self, name: &str) -> Option<usize> {
        match self {
            Self::Table(table) => table.column(name),
            Self::Query { places, .. } => places.get(&*folded(name)).copied(),
            Self::Row(of, _) => of.column(name),
        }
    }

    pub(super) fn width(&self) -> usize {
        match self {
            Self::Table(table) => table.columns.len(),
            Self::Query { names, .. } => names.len(),
            Self::Row(of, _) => of.width(),
        }
    }

    pub(super) fn column_name(&self, place: usize) -> Option<&str> {
        match self {
            Self::Table(table) => table.columns.get(place).map(|column| &*column.name),
            Self::Query { names, .. } => names.get(place).map(|name| &**name),
            Self::Row(of, _) => of.column_name(place),
        }
    }

    /// What its row number is called in a result.
    pub(super) fn rowid_name(&self) -> &str {
        match self {
            Self::Table(table) => table
                .rowid_column
                .and_then(|column| self.column_name(column))
                .unwrap_or("rowid"),
            Self::Query { .. } => "rowid",
            Self::Row(of, _) => of.rowid_name(),
        }
    }

    pub(super) fn has_rowid(&self) -> bool {
        match self {
            Self::Table(table) => !table.without_rowid(),
            Self::Query { .. } => false,
            Self::Row(of, _) => of.has_rowid(),
        }
    }

    /// The table or view, for the host to decide about.
    pub(super) fn stored(&self) -> Option<&str> {
        match self {
            Self::Table(table) => Some(&table.name),
            Self::Query { name, view, .. } => name.as_deref().filter(|_| *view),
            Self::Row(of, asked) => of.stored().filter(|_| *asked),
        }
    }

    /// The table, if its columns may have to be calculated.
    fn table(&self) -> Option<&Table> {
        match self {
            Self::Table(table) => Some(table),
            Self::Row(of, true) => of.table(),
            Self::Query { .. } | Self::Row(..) => None,
        }
    }

    pub(super) fn name(&self) -> Option<&str> {
        match self {
            Self::Table(table) => Some(&table.name),
            Self::Query { name, .. } => name.as_deref(),
            Self::Row(of, _) => of.name(),
        }
    }

    fn is_named(&self, name: &str) -> bool {
        self.name().is_some_and(|own| {
            same_name(own, name)
                || same_name(own, "sqlite_schema") && same_name(name, "sqlite_master")
        })
    }
}

/// What a name stands for.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Target {
    Column(SourceId, usize),
    Rowid(SourceId),
    /// The first of these that is not `NULL`.
    Coalesce(Vec<Target>),
}

/// An item after `FROM`, as names are looked up in it.
#[derive(Clone)]
pub(super) struct Visible {
    pub(super) left: bool,
    pub(super) right: bool,
    /// The columns of its `USING`, in lower case.
    pub(super) using: Vec<Box<str>>,
    pub(super) alias: Option<Box<str>>,
    pub(super) content: Content,
}

#[derive(Clone)]
pub(super) enum Content {
    Source(SourceId, SourceNames),
    /// Joins in brackets, whose tables keep their names.
    Nested(Rc<Entries>),
}

/// The columns of joins in brackets.
#[derive(Default)]
pub(super) struct Entries {
    pub(super) all: Vec<Entry>,
    /// Those of each name, in lower case.
    places: BTreeMap<Box<str>, Vec<usize>>,
    shown: BTreeMap<Box<str>, usize>,
}

#[derive(Clone)]
pub(super) struct Entry {
    /// The table by which it can be named. `None` for a `USING` column, which is
    /// of no one table.
    pub(super) table: Option<Box<str>>,
    /// Whether that is its own name and no alias.
    pub(super) unnamed: bool,
    /// Whether that table can be called `main.table`.
    pub(super) stored: bool,
    pub(super) name: Box<str>,
    /// The name in the result of `*`, which no other has.
    pub(super) shown: Box<str>,
    pub(super) target: Target,
    pub(super) rowid: bool,
    /// Left out of `*`, as a `USING` column has its value.
    pub(super) hidden: bool,
}

impl Entries {
    pub(super) fn new(all: Vec<Entry>) -> Self {
        let mut entries = Self::default();
        for (place, entry) in all.iter().enumerate() {
            let places = entries.places.entry(folded(&entry.name)).or_default();
            places.push(place);
            if !entry.rowid {
                let shown = entries.shown.entry(folded(&entry.shown));
                shown.or_insert(place);
            }
        }
        entries.all = all;
        entries
    }

    fn named(&self, name: &str) -> impl Iterator<Item = &Entry> {
        let places = self.places.get(&*folded(name)).map(Vec::as_slice);
        let places = places.unwrap_or_default().iter();
        places.filter_map(|place| self.all.get(*place))
    }

    /// The table that is called so without an alias.
    pub(super) fn own_table(&self, name: &str) -> Option<&str> {
        let own = |entry: &Entry| {
            let table = entry.table.as_deref().filter(|_| entry.unnamed)?;
            same_name(table, name).then_some(())
        };
        self.all
            .iter()
            .find(|entry| own(entry).is_some())
            .and_then(|entry| entry.table.as_deref())
    }

    fn shown(&self, name: &str) -> Option<&Entry> {
        self.all.get(*self.shown.get(&*folded(name))?)
    }
}

impl Visible {
    /// A column by its name in the item as a whole.
    pub(super) fn column(&self, name: &str) -> Option<Target> {
        match &self.content {
            Content::Source(source, names) => Some(Target::Column(*source, names.column(name)?)),
            Content::Nested(entries) => Some(entries.shown(name)?.target.clone()),
        }
    }

    pub(super) fn joins_by(&self, name: &str) -> bool {
        self.using.iter().any(|using| same_name(using, name))
    }

    /// Whether `table.` before a column can mean this item.
    fn is_called(&self, schema: Within<'_>, table: &str) -> bool {
        let names = match &self.content {
            Content::Source(_, names) => Some(names),
            Content::Nested(_) => None,
        };
        let stored = |names: &SourceNames| {
            !matches!(names, SourceNames::Row(..)) && names.stored().is_some()
        };
        if !schema.has(names.is_some_and(stored)) {
            return false;
        }
        match &self.alias {
            Some(alias) => same_name(alias, table),
            None => names.is_some_and(|names| names.is_named(table)),
        }
    }
}

/// The columns of a query's result, as its other clauses see them.
#[derive(Debug, Clone, Copy)]
pub(super) struct ResultColumn {
    pub(super) expr: ExprId,
    /// Whether it is one of those that a `*` stands for.
    pub(super) starred: bool,
    /// Whether an aggregate, or a window function, of this query is in it.
    pub(super) aggregate: bool,
    pub(super) window: bool,
    /// Whether it uses the query's own tables, and the last item it uses.
    pub(super) own: bool,
    pub(super) last: Option<usize>,
}

/// Names that a query, or joins in brackets, can use.
#[derive(Default)]
pub(super) struct Scope<'a> {
    pub(super) parent: Option<ScopeId>,
    pub(super) items: Rc<Vec<Visible>>,
    pub(super) results: Vec<ResultColumn>,
    /// The first result of each name, in lower case.
    pub(super) aliases: BTreeMap<Box<str>, usize>,
    /// Whether the clause being resolved sees the results.
    pub(super) sees_results: bool,
    /// Whether an aggregate may stand in this clause, and a window function.
    pub(super) aggregate: bool,
    pub(super) window: bool,
    /// Whether an aggregate can only be of a query further out.
    pub(super) ungrouped: bool,
    /// Whether it is the one row that `RETURNING` shows, which is never a group.
    pub(super) row: bool,
    pub(super) aggregates: Vec<ExprId>,
    pub(super) windows: Vec<ExprId>,
    /// What its `WINDOW` clause defines.
    pub(super) defined: Vec<(&'a str, super::expr::Defined<'a>)>,
    /// The row that an upsert calls `excluded`.
    pub(super) excluded: Option<SourceId>,
    /// Something in it uses a scope further out.
    pub(super) correlated: bool,
    /// The last item that the `ON` being resolved may use.
    pub(super) most: Option<usize>,
    /// The last item used since this was cleared.
    pub(super) last: Option<usize>,
}

pub(super) fn is_rowid(name: &str) -> bool {
    ["rowid", "oid", "_rowid_"]
        .iter()
        .any(|known| same_name(known, name))
}

/// What a scope has of a name.
enum Matches {
    None,
    One(Target, usize),
    Many,
}

/// The name of a column, with those before it.
#[derive(Clone, Copy)]
pub(super) struct Path<'n> {
    pub(super) schema: Within<'n>,
    pub(super) table: Option<&'n str>,
    pub(super) column: &'n str,
}

/// Which tables a [`Path`] can mean.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Within<'n> {
    Any,
    /// Those of a schema.
    Schema(&'n str),
    /// Subqueries and the like, which are in none.
    None,
}

impl Within<'_> {
    fn has(self, stored: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Schema(_) => stored,
            Self::None => !stored,
        }
    }
}

impl std::fmt::Display for Path<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Within::Schema(schema) = self.schema {
            write!(f, "{schema}.")?;
        }
        if let Some(table) = self.table {
            write!(f, "{table}.")?;
        }
        f.write_str(self.column)
    }
}

/// The columns of a name found so far in one scope.
#[derive(Default)]
struct Tally {
    found: Option<(Target, usize)>,
    /// Those before it in a full join.
    joined: Vec<Target>,
    count: usize,
    rowids: usize,
    rowid: Option<(Target, usize)>,
}

impl Tally {
    /// Adds a column, by SQLite's rules for `USING`: of columns joined so, an
    /// inner or left join takes the first, a right join the last, and a full join
    /// the first that is not `NULL`.
    fn add(&mut self, item: &Visible, place: usize, name: &str, target: Target) {
        if self.count > 0 {
            let within = self.found.as_ref().is_some_and(|(_, last)| *last == place);
            if !item.joins_by(name) || within {
                self.joined.clear();
            } else if !item.right {
                return;
            } else if !item.left {
                self.count = 0;
                self.joined.clear();
            } else if let Some((target, _)) = self.found.take() {
                self.joined.push(target);
            }
        }
        self.count = self.count.saturating_add(1);
        self.found = Some((target, place));
    }

    fn add_rowid(&mut self, place: usize, target: Target) {
        // A column goes before any row number.
        if self.count == 0 {
            self.rowids = self.rowids.saturating_add(1);
            self.rowid = Some((target, place));
        }
    }

    fn matches(mut self) -> Matches {
        if self.count == 0 {
            return match self.rowid {
                Some((target, place)) if self.rowids == 1 => Matches::One(target, place),
                Some(_) => Matches::Many,
                None => Matches::None,
            };
        }
        match self.found {
            Some((target, place)) if self.count == 1 => Matches::One(target, place),
            Some((target, place)) if self.joined.len().checked_add(1) == Some(self.count) => {
                self.joined.push(target);
                Matches::One(Target::Coalesce(self.joined), place)
            }
            _ => Matches::Many,
        }
    }
}

/// Finds a column in one scope.
fn matches(items: &[Visible], path: Path<'_>) -> Matches {
    let mut tally = Tally::default();
    if let Within::Schema(name) = path.schema
        && !same_name(name, "main")
    {
        return Matches::None;
    }
    let rowid = is_rowid(path.column);
    for (place, item) in items.iter().enumerate() {
        if let Content::Nested(entries) = &item.content {
            let same = |entry: &&Entry| match (path.table, &entry.table) {
                (None, _) => true,
                (Some(table), Some(own)) => path.schema.has(entry.stored) && same_name(own, table),
                (Some(_), None) => false,
            };
            let mut hit = false;
            let named = entries.named(path.column).filter(|entry| !entry.rowid);
            for entry in named.filter(same) {
                hit = true;
                tally.add(item, place, path.column, entry.target.clone());
                if entry.table.is_none() {
                    break;
                }
            }
            if rowid {
                let own = entries.all.iter().filter(|entry| entry.rowid);
                for entry in own.filter(same) {
                    tally.add_rowid(place, entry.target.clone());
                }
            }
            if hit || path.table.is_none() {
                continue;
            }
        }
        if path
            .table
            .is_some_and(|table| !item.is_called(path.schema, table))
        {
            continue;
        }
        if let Some(target) = item.column(path.column) {
            tally.add(item, place, path.column, target);
        }
        if let Content::Source(source, names) = &item.content
            && rowid
            && names.has_rowid()
        {
            tally.add_rowid(place, Target::Rowid(*source));
        }
    }
    tally.matches()
}

/// What a name stands for in these items, if just one thing.
pub(super) fn target(items: &[Visible], path: Path<'_>) -> Option<Target> {
    match matches(items, path) {
        Matches::One(target, _) => Some(target),
        _ => None,
    }
}

impl<'a> Resolver<'a> {
    pub(super) fn push_scope(&self, scope: Scope<'a>) -> ScopeId {
        let mut state = self.state.borrow_mut();
        state.scopes.push(scope);
        ScopeId(state.scopes.len().saturating_sub(1))
    }

    /// Reads or changes a scope.
    pub(super) fn in_scope<T: Default>(
        &self,
        id: ScopeId,
        action: impl FnOnce(&mut Scope<'a>) -> T,
    ) -> T {
        let mut state = self.state.borrow_mut();
        state.scopes.get_mut(id.0).map(action).unwrap_or_default()
    }

    pub(super) fn push_with(&self, with: &'a syntax::With, parent: Option<WithId>) -> WithId {
        let mut state = self.state.borrow_mut();
        state.withs.push(With {
            with,
            parent,
            busy: BTreeMap::new(),
        });
        WithId(state.withs.len().saturating_sub(1))
    }

    pub(super) fn set_busy(&self, (with, place): (WithId, usize), busy: Option<Busy>) {
        let mut state = self.state.borrow_mut();
        if let Some(with) = state.withs.get_mut(with.0) {
            match busy {
                Some(busy) => with.busy.insert(place, busy),
                None => with.busy.remove(&place),
            };
        }
    }

    pub(super) fn busy(&self, (with, place): (WithId, usize)) -> Option<Busy> {
        let state = self.state.borrow();
        state.withs.get(with.0)?.busy.get(&place).cloned()
    }

    /// The name of a common table expression.
    pub(super) fn common_at(&self, with: WithId, place: usize) -> Option<&'a str> {
        let state = self.state.borrow();
        let table = state.withs.get(with.0)?.with.tables.get(place)?;
        Some(&table.name.text)
    }

    /// The nearest common table expression of that name.
    pub(super) fn common(
        &self,
        mut with: Option<WithId>,
        name: &str,
    ) -> Option<(WithId, usize, &'a syntax::CommonTable, Option<Busy>)> {
        let state = self.state.borrow();
        while let Some(id) = with {
            let own = state.withs.get(id.0)?;
            let mut tables = own.with.tables.iter().enumerate();
            if let Some((place, table)) =
                tables.find(|(_, table)| same_name(&table.name.text, name))
            {
                return Some((id, place, table, own.busy.get(&place).cloned()));
            }
            with = own.parent;
        }
        None
    }

    /// What a name stands for, from the innermost scope outwards. `None` if
    /// nothing has it.
    pub(super) fn look_up(
        &self,
        context: Context<'a>,
        at: Written,
        path: Path<'_>,
    ) -> Result<Option<ExprId>> {
        let named = |value: Result<ExprId>, item: Option<&Visible>| {
            let value = value?;
            if let syntax::Expr::Column { table, column, .. } = context.tree.expr(at) {
                self.note_value(context, column, value);
                if let (Some(table), Some(item)) = (table, item) {
                    self.note_table(context, table, item);
                }
            }
            Ok(Some(value))
        };
        let mut next = context.scope;
        while let Some(id) = next {
            let (items, parent) =
                self.in_scope(id, |scope| (Rc::clone(&scope.items), scope.parent));
            // A name of its own goes before a table's row number, not its columns.
            let found = matches(&items, path);
            let excluded = self.in_scope(id, |scope| scope.excluded);
            if matches!(found, Matches::None | Matches::One(Target::Rowid(_), _)) {
                if let Some(target) = self.of_trigger(context, path) {
                    return named(self.value(context, &target), None);
                }
                if let Some(target) = self.of_row(excluded, "excluded", path) {
                    self.uses(context, id, None, at)?;
                    return named(self.value(context, &target), None);
                }
            }
            match found {
                // What is fixed cannot be the row number, except by its column.
                Matches::One(Target::Rowid(_), _)
                    if matches!(context.rule, Rule::Generated | Rule::Index) => {}
                Matches::One(target, place) => {
                    self.uses(context, id, Some(place), at)?;
                    return named(self.value(context, &target), items.get(place));
                }
                Matches::Many => {
                    let kind = ErrorKind::Ambiguous(path.to_string());
                    return Err(self.fail(context, Some(at), kind));
                }
                Matches::None => {}
            }
            if path.table.is_none()
                && let Some(expr) = self.result_named(context, id, at, path.column)?
            {
                return Ok(Some(expr));
            }
            next = parent;
        }
        match self.of_trigger(context, path) {
            Some(target) => named(self.value(context, &target), None),
            None => Ok(None),
        }
    }

    /// A column of `NEW` or `OLD`.
    fn of_trigger(&self, context: Context<'a>, path: Path<'_>) -> Option<Target> {
        let rows = context.rows?;
        self.of_row(rows.new, "new", path)
            .or_else(|| self.of_row(rows.old, "old", path))
    }

    /// A column of a row that has a name of its own.
    fn of_row(&self, row: Option<SourceId>, name: &str, path: Path<'_>) -> Option<Target> {
        let row = row?;
        if path.schema != Within::Any || !same_name(path.table?, name) {
            return None;
        }
        let state = self.state.borrow();
        let names = state.names.get(row.0 as usize)?;
        match names.column(path.column) {
            Some(column) => Some(Target::Column(row, column)),
            None if is_rowid(path.column) && names.has_rowid() => Some(Target::Rowid(row)),
            None => None,
        }
    }

    /// Notes that a scope is used from a place inside it.
    fn uses(
        &self,
        context: Context<'a>,
        id: ScopeId,
        item: Option<usize>,
        at: Written,
    ) -> Result<()> {
        let allowed = self.in_scope(id, |scope| {
            scope.last = scope.last.max(item);
            scope.most.is_none_or(|most| item <= Some(most))
        });
        if !allowed {
            return Err(self.invalid(context, at, "ON clause references tables to its right"));
        }
        self.state.borrow_mut().found.push(id);
        let mut inner = context.scope;
        while let Some(scope) = inner.filter(|scope| *scope != id) {
            inner = self.in_scope(scope, |scope| {
                scope.correlated = true;
                scope.parent
            });
        }
        Ok(())
    }

    /// A column of the result that this name is given to.
    fn result_named(
        &self,
        context: Context<'a>,
        id: ScopeId,
        at: Written,
        name: &str,
    ) -> Result<Option<ExprId>> {
        let found = self.in_scope(id, |scope| {
            let place = scope.aliases.get(&*folded(name))?;
            let result = scope.results.get(*place).filter(|_| scope.sees_results)?;
            let aggregate = scope.aggregate && !scope.ungrouped;
            Some((*result, aggregate, scope.window))
        });
        let Some((result, aggregate, window)) = found else {
            return Ok(None);
        };
        if result.aggregate && !aggregate {
            let why = format!("misuse of aliased aggregate {name}");
            return Err(self.invalid(context, at, why));
        }
        if result.window && !(window && context.scope == Some(id)) {
            let why = format!("misuse of aliased window function {name}");
            return Err(self.invalid(context, at, why));
        }
        if result.own {
            self.uses(context, id, result.last, at)?;
        }
        if result.starred
            && let syntax::Expr::Column { column, .. } = context.tree.expr(at)
        {
            self.note_value(context, column, result.expr);
        }
        Ok(Some(result.expr))
    }

    /// The value of a column, once the host allows it.
    pub(super) fn value(&self, context: Context<'a>, target: &Target) -> Result<ExprId> {
        let one = |target: &Target| {
            let (source, place, expr) = match target {
                Target::Column(source, place) => {
                    (*source, Some(*place), Expr::Column(*source, *place))
                }
                Target::Rowid(source) => (*source, None, Expr::Rowid(*source)),
                // Those are made of columns only.
                Target::Coalesce(_) => return Err(ErrorKind::Limit("nesting").into()),
            };
            let names = self.state.borrow().names.get(source.0 as usize).cloned();
            if let Some(names) = &names
                && let Some(table) = names.stored()
            {
                let column = match place {
                    Some(place) => names.column_name(place).unwrap_or_default(),
                    None => names.rowid_name(),
                };
                self.check(context, Action::ReadColumn { table, column })?;
            }
            if let Some(place) = place
                && !context.still
                && let Some(table) = names.as_ref().and_then(SourceNames::table)
                && let Some(table) = self.schema.table(&table.name)
            {
                self.needs(table, place, context.quiet);
            }
            self.push(expr)
        };
        let Target::Coalesce(targets) = target else {
            return one(target);
        };
        // One in brackets may itself be the first of several.
        let mut values = Vec::new();
        let mut left: Vec<&Target> = targets.iter().rev().collect();
        while let Some(target) = left.pop() {
            match target {
                Target::Coalesce(targets) => left.extend(targets.iter().rev()),
                target => values.push(one(target)?),
            }
        }
        self.push(Expr::Coalesce(values))
    }

    /// The value of a name in an expression.
    pub(super) fn name(
        &self,
        context: Context<'a>,
        at: Written,
        path: Path<'_>,
        column: &Name,
    ) -> Result<ExprId> {
        if path.table.is_some() && matches!(context.rule, Rule::Generated | Rule::Index) {
            let why = format!("the \".\" operator prohibited in {}", context.rule.place());
            return Err(self.invalid(context, at, why));
        }
        if let Some(found) = self.look_up(context, at, path)? {
            return Ok(found);
        }
        if path.table.is_none() {
            // Old schemas have strings in double quotes.
            if column.quote == Quote::Double && context.inside.is_some() && !context.strict {
                self.note_name(context, column, super::Meaning::Text);
                let text = syntax::Literal::Text(column.text.clone());
                return self.push(Expr::Literal(text));
            }
            if let Some(truth) = is_truth(column) {
                let number = syntax::Literal::Integer(i64::from(truth));
                return self.push(Expr::Literal(number));
            }
        }
        let kind = ErrorKind::NoSuch {
            what: "column",
            name: path.to_string(),
        };
        Err(self.fail(context, Some(at), kind))
    }

    /// The scope an aggregate belongs to: the innermost of those whose tables its
    /// arguments use, which were found since `mark`. What `RETURNING` shows is one row
    /// and no group, so there it is the query that it stands in.
    pub(super) fn owner(&self, scope: ScopeId, mark: usize) -> ScopeId {
        let state = self.state.borrow();
        let found = state.found.get(mark..).unwrap_or_default();
        let mut next = Some(scope);
        while let Some(id) = next {
            let own = state.scopes.get(id.0);
            if found.contains(&id) && own.is_some_and(|own| !own.row) {
                return id;
            }
            next = own.and_then(|own| own.parent);
        }
        scope
    }
}
