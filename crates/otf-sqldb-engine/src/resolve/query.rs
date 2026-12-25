//! Queries: their parts, results and order.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use otf_sqldb_syntax::{self as syntax, Child, Compound, Core, ExprId as Written, Literal, Unary};

use super::expr::{order, outer_collation, uncollated};
use super::scope::{
    Busy, Content, Path, ResultColumn, Scope, ScopeId, SourceNames, Target, Visible, WithId, Within,
};
use super::{Answer, Context, Request, Resolver, ResultNames, Rule};
use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::resolved::{
    Expr, ExprId, Item, Join, Key, Order, Part, Query, QueryColumn, QueryId, Resolved, Select,
    Source, SourceKind,
};
use crate::table::{folded, same_name};

/// Gives names that others have a number, as SQLite does: `a`, `a:1`, `a:2`. Says
/// too which of them stood after one that `is_using`.
pub(super) fn unique(
    names: Vec<Box<str>>,
    is_using: impl Fn(usize) -> bool,
) -> (Vec<Box<str>>, Vec<bool>) {
    let mut seen: BTreeMap<Box<str>, usize> = BTreeMap::new();
    let mut next: BTreeMap<Box<str>, usize> = BTreeMap::new();
    let mut result = Vec::with_capacity(names.len());
    let mut after = vec![false; names.len()];
    for (place, name) in names.into_iter().enumerate() {
        let mut name = name;
        while let Some(owner) = seen.get(&folded(&name)) {
            if let Some(after) = after.get_mut(place) {
                *after |= is_using(*owner);
            }
            let base = match name.rsplit_once(':') {
                Some((base, number))
                    if !base.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    base
                }
                _ => &name,
            };
            let number = next.entry(folded(base)).or_default();
            *number = number.saturating_add(1);
            name = format!("{base}:{number}").into();
        }
        seen.insert(folded(&name), place);
        result.push(name);
    }
    (result, after)
}

/// What a column of a result can be called.
struct Named {
    /// By `AS`, or by `*`.
    alias: Option<Box<str>>,
    /// A column's name as written.
    column: Option<Box<str>>,
    /// Its text.
    text: Option<Box<str>>,
}

/// One part of a query, as the rest of the query needs it.
struct Resulting {
    scope: ScopeId,
    names: Vec<Named>,
}

/// The number that an expression is just written as, if small enough for a column.
fn column_number(tree: &syntax::Tree, mut expr: Written) -> Option<i64> {
    let mut negative = false;
    loop {
        match tree.expr(expr) {
            syntax::Expr::Literal(Literal::Integer(value)) => {
                let value = i64::from(i32::try_from(*value).ok()?);
                return if negative {
                    value.checked_neg()
                } else {
                    Some(value)
                };
            }
            syntax::Expr::Unary(Unary::Plus, inner) => expr = *inner,
            syntax::Expr::Unary(Unary::Minus, inner) => {
                negative = !negative;
                expr = *inner;
            }
            _ => return None,
        }
    }
}

/// Whether an expression has a query in it. For SQLite the list that a row is looked
/// for in is one.
fn has_query(tree: &syntax::Tree, expr: Written) -> bool {
    let mut left = vec![expr];
    let mut found = false;
    while let Some(expr) = left.pop() {
        if let syntax::Expr::In { value, .. } = tree.expr(expr)
            && matches!(tree.expr(*value), syntax::Expr::Row(_))
        {
            return true;
        }
        tree.expr(expr).children(&mut |child| match child {
            Child::Expr(expr) => left.push(expr),
            _ => found = true,
        });
    }
    found
}

impl<'a> Resolver<'a> {
    pub(super) async fn query_part(
        &self,
        mut context: Context<'a>,
        id: syntax::SelectId,
        common: Option<(WithId, usize)>,
    ) -> Result<(QueryId, ResultNames)> {
        let met = self.met();
        let select = context.tree.select(id);
        if let Some(with) = &select.with {
            self.check_with(context, with)?;
            context.with = Some(self.push_with(with, context.with));
        }
        let query = self.push_query()?;
        let recursive = common.and_then(|common| self.first_recursive(context, select, common));
        let cores = std::iter::once((None, &select.first)).chain(
            select
                .rest
                .iter()
                .map(|(compound, core)| (Some(*compound), core)),
        );
        // A limit is one number for all rows, so sees no names.
        let outside = Context {
            scope: None,
            ..context
        };
        let mut limits = [None, None];
        for (written, limit) in [select.limit, select.offset].into_iter().zip(&mut limits) {
            if let Some(written) = written {
                *limit = Some(self.scalar(outside, written).await?);
            }
        }
        let alone = select.rest.is_empty();
        let mut parts: Vec<(Option<Compound>, Part)> = Vec::new();
        let mut results: Vec<Resulting> = Vec::new();
        let mut order_by = Vec::new();
        let mut first_recursive = None;
        for (place, (compound, core)) in cores.enumerate() {
            let own = common.filter(|_| recursive.is_some_and(|first| place >= first));
            if let Some(common) = own.filter(|_| recursive == Some(place)) {
                self.start_recursion(context, common, query, &results)?;
                first_recursive = Some(parts.len());
            }
            let (result, part) = match core {
                Core::Values(rows) => self.values(context, rows).await?,
                Core::Query(core) => {
                    let terms = alone.then_some((select.order_by.as_slice(), &mut order_by));
                    self.core(context, core, own, terms).await?
                }
            };
            if let Some(first) = results.first()
                && first.names.len() != result.names.len()
            {
                let compound = match compound {
                    Some(Compound::UnionAll) => "UNION ALL",
                    Some(Compound::Intersect) => "INTERSECT",
                    Some(Compound::Except) => "EXCEPT",
                    _ => "UNION",
                };
                let why = format!(
                    "SELECTs to the left and right of {compound} do not have the same number of result columns"
                );
                return Err(self.invalid(context, None, why));
            }
            let part = match part {
                Part::Values(rows) if compound.is_some() && rows.len() > 1 => {
                    self.wrapped(rows, result.scope, met)?
                }
                part => part,
            };
            parts.push((compound, part));
            results.push(result);
        }
        if !alone || matches!(select.first, Core::Values(_)) {
            order_by = self.compound_order(context, select, &results, &parts)?;
        }
        let correlated = results
            .iter()
            .any(|result| self.in_scope(result.scope, |scope| scope.correlated));
        let correlated = correlated || self.met() != met;
        let columns = columns(&self.state.borrow().out, &parts)?;
        let [limit, offset] = limits;
        self.with_query(query, |query| {
            *query = Query {
                parts,
                order_by,
                limit,
                offset,
                columns,
                correlated,
                recursive: first_recursive,
                materialized: None,
            };
        });
        let names = results
            .into_iter()
            .next()
            .map(|result| self.names(query, result.names))
            .unwrap_or_default();
        Ok((query, names))
    }

    /// `SELECT * FROM (VALUES …)`. After `UNION` and the like, several rows are a
    /// query of their own, whose columns have a type together.
    fn wrapped(&self, rows: Vec<Vec<ExprId>>, scope: ScopeId, met: usize) -> Result<Part> {
        let parts = vec![(None, Part::Values(rows))];
        let columns = columns(&self.state.borrow().out, &parts)?;
        let width = columns.len();
        let correlated = self.in_scope(scope, |scope| scope.correlated) || self.met() != met;
        let query = self.push_query()?;
        self.with_query(query, |query| {
            query.parts = parts;
            query.columns = columns;
            query.correlated = correlated;
        });
        let source = Source {
            kind: SourceKind::Query(query),
            indexed: None,
        };
        let names = SourceNames::of_query((0..width).map(numbered).collect(), None, false);
        let source = self.push_source(source, names)?;
        let columns = (0..width).map(|column| self.push(Expr::Column(source, column)));
        Ok(Part::Select(Box::new(Select {
            columns: columns.collect::<Result<_>>()?,
            from: vec![Join {
                left: false,
                right: false,
                cross: false,
                item: Item::Source(source),
                on: Vec::new(),
            }],
            ..Select::default()
        })))
    }

    /// The first of the last parts that use the common table expression they are
    /// the body of. All after it must too.
    fn first_recursive(
        &self,
        context: Context<'a>,
        select: &'a syntax::Select,
        (with, place): (WithId, usize),
    ) -> Option<usize> {
        let name = self.common_at(with, place)?;
        let (last, _) = select.rest.last()?;
        if !matches!(last, Compound::Union | Compound::UnionAll) {
            return None;
        }
        let mut first = None;
        for (place, (compound, core)) in select.rest.iter().enumerate().rev() {
            let Core::Query(core) = core else { break };
            if compound != last || !core.from.is_some_and(|from| uses(context.tree, from, name)) {
                break;
            }
            first = place.checked_add(1);
        }
        first
    }

    /// Lets the parts that follow use what those before have found.
    fn start_recursion(
        &self,
        context: Context<'a>,
        common: (WithId, usize),
        query: QueryId,
        results: &[Resulting],
    ) -> Result<()> {
        let table = {
            let state = self.state.borrow();
            let with = state.withs.get(common.0.place()).map(|with| with.with);
            with.and_then(|with| with.tables.get(common.1))
        };
        let (Some(table), Some(first)) = (table, results.first()) else {
            return Err(ErrorKind::Limit("nesting").into());
        };
        let names = written(&first.names);
        let count = names.len();
        let names = self.common_names(context, table, names)?;
        // Nothing is known of the values yet.
        self.with_query(query, |query| {
            query.columns = vec![QueryColumn::default(); count];
        });
        self.set_busy(common, Some(Busy::Recursive(query, names)));
        Ok(())
    }

    async fn values(
        &self,
        context: Context<'a>,
        rows: &'a [Vec<Written>],
    ) -> Result<(Resulting, Part)> {
        let one = rows.len() == 1;
        let scope = self.push_scope(Scope {
            parent: context.scope,
            aggregate: true,
            // Several rows are never one group.
            ungrouped: !one,
            window: true,
            ..Scope::default()
        });
        let inside = Context {
            scope: Some(scope),
            ..context
        };
        let width = rows.first().map(Vec::len).unwrap_or_default();
        if width > self.limits.columns {
            return Err(self.fail(context, None, ErrorKind::Limit("columns in a result")));
        }
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != width {
                let why = "all VALUES must have the same number of terms";
                return Err(self.invalid(context, row.first().copied(), why));
            }
            values.push(self.scalars(inside, row).await?);
        }
        let (aggregates, windows) = self.in_scope(scope, |scope| {
            (
                std::mem::take(&mut scope.aggregates),
                std::mem::take(&mut scope.windows),
            )
        });
        let part = if one && !(aggregates.is_empty() && windows.is_empty()) {
            Part::Select(Box::new(Select {
                columns: values.pop().unwrap_or_default(),
                grouped: !aggregates.is_empty(),
                aggregates,
                windows,
                ..Select::default()
            }))
        } else {
            Part::Values(values)
        };
        let first = rows.first().map(Vec::as_slice).unwrap_or_default();
        let names = first.iter().map(|value| Named {
            alias: None,
            column: match context.tree.expr(uncollated(context.tree, *value)) {
                syntax::Expr::Column { column, .. } => Some(column.text.clone()),
                _ => None,
            },
            text: None,
        });
        let names = names.collect();
        Ok((Resulting { scope, names }, part))
    }

    /// `SELECT …`. The terms are those of its `ORDER BY`, unless other parts
    /// follow, and where they go.
    async fn core(
        &self,
        outside: Context<'a>,
        core: &'a syntax::Query,
        common: Option<(WithId, usize)>,
        terms: Option<(&'a [syntax::Ordering], &mut Vec<Order>)>,
    ) -> Result<(Resulting, Part)> {
        let (scope, mut joins, flat) = match core.from {
            Some(from) => self.from(outside, from, common).await?,
            None => {
                let scope = self.push_scope(Scope {
                    parent: outside.scope,
                    ..Scope::default()
                });
                (scope, Vec::new(), Vec::new())
            }
        };
        let context = Context {
            scope: Some(scope),
            ..outside
        };
        let defined = self.define_windows(context, &core.windows)?;
        let allow = |aggregate, window| {
            self.in_scope(scope, |scope| {
                scope.aggregate = aggregate;
                scope.window = window;
            });
        };
        self.in_scope(scope, |scope| scope.defined = defined);
        allow(true, true);
        let mut names = Vec::with_capacity(core.columns.len());
        for column in &core.columns {
            self.result(context, scope, column, &mut names).await?;
            if names.len() > self.limits.columns {
                return Err(self.fail(context, None, ErrorKind::Limit("columns in a result")));
            }
        }
        let grouped =
            !core.group_by.is_empty() || self.in_scope(scope, |scope| !scope.aggregates.is_empty());
        self.in_scope(scope, |scope| {
            scope.sees_results = true;
            for (place, name) in names.iter().enumerate() {
                if let Some(alias) = &name.alias {
                    scope.aliases.entry(folded(alias)).or_insert(place);
                }
            }
        });

        allow(grouped, false);
        let having = match core.having {
            Some(having) if !grouped => {
                let why = "HAVING clause on a non-aggregate query";
                return Err(self.invalid(context, having, why));
            }
            Some(having) => Some(self.scalar(context, having).await?),
            None => None,
        };
        allow(false, false);
        self.conditions(outside, scope, &flat, &mut joins).await?;
        let filter = match core.filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        // An aggregate that groups can only be of a query further out.
        self.in_scope(scope, |scope| {
            (scope.aggregate, scope.ungrouped) = (true, true)
        });
        let mut group_by = Vec::with_capacity(core.group_by.len());
        for (place, term) in core.group_by.iter().enumerate() {
            group_by.push(self.term(context, scope, *term, place, "GROUP").await?);
        }
        self.in_scope(scope, |scope| scope.ungrouped = false);
        // Without tables there is at most one row, which needs no order. The terms
        // must still mean something, and as much as with tables.
        let orderless = core.from.is_none();
        allow(grouped, true);
        let marks = self.in_scope(scope, |scope| (scope.aggregates.len(), scope.windows.len()));
        if let Some((terms, orders)) = terms {
            for (place, term) in terms.iter().enumerate() {
                let expr = self.term(context, scope, term.expr, place, "ORDER").await?;
                orders.push(order(Key::Expr(expr), term));
            }
            if orderless {
                orders.clear();
                self.in_scope(scope, |scope| {
                    scope.aggregates.truncate(marks.0);
                    scope.windows.truncate(marks.1);
                });
            }
        }
        allow(false, false);

        let (columns, aggregates, windows) = self.in_scope(scope, |scope| {
            (
                scope.results.iter().map(|result| result.expr).collect(),
                std::mem::take(&mut scope.aggregates),
                std::mem::take(&mut scope.windows),
            )
        });
        if common.is_some() {
            let what = if grouped {
                Some("recursive aggregate queries not supported")
            } else if windows.is_empty() {
                None
            } else {
                Some("cannot use window functions in recursive queries")
            };
            if let Some(why) = what {
                return Err(self.invalid(context, None, why));
            }
        }
        let part = Part::Select(Box::new(Select {
            distinct: core.distinct,
            columns,
            from: joins,
            filter,
            grouped,
            group_by,
            having,
            aggregates,
            windows,
        }));
        Ok((Resulting { scope, names }, part))
    }

    /// One column of a result, or all that a `*` stands for.
    async fn result(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        column: &'a syntax::ResultColumn,
        names: &mut Vec<Named>,
    ) -> Result<()> {
        match column {
            syntax::ResultColumn::Expr { expr, alias, at } => {
                let marks = self.in_scope(scope, |scope| {
                    scope.last = None;
                    (scope.aggregates.len(), scope.windows.len())
                });
                let mark = self.state.borrow().found.len();
                let resolved = self.scalar(context, *expr).await?;
                let own = {
                    let state = self.state.borrow();
                    let found = state.found.get(mark..).unwrap_or_default();
                    found.contains(&scope)
                };
                self.in_scope(scope, |scope| {
                    scope.results.push(ResultColumn {
                        expr: resolved,
                        starred: false,
                        aggregate: scope.aggregates.len() > marks.0,
                        window: scope.windows.len() > marks.1,
                        own,
                        last: scope.last,
                    });
                });
                let column = match context.tree.expr(uncollated(context.tree, *expr)) {
                    syntax::Expr::Column { column, .. } => Some(column.text.clone()),
                    _ => None,
                };
                let text = context.sql.get(at.start as usize..at.end as usize);
                names.push(Named {
                    alias: alias.as_ref().map(|name| name.text.clone()),
                    column,
                    text: text.map(|text| text.trim().into()),
                });
            }
            syntax::ResultColumn::All => self.star(context, scope, None, names)?,
            syntax::ResultColumn::AllOf(table) => {
                self.star(context, scope, Some(table), names)?;
            }
        }
        Ok(())
    }

    fn star(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        table: Option<&syntax::Name>,
        names: &mut Vec<Named>,
    ) -> Result<()> {
        let items: Rc<Vec<Visible>> = self.in_scope(scope, |scope| Rc::clone(&scope.items));
        let mut seen = false;
        for (place, item) in items.iter().enumerate() {
            let after = place.checked_add(1).and_then(|next| items.get(next..));
            let after = after.unwrap_or_default();
            // Two tables may have the same name, and then neither can be asked.
            let called = match &item.content {
                Content::Source(_, own) => {
                    let within = match own.stored() {
                        Some(_) => Within::Schema("main"),
                        None => Within::None,
                    };
                    item.alias
                        .as_deref()
                        .or(own.name())
                        .map(|name| (within, name))
                }
                Content::Nested(_) => item.alias.as_deref().map(|name| (Within::Any, name)),
            };
            let mut columns = Vec::new();
            match &item.content {
                Content::Source(source, own) => {
                    let name = item.alias.as_deref().or(own.name());
                    let named = |table: &syntax::Name| {
                        name.is_some_and(|name| same_name(name, &table.text))
                    };
                    if !table.is_none_or(named) {
                        continue;
                    }
                    if let Some(table) = table {
                        self.note_table(context, table, item);
                    }
                    for column in 0..own.width() {
                        let name = own.column_name(column).unwrap_or_default();
                        let target = Target::Column(*source, column);
                        columns.push((Box::<str>::from(name), target));
                    }
                }
                Content::Nested(entries) => {
                    if let Some(table) = table {
                        self.note_table(context, table, item);
                    }
                    for entry in entries.all.iter().filter(|entry| !entry.rowid) {
                        let wanted = match table {
                            None => !entry.hidden,
                            Some(table) => entry
                                .table
                                .as_ref()
                                .is_some_and(|own| same_name(own, &table.text)),
                        };
                        if wanted {
                            columns.push((entry.shown.clone(), entry.target.clone()));
                        }
                    }
                }
            }
            for (name, mut target) in columns {
                seen = true;
                if table.is_none() {
                    // The value is that of the first table with it.
                    if item.joins_by(&name) {
                        continue;
                    }
                }
                // Of a table before a RIGHT JOIN there may be no row.
                let shared = table.is_none()
                    && after.iter().any(|item| item.right)
                    && after.iter().any(|item| item.joins_by(&name));
                if shared || items.len() == 1 {
                    target = self.joined(context, &items, &name)?;
                } else if let Some((schema, table)) = called {
                    let path = Path {
                        schema,
                        table: Some(table),
                        column: &name,
                    };
                    target = self.target(context, &items, path)?;
                }
                self.in_scope(scope, |scope| scope.last = None);
                self.state.borrow_mut().found.push(scope);
                let expr = self.value(context, &target)?;
                self.in_scope(scope, |scope| {
                    scope.results.push(ResultColumn {
                        expr,
                        starred: true,
                        aggregate: false,
                        window: false,
                        own: true,
                        last: Some(place),
                    });
                });
                names.push(Named {
                    alias: Some(name),
                    column: None,
                    text: None,
                });
                if names.len() > self.limits.columns {
                    return Err(self.fail(context, None, ErrorKind::Limit("columns in a result")));
                }
            }
        }
        if seen {
            return Ok(());
        }
        Err(match table {
            Some(table) => {
                let kind = ErrorKind::NoSuch {
                    what: "table",
                    name: table.text.as_ref().into(),
                };
                self.fail_name(context, table, kind)
            }
            None => self.invalid(context, None, "no tables specified"),
        })
    }

    /// The query of all rows of a table, for `IN table`.
    pub(super) async fn whole_table(
        &self,
        context: Context<'a>,
        name: &'a syntax::ObjectName,
    ) -> Result<QueryId> {
        if context.rule != Rule::Free {
            let why = format!("subqueries prohibited in {}", context.rule.place());
            return Err(self.invalid(context, None, why));
        }
        let query = self.push_query()?;
        let met = self.met();
        let source = self.table(context, name, None).await?;
        let own = self.state.borrow().names.get(source.0 as usize).cloned();
        let Some(own) = own else {
            return Err(ErrorKind::Limit("nesting").into());
        };
        let correlated = {
            let state = self.state.borrow();
            match &state.out.source(source).kind {
                crate::resolved::SourceKind::Query(query) => state.out.query(*query).correlated,
                _ => self.met() != met,
            }
        };
        let scope = self.push_scope(Scope {
            parent: context.scope,
            items: Rc::new(vec![Visible {
                left: false,
                right: false,
                using: Vec::new(),
                alias: None,
                content: Content::Source(source, own),
            }]),
            ..Scope::default()
        });
        self.star(context, scope, None, &mut Vec::new())?;
        let select = Select {
            columns: self.in_scope(scope, |scope| {
                scope.results.iter().map(|result| result.expr).collect()
            }),
            from: vec![Join {
                left: false,
                right: false,
                cross: false,
                item: Item::Source(source),
                on: Vec::new(),
            }],
            ..Select::default()
        };
        let parts = vec![(None, Part::Select(Box::new(select)))];
        let columns = columns(&self.state.borrow().out, &parts)?;
        self.with_query(query, |query| {
            query.parts = parts;
            query.columns = columns;
            query.correlated = correlated;
        });
        Ok(query)
    }

    /// Checks the number of a column.
    fn numbered(
        &self,
        context: Context<'a>,
        at: Written,
        number: i64,
        place: usize,
        width: usize,
        clause: &str,
    ) -> Result<usize> {
        let column = usize::try_from(number)
            .ok()
            .and_then(|number| number.checked_sub(1))
            .filter(|column| *column < width);
        column.ok_or_else(|| {
            let why = format!(
                "{} {clause} BY term out of range - should be between 1 and {width}",
                ordinal(place)
            );
            self.invalid(context, at, why)
        })
    }

    /// A term of `ORDER BY` or `GROUP BY`: the number or name of a column of the
    /// result, or any value.
    async fn term(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        written: Written,
        place: usize,
        clause: &str,
    ) -> Result<ExprId> {
        let tree = context.tree;
        let inner = uncollated(tree, written);
        let result = |place: usize| {
            self.in_scope(scope, |scope| scope.results.get(place).map(|one| one.expr))
        };
        let mut found = None;
        if clause == "ORDER"
            && let syntax::Expr::Column {
                table: None,
                column,
                ..
            } = tree.expr(inner)
        {
            found = self
                .in_scope(scope, |scope| {
                    scope.aliases.get(&*folded(&column.text)).copied()
                })
                .and_then(|place| {
                    let starred = self.in_scope(scope, |scope| {
                        scope.results.get(place).is_some_and(|one| one.starred)
                    });
                    let value = result(place)?;
                    if starred {
                        self.note_value(context, column, value);
                    }
                    Some(value)
                });
        }
        if let Some(number) = column_number(tree, inner) {
            let width = self.in_scope(scope, |scope| scope.results.len());
            let column = self.numbered(context, written, number, place, width, clause)?;
            found = result(column);
            let aggregate = self.in_scope(scope, |scope| {
                let result = scope.results.get(column);
                result.is_some_and(|result| result.aggregate || result.window)
            });
            if aggregate && clause == "GROUP" {
                let why = "aggregate functions are not allowed in the GROUP BY clause";
                return Err(self.invalid(context, written, why));
            }
        }
        match found {
            None => self.scalar(context, written).await,
            Some(expr) => match outer_collation(tree, written) {
                Some(name) => self.push(Expr::Collate(expr, self.collate(context, name)?)),
                None => Ok(expr),
            },
        }
    }

    /// The `ORDER BY` of a query with several parts. Each term must be a column of
    /// the result, by its number, by its name in any part, or by being written the
    /// same.
    fn compound_order(
        &self,
        context: Context<'a>,
        select: &syntax::Select,
        results: &[Resulting],
        parts: &[(Option<Compound>, Part)],
    ) -> Result<Vec<Order>> {
        let tree = context.tree;
        let width = results
            .first()
            .map(|first| first.names.len())
            .unwrap_or_default();
        let mut orders = Vec::with_capacity(select.order_by.len());
        for (place, term) in select.order_by.iter().enumerate() {
            let inner = uncollated(tree, term.expr);
            let mut column = match column_number(tree, inner) {
                Some(number) => {
                    Some(self.numbered(context, term.expr, number, place, width, "ORDER")?)
                }
                None => None,
            };
            for (result, (_, part)) in results.iter().zip(parts) {
                if column.is_some() {
                    break;
                }
                if let syntax::Expr::Column {
                    table: None,
                    column: name,
                    ..
                } = tree.expr(inner)
                {
                    column = result.names.iter().position(|own| {
                        own.alias
                            .as_ref()
                            .is_some_and(|alias| same_name(alias, &name.text))
                    });
                    let starred = self.in_scope(result.scope, |scope| {
                        let one = scope.results.get(column?)?;
                        one.starred.then_some(one.expr)
                    });
                    if let Some(value) = starred {
                        self.note_value(context, name, value);
                    }
                }
                if column.is_none() {
                    column = self.written_as(context, result.scope, inner, part.columns())?;
                }
            }
            let Some(column) = column else {
                let why = format!(
                    "{} ORDER BY term does not match any column in the result set",
                    ordinal(place)
                );
                return Err(self.invalid(context, term.expr, why));
            };
            let collation = match outer_collation(tree, term.expr) {
                Some(name) => Some(self.collate(context, name)?),
                None => None,
            };
            orders.push(order(Key::Column(column, collation), term));
        }
        Ok(orders)
    }

    /// The column of a part's result that is the same expression as this.
    fn written_as(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        expr: Written,
        columns: &[ExprId],
    ) -> Result<Option<usize>> {
        if has_query(context.tree, expr) {
            return Ok(None);
        }
        let own = self.in_scope(scope, |scope| Scope {
            items: Rc::clone(&scope.items),
            results: scope.results.clone(),
            aliases: scope.aliases.clone(),
            sees_results: true,
            aggregate: true,
            ..Scope::default()
        });
        let context = Context {
            scope: Some(self.push_scope(own)),
            ..context
        };
        // What it notes counts only if this is what is meant.
        let before = {
            let state = self.state.borrow();
            state.noting.map(|_| state.notes.clone())
        };
        // This does not nest, as there are no queries in it.
        let expr = match self.run(Request::Expr(context, expr)) {
            Ok(Answer::Expr(expr)) => expr,
            Ok(_) => return Ok(None),
            Err(error) => {
                return match error.kind {
                    ErrorKind::Denied(_) | ErrorKind::Limit(_) | ErrorKind::Unsupported(_) => {
                        Err(error)
                    }
                    _ => Ok(None),
                };
            }
        };
        let mut state = self.state.borrow_mut();
        let found = columns
            .iter()
            .position(|column| same(&state.out, *column, expr));
        if let (None, Some(before)) = (found, before) {
            state.notes = before;
        }
        Ok(found)
    }

    /// What the columns of a query are called, by who asks.
    fn names(&self, query: QueryId, names: Vec<Named>) -> ResultNames {
        let state = self.state.borrow();
        let first = state.out.query(query).parts.first();
        let columns = first.map(|(_, part)| part.columns()).unwrap_or_default();
        settle(&state, columns, &names)
    }

    /// What `RETURNING` shows of a row, and what that is called.
    pub(super) async fn returning(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        written: &'a [syntax::ResultColumn],
    ) -> Result<(Vec<ExprId>, Vec<Box<str>>)> {
        let mut names = Vec::with_capacity(written.len());
        for column in written {
            if let syntax::ResultColumn::AllOf(table) = column {
                let why = "RETURNING may not use \"TABLE.*\" wildcards";
                return Err(self.fail_name(context, table, ErrorKind::Invalid(why.into())));
            }
            self.result(context, scope, column, &mut names).await?;
            if names.len() > self.limits.columns {
                return Err(self.fail(context, None, ErrorKind::Limit("columns in a result")));
            }
        }
        let columns: Vec<ExprId> = self.in_scope(scope, |scope| {
            scope.results.iter().map(|result| result.expr).collect()
        });
        let names = settle(&self.state.borrow(), &columns, &names);
        Ok((columns, names.shown))
    }
}

/// Finds what the columns are called that have no name of their own.
fn settle(state: &super::State<'_>, columns: &[ExprId], names: &[Named]) -> ResultNames {
    let settled: Vec<Named> = names
        .iter()
        .enumerate()
        .map(|(place, name)| {
            let source = columns.get(place).map(|expr| state.out.expr(*expr));
            let own = |source: &crate::resolved::SourceId| state.names.get(source.0 as usize);
            let column = match source {
                Some(Expr::Column(source, column)) => {
                    own(source).and_then(|own| own.column_name(*column))
                }
                Some(Expr::Rowid(source)) => own(source).map(|own| own.rowid_name()),
                _ => None,
            };
            Named {
                alias: name.alias.clone(),
                column: column.map(Into::into),
                text: name.text.clone(),
            }
        })
        .collect();
    ResultNames {
        shown: settled
            .iter()
            .enumerate()
            .map(|(place, name)| name.best().map_or_else(|| numbered(place), Into::into))
            .collect(),
        written: written(names),
        settled: written(&settled),
    }
}

impl Named {
    fn best(&self) -> Option<&str> {
        let names = [&self.alias, &self.column, &self.text];
        names.into_iter().find_map(|name| name.as_deref())
    }
}

fn numbered(place: usize) -> Box<str> {
    format!("column{}", place.saturating_add(1)).into()
}

/// The names for a query around it. `true` and `false` would not be found.
fn written(names: &[Named]) -> Vec<Box<str>> {
    let truth = |name: &str| same_name(name, "true") || same_name(name, "false");
    names
        .iter()
        .enumerate()
        .map(|(place, name)| match name.best() {
            Some(name) if !truth(name) => name.into(),
            _ => numbered(place),
        })
        .collect()
}

fn ordinal(place: usize) -> String {
    let number = place.saturating_add(1);
    let last = number.checked_rem(10).unwrap_or_default();
    let teen = matches!(number.checked_rem(100), Some(11..=13));
    let suffix = match last {
        1 if !teen => "st",
        2 if !teen => "nd",
        3 if !teen => "rd",
        _ => "th",
    };
    format!("{number}{suffix}")
}

/// Whether a list has a table of that name. Not one inside brackets, unless they
/// mean nothing.
fn uses(tree: &syntax::Tree, from: syntax::FromId, name: &str) -> bool {
    super::from::tables(tree, from).any(|table| same_name(table, name))
}

/// Whether two expressions are written the same, but for a `COLLATE` around them.
pub(super) fn same(out: &Resolved, left: ExprId, right: ExprId) -> bool {
    let inner = |mut expr| {
        while let Expr::Collate(value, _) = out.expr(expr) {
            expr = *value;
        }
        expr
    };
    let mut pairs = vec![(inner(left), inner(right))];
    let mut seen = BTreeSet::new();
    while let Some((left, right)) = pairs.pop() {
        if left == right || !seen.insert((left, right)) {
            continue;
        }
        let (left, right) = (out.expr(left), out.expr(right));
        let alike = match (left, right) {
            (Expr::Literal(left), Expr::Literal(right)) => left == right,
            (Expr::Now(left), Expr::Now(right)) => left == right,
            (Expr::Parameter(left), Expr::Parameter(right)) => left == right,
            (Expr::Column(left, own), Expr::Column(right, other)) => left == right && own == other,
            (Expr::Rowid(left), Expr::Rowid(right)) => left == right,
            // The column that names the row number is the same as it.
            (Expr::Rowid(row), Expr::Column(source, column))
            | (Expr::Column(source, column), Expr::Rowid(row)) => {
                let table = match &out.source(*source).kind {
                    SourceKind::Table(table) => table.rowid_column,
                    SourceKind::Row(of) | SourceKind::Fired(of) => match &out.source(*of).kind {
                        SourceKind::Table(table) => table.rowid_column,
                        _ => None,
                    },
                    _ => None,
                };
                row == source && table == Some(*column)
            }
            (Expr::Binary(left, ..), Expr::Binary(right, ..)) => left == right,
            (Expr::Collate(_, left), Expr::Collate(_, right)) => left == right,
            (Expr::Cast(_, left), Expr::Cast(_, right)) => left == right,
            (Expr::Call(left, ..), Expr::Call(right, ..)) => std::ptr::eq(*left, *right),
            (Expr::IsNull { negated: left, .. }, Expr::IsNull { negated: right, .. })
            | (Expr::Between { negated: left, .. }, Expr::Between { negated: right, .. })
            | (Expr::InList { negated: left, .. }, Expr::InList { negated: right, .. }) => {
                left == right
            }
            (
                Expr::IsTruth { truth, negated, .. },
                Expr::IsTruth {
                    truth: other,
                    negated: also,
                    ..
                },
            ) => truth == other && negated == also,
            (
                Expr::Case {
                    value, otherwise, ..
                },
                Expr::Case {
                    value: other,
                    otherwise: also,
                    ..
                },
            ) => value.is_some() == other.is_some() && otherwise.is_some() == also.is_some(),
            (Expr::Aggregate(left), Expr::Aggregate(right)) => {
                let orders = left.order_by.iter().zip(&right.order_by);
                for (left, right) in orders {
                    if let (Key::Expr(left), Key::Expr(right)) = (left.key, right.key) {
                        pairs.push((left, right));
                    }
                }
                pairs.extend(left.filter.zip(right.filter));
                std::ptr::eq(left.function, right.function)
                    && left.distinct == right.distinct
                    && left.filter.is_some() == right.filter.is_some()
                    && left.order_by.len() == right.order_by.len()
                    && left.order_by.iter().zip(&right.order_by).all(|(one, two)| {
                        one.descending == two.descending && one.nulls_first == two.nulls_first
                    })
            }
            (Expr::Exists(_) | Expr::Subquery(_) | Expr::InQuery { .. } | Expr::Window(..), _) => {
                false
            }
            (left, right) => std::mem::discriminant(left) == std::mem::discriminant(right),
        };
        let values = |expr: &Expr| {
            let mut values = Vec::new();
            expr.values(&mut |value| values.push(value));
            values
        };
        let (left, right) = (values(left), values(right));
        if !alike || left.len() != right.len() {
            return false;
        }
        pairs.extend(left.into_iter().zip(right));
    }
    true
}

/// What kinds of value an expression can have, as far as SQLite looks.
#[derive(Clone, Copy, Default)]
struct Kinds {
    number: bool,
    text: bool,
}

fn kinds(out: &Resolved, expr: ExprId) -> Kinds {
    let mut kinds = Kinds::default();
    let mut left = vec![expr];
    let mut seen = BTreeSet::new();
    while let Some(expr) = left.pop() {
        if !seen.insert(expr) {
            continue;
        }
        let (number, text) = match out.expr(expr) {
            Expr::Collate(value, _) | Expr::Plus(value) => {
                left.push(*value);
                continue;
            }
            Expr::Case {
                branches,
                otherwise,
                ..
            } => {
                left.extend(branches.iter().map(|(_, then)| *then));
                left.extend(otherwise);
                continue;
            }
            Expr::Literal(Literal::Null | Literal::Blob(_)) => (false, false),
            Expr::Literal(Literal::Text(_)) => (false, true),
            Expr::Binary(syntax::Binary::Concat, ..) => (false, true),
            Expr::Parameter(_)
            | Expr::Now(_)
            | Expr::Call(..)
            | Expr::Coalesce(_)
            | Expr::Aggregate(_)
            | Expr::Window(..) => (true, true),
            Expr::Column(..)
            | Expr::Rowid(_)
            | Expr::Subquery(_)
            | Expr::Cast(..)
            | Expr::Row(_) => match out.affinity(expr) {
                Some(Affinity::Text) => (false, true),
                None | Some(Affinity::Blob) => (true, true),
                Some(_) => (true, false),
            },
            _ => (true, false),
        };
        kinds.number |= number;
        kinds.text |= text;
    }
    kinds
}

/// The affinity and collation of the columns of a query. With several parts, that
/// is the affinity of the first that has one, if the others cannot hold values
/// that it would change.
fn columns(out: &Resolved, parts: &[(Option<Compound>, Part)]) -> Result<Vec<QueryColumn>> {
    let rows = || {
        parts.iter().flat_map(|(_, part)| match part {
            Part::Values(rows) => rows.as_slice(),
            Part::Select(select) => std::slice::from_ref(&select.columns),
        })
    };
    let width = rows().next().map(Vec::len).unwrap_or_default();
    let several = rows().nth(1).is_some();
    let mut columns = Vec::with_capacity(width);
    for column in 0..width {
        let mut values = rows().filter_map(|row| row.get(column).copied());
        let Some(first) = values.next() else { break };
        let mut affinity = out.affinity(first);
        let mut number = false;
        let mut text = false;
        let mut add = |expr| {
            let kinds = kinds(out, expr);
            number |= kinds.number;
            text |= kinds.text;
        };
        let mut last = first;
        while affinity.is_none() {
            let Some(next) = values.next() else { break };
            add(last);
            last = next;
            affinity = out.affinity(next);
        }
        if several && !matches!(affinity, None | Some(Affinity::Blob)) {
            values.for_each(&mut add);
            affinity = match affinity {
                Some(Affinity::Text) if number => Some(Affinity::Blob),
                Some(Affinity::Text) => Some(Affinity::Text),
                _ if text => Some(Affinity::Blob),
                // Unlike a column's, the values have not been changed to it.
                _ if matches!(out.expr(first), Expr::Cast(..)) => Some(Affinity::Numeric),
                affinity => affinity,
            };
        }
        columns.push(QueryColumn {
            affinity,
            collation: out.collation(first)?,
        });
    }
    Ok(columns)
}
