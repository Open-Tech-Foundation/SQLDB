//! What follows `FROM`: tables, views, subqueries and how they are joined.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use otf_sqldb_syntax::{self as syntax, Binary, IndexedBy, Name, ObjectName, SourceKind as Kind};

use super::query::unique;
use super::scope::{
    Busy, Content, Entries, Entry, Path, Scope, ScopeId, SourceNames, Target, Visible, WithId,
    Within,
};
use super::{Answer, Context, Request, Resolver, ResultNames};
use crate::error::{ErrorKind, Result};
use crate::listing::{Lister, Listing};
use crate::policy::{Action, Inside};
use crate::resolve::Purpose;
use crate::resolved::{Expr, Item, Join, QueryId, Source, SourceId, SourceKind};
use crate::schema::View;
use crate::table::{TableKind, folded, same_name};

/// An item with the brackets around it undone, where they mean nothing.
#[derive(Clone, Copy)]
pub(super) struct Flat<'a> {
    source: &'a syntax::Source,
    kind: &'a Kind,
}

/// The items of a list. Brackets at its start only group, unless named or joined
/// `ON` something.
fn flatten<'a>(tree: &'a syntax::Tree, from: syntax::FromId) -> Vec<Flat<'a>> {
    let mut list: &'a [syntax::Source] = tree.from(from);
    let mut rest: Vec<&'a [syntax::Source]> = Vec::new();
    while let Some((first, others)) = list.split_first()
        && let Kind::Nested(inner) = first.kind
        && first.alias.is_none()
        && first.on.is_none()
        && first.using.is_empty()
    {
        rest.push(others);
        list = tree.from(inner);
    }
    let lists = std::iter::once(list).chain(rest.into_iter().rev());
    lists
        .flatten()
        .map(|source| Flat {
            source,
            kind: &source.kind,
        })
        .collect()
}

/// The names of the tables of a list, those with a schema before it left out.
pub(super) fn tables(tree: &syntax::Tree, from: syntax::FromId) -> impl Iterator<Item = &str> {
    flatten(tree, from).into_iter().filter_map(|mut flat| {
        while let Kind::Nested(id) = flat.kind {
            match flatten(tree, *id).as_slice() {
                [one] => flat.kind = one.kind,
                _ => return None,
            }
        }
        match flat.kind {
            Kind::Table(name, _) if name.schema.is_none() => Some(&*name.name.text),
            _ => None,
        }
    })
}

/// The tables of a list and of the brackets in it, each with the name it is given.
pub(super) fn named_tables(
    tree: &syntax::Tree,
    from: syntax::FromId,
) -> Vec<(&ObjectName, Option<&Name>)> {
    let mut found = Vec::new();
    let mut left = vec![from];
    while let Some(from) = left.pop() {
        for mut flat in flatten(tree, from) {
            while let Kind::Nested(id) = flat.kind {
                match flatten(tree, *id).as_slice() {
                    [one] => flat.kind = one.kind,
                    _ => {
                        left.push(*id);
                        break;
                    }
                }
            }
            if let Kind::Table(name, _) = flat.kind {
                found.push((name, flat.source.alias.as_ref()));
            }
        }
    }
    found
}

/// The name of the pragma that a table function stands for.
fn pragma(name: &str) -> Option<&str> {
    let (start, name) = name.split_at_checked(7)?;
    same_name(start, "pragma_").then_some(name)
}

/// Whether a name is `json_tree`, if it is that or `json_each`.
fn json(name: &str) -> Option<bool> {
    let is = |own| same_name(name, own);
    (is("json_each") || is("json_tree")).then(|| is("json_tree"))
}

/// What a table function is given, once all tables are known.
enum Given {
    Listed(&'static Lister, syntax::ExprId),
    Json(bool, Vec<syntax::ExprId>),
}

impl<'a> Resolver<'a> {
    /// The tables of a list and how they are joined, but for their `ON`s, which
    /// may see more. `common` is the common table expression that may be used
    /// recursively here.
    pub(super) async fn from(
        &self,
        context: Context<'a>,
        from: syntax::FromId,
        common: Option<(WithId, usize)>,
    ) -> Result<(ScopeId, Vec<Join>, Vec<Flat<'a>>)> {
        let mut flat = flatten(context.tree, from);
        if flat.len() > self.limits.tables {
            return Err(self.fail(context, None, ErrorKind::Limit("tables in a join")));
        }
        let mut items: Vec<Visible> = Vec::with_capacity(flat.len());
        let mut joins = Vec::with_capacity(flat.len());
        let mut recursive = false;
        let mut correlated = false;
        let mut named = Vec::new();
        for flat in &mut flat {
            // Brackets around one table only take its name away.
            let mut inner = None;
            while let Kind::Nested(id) = flat.kind {
                inner = Some(*id);
                match flatten(context.tree, *id).as_slice() {
                    [one] => flat.kind = one.kind,
                    _ => break,
                }
            }
            let alias = flat.source.alias.as_ref().map(|name| name.text.clone());
            let (content, item) = match flat.kind {
                Kind::Nested(_) => {
                    let Some(id) = inner else {
                        return Err(ErrorKind::Limit("nesting").into());
                    };
                    let answer = self.nested(Request::From(context, id)).await;
                    let Answer::From(scope, joins) = answer else {
                        return Err(ErrorKind::Limit("nesting").into());
                    };
                    correlated |= self.in_scope(scope, |scope| scope.correlated);
                    let entries = self.entries(context, scope)?;
                    (Content::Nested(Rc::new(entries)), Item::Nested(joins))
                }
                Kind::Function(name, given)
                    if let Some(lister) = pragma(&name.name.text).and_then(Lister::named) =>
                {
                    let source = self.listed(context, name, lister, !given.is_empty())?;
                    if let Some(first) = given.first() {
                        self.only_main(context, name, given.get(1..).unwrap_or_default())?;
                        named.push((items.len(), source, Given::Listed(lister, *first)));
                    }
                    self.content(source)
                }
                Kind::Function(name, given) if let Some(deep) = json(&name.name.text) => {
                    let source = self.json(context, name, deep, given.len())?;
                    named.push((items.len(), source, Given::Json(deep, given.to_vec())));
                    self.content(source)
                }
                Kind::Function(name, _) => {
                    let known = pragma(&name.name.text).is_some();
                    let kind = if known {
                        ErrorKind::Unsupported(format!("the table function {}", name.name.text))
                    } else {
                        ErrorKind::Invalid(format!("'{}' is not a function", name.name.text))
                    };
                    return Err(self.fail_name(context, &name.name, kind));
                }
                Kind::Table(name, indexed) => {
                    let own = common.filter(|common| self.is_common(*common, name));
                    let source = if let Some(common) = own {
                        if std::mem::replace(&mut recursive, true) {
                            let name = &name.name.text;
                            let why = format!("multiple references to recursive table: {name}");
                            return Err(self.invalid(context, None, why));
                        }
                        self.recursive(common, &name.name.text)?
                    } else {
                        self.table(context, name, indexed.as_ref()).await?
                    };
                    self.content(source)
                }
                Kind::Select(select) => {
                    let (query, names) = self.query(context, *select, None).await?;
                    let source = Source {
                        kind: SourceKind::Query(query),
                        indexed: None,
                    };
                    let names = unique(names.written, |_| false).0;
                    let names = SourceNames::of_query(names.into(), None, false);
                    self.content(self.push_source(source, names)?)
                }
            };
            if let Item::Source(source) = &item {
                correlated |= self.is_correlated(*source);
            }
            items.push(Visible {
                left: flat.source.join.left,
                right: flat.source.join.right,
                using: Vec::new(),
                alias,
                content,
            });
            joins.push(Join {
                left: flat.source.join.left,
                right: flat.source.join.right,
                cross: flat.source.join.cross,
                item,
                on: Vec::new(),
            });
        }
        self.join_columns(context, &flat, &mut items, &mut joins)?;
        let scope = self.push_scope(Scope {
            parent: context.scope,
            items: Rc::new(items),
            correlated,
            ..Scope::default()
        });
        for (place, source, given) in named {
            let place = (place, source);
            match given {
                Given::Listed(lister, name) => {
                    self.list_of(context, scope, place, lister, name).await?;
                }
                Given::Json(deep, given) => {
                    let mut own = Vec::with_capacity(given.len());
                    for one in given {
                        own.push(self.given(context, scope, place, one).await?);
                    }
                    let kind = SourceKind::Json { deep, given: own };
                    if let Some(own) = self
                        .state
                        .borrow_mut()
                        .out
                        .sources
                        .get_mut(source.0 as usize)
                    {
                        own.kind = kind;
                    }
                }
            }
        }
        Ok((scope, joins, flat))
    }

    /// `json_each` or `json_tree`, before it is known what it is given.
    fn json(
        &self,
        context: Context<'a>,
        name: &ObjectName,
        deep: bool,
        given: usize,
    ) -> Result<SourceId> {
        let own = if deep { "json_tree" } else { "json_each" };
        if !(1..=2).contains(&given) {
            let why = format!("{own}() takes JSON and at most a path");
            return Err(self.fail_name(context, &name.name, ErrorKind::Invalid(why)));
        }
        self.check(context, Action::Call(own))?;
        let names = [
            "key", "value", "type", "atom", "id", "parent", "fullkey", "path",
        ];
        let names: Vec<Box<str>> = names.map(Into::into).into();
        let source = Source {
            kind: SourceKind::Json {
                deep,
                given: Vec::new(),
            },
            indexed: None,
        };
        let own = Some(name.name.text.clone());
        self.push_source(source, SourceNames::of_query(names.into(), own, false))
    }

    /// What a pragma lists, as a table.
    fn listed(
        &self,
        context: Context<'a>,
        name: &ObjectName,
        lister: &'static Lister,
        given: bool,
    ) -> Result<SourceId> {
        let refused = |kind| self.fail_name(context, &name.name, kind);
        lister.takes(given).map_err(refused)?;
        let action = Action::Pragma {
            name: lister.name(),
            value: false,
        };
        self.check(context, action)?;
        // With a name, it is made when that is known.
        let listing = if given {
            Listing::empty(lister)
        } else {
            self.listing(lister, None)?
        };
        let names: Vec<Box<str>> = lister.columns().iter().map(|name| (*name).into()).collect();
        let source = Source {
            kind: SourceKind::Listed(Arc::new(listing), None),
            indexed: None,
        };
        let own = Some(name.name.text.clone());
        self.push_source(source, SourceNames::of_query(names.into(), own, false))
    }

    fn listing(&self, lister: &'static Lister, only: Option<&str>) -> Result<Listing> {
        if self.purpose == Purpose::Describe {
            return Ok(Listing::empty(lister));
        }
        let spent = self.state.borrow().spent;
        let before = self.most.saturating_sub(spent);
        let mut left = before;
        let listing = Listing::new(lister, only, self.schema, &self.limits, &mut left)?;
        self.spend(before.saturating_sub(left))?;
        Ok(listing)
    }

    /// The second argument says in which database to look, and there is one.
    fn only_main(
        &self,
        context: Context<'a>,
        name: &ObjectName,
        rest: &[syntax::ExprId],
    ) -> Result<()> {
        let is_main = |expr: &syntax::ExprId| match context.tree.expr(*expr) {
            syntax::Expr::Literal(syntax::Literal::Text(text)) => same_name(text, "main"),
            _ => false,
        };
        match rest {
            [] => Ok(()),
            [one] if is_main(one) => Ok(()),
            _ => {
                let why = format!("{} for a schema that is not 'main'", name.name.text);
                Err(self.fail_name(context, &name.name, ErrorKind::Unsupported(why)))
            }
        }
    }

    /// Settles what a pragma lists something about. That can use the tables before it.
    async fn list_of(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        (place, source): (usize, SourceId),
        lister: &'static Lister,
        name: syntax::ExprId,
    ) -> Result<()> {
        let expr = self.given(context, scope, (place, source), name).await?;
        let only = match self.state.borrow().out.expr(expr) {
            Expr::Literal(syntax::Literal::Text(text)) => Some(text.to_string()),
            _ => None,
        };
        let listing = self.listing(lister, only.as_deref())?;
        let mut state = self.state.borrow_mut();
        if let Some(source) = state.out.sources.get_mut(source.0 as usize) {
            source.kind = SourceKind::Listed(Arc::new(listing), Some(expr));
        }
        Ok(())
    }

    /// What a table function is given. That can use the tables before it.
    async fn given(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        (place, source): (usize, SourceId),
        given: syntax::ExprId,
    ) -> Result<crate::resolved::ExprId> {
        let inside = Context {
            scope: Some(scope),
            ..context
        };
        self.in_scope(scope, |scope| scope.most = Some(place));
        let expr = self.scalar(inside, given).await?;
        self.in_scope(scope, |scope| scope.most = None);
        let own = self.state.borrow().out.uses(vec![expr], Vec::new());
        if own.contains(&source) {
            let why = "a table function cannot be asked about its own columns";
            return Err(self.invalid(context, Some(given), why));
        }
        Ok(expr)
    }

    fn is_correlated(&self, source: SourceId) -> bool {
        let state = self.state.borrow();
        match state
            .out
            .sources
            .get(source.0 as usize)
            .map(|source| &source.kind)
        {
            Some(SourceKind::Query(query)) => state.out.query(*query).correlated,
            _ => false,
        }
    }

    fn content(&self, source: SourceId) -> (Content, Item) {
        let names = self.state.borrow().names.get(source.0 as usize).cloned();
        let names = names.unwrap_or_else(|| SourceNames::of_query(Rc::new([]), None, false));
        (Content::Source(source, names), Item::Source(source))
    }

    /// Joins in brackets. Their `ON`s see only their own tables, and queries
    /// around.
    pub(super) async fn nested_from(
        &self,
        context: Context<'a>,
        from: syntax::FromId,
    ) -> Result<(ScopeId, Vec<Join>)> {
        let (scope, mut joins, flat) = self.from(context, from, None).await?;
        self.conditions(context, scope, &flat, &mut joins).await?;
        Ok((scope, joins))
    }

    /// The `ON`s of a list.
    pub(super) async fn conditions(
        &self,
        context: Context<'a>,
        scope: ScopeId,
        flat: &[Flat<'a>],
        joins: &mut [Join],
    ) -> Result<()> {
        let context = Context {
            scope: Some(scope),
            ..context
        };
        let any_right = joins.iter().any(|join| join.right);
        for (place, (flat, join)) in flat.iter().zip(joins).enumerate() {
            let Some(on) = flat.source.on else { continue };
            // SQLite takes the `ON` of an inner join for a part of `WHERE`.
            let bound = any_right || join.left || join.right;
            self.in_scope(scope, |scope| scope.most = bound.then_some(place));
            join.on.push(self.scalar(context, on).await?);
        }
        self.in_scope(scope, |scope| scope.most = None);
        Ok(())
    }

    /// Compares the columns that `USING` and `NATURAL` join by.
    fn join_columns(
        &self,
        context: Context<'a>,
        flat: &[Flat<'a>],
        items: &mut [Visible],
        joins: &mut [Join],
    ) -> Result<()> {
        let any_right = items.iter().any(|item| item.right);
        for (place, (flat, join)) in flat.iter().zip(joins).enumerate().skip(1) {
            let Some((before, [item, ..])) = items.split_at_mut_checked(place) else {
                break;
            };
            let natural = flat.source.join.natural;
            if natural && (flat.source.on.is_some() || !flat.source.using.is_empty()) {
                let why = "a NATURAL join may not have an ON or USING clause";
                return Err(self.invalid(context, None, why));
            }
            let by: Vec<(Box<str>, Option<&Name>)> = if natural {
                self.columns_of(item)
                    .into_iter()
                    .filter(|name| before.iter().any(|item| item.column(name).is_some()))
                    .map(|name| (name, None))
                    .collect()
            } else {
                let using = flat.source.using.iter();
                using.map(|name| (name.text.clone(), Some(name))).collect()
            };
            for (name, written) in &by {
                let mut having = before
                    .iter()
                    .filter_map(|item| Some((item, item.column(name)?)));
                let (Some((_, first)), Some(right)) = (having.next(), item.column(name)) else {
                    let why = format!(
                        "cannot join using column {name} - column not present in both tables"
                    );
                    let kind = ErrorKind::Invalid(why);
                    return Err(match written {
                        Some(name) => self.fail_name(context, name, kind),
                        None => self.fail(context, None, kind),
                    });
                };
                let mut left = vec![first];
                if any_right {
                    for (item, target) in having {
                        if !item.joins_by(name) {
                            let why = format!("ambiguous reference to {name} in USING()");
                            return Err(self.invalid(context, None, why));
                        }
                        left.push(target);
                    }
                }
                let left = match (left.pop(), left.is_empty()) {
                    (Some(one), true) => one,
                    (last, _) => {
                        left.extend(last);
                        Target::Coalesce(left)
                    }
                };
                let left = self.value(context, &left)?;
                let right = self.value(context, &right)?;
                self.note_joined(context, *written, left);
                self.note_joined(context, *written, right);
                join.on
                    .push(self.push(Expr::Binary(Binary::Equal, left, right))?);
            }
            item.using = by.into_iter().map(|(name, _)| folded(&name)).collect();
        }
        Ok(())
    }

    /// The names of the columns of an item, as `*` has them.
    fn columns_of(&self, item: &Visible) -> Vec<Box<str>> {
        match &item.content {
            Content::Source(_, names) => (0..names.width())
                .filter_map(|place| names.column_name(place).map(Into::into))
                .collect(),
            Content::Nested(entries) => entries
                .all
                .iter()
                .filter(|entry| !entry.rowid)
                .map(|entry| entry.shown.clone())
                .collect(),
        }
    }

    /// The columns of joins in brackets, by the names of their tables.
    pub(super) fn entries(&self, context: Context<'a>, scope: ScopeId) -> Result<Entries> {
        let items = self.in_scope(scope, |scope| Rc::clone(&scope.items));
        let mut all: Vec<Entry> = Vec::new();
        for (place, item) in items.iter().enumerate() {
            let before = all.len();
            let next = place.checked_add(1).and_then(|next| items.get(next));
            let using = next.map(|next| next.using.as_slice()).unwrap_or_default();
            for name in using {
                all.push(Entry {
                    table: None,
                    unnamed: false,
                    stored: false,
                    name: name.clone(),
                    shown: name.clone(),
                    target: self.joined(context, &items, name)?,
                    rowid: false,
                    hidden: false,
                });
            }
            let is_joined = |name: &str| {
                item.joins_by(name) || using.iter().any(|using| same_name(using, name))
            };
            match &item.content {
                Content::Nested(inner) => {
                    let inner = inner.all.iter().filter(|entry| !entry.rowid);
                    all.extend(inner.map(|entry| Entry {
                        hidden: entry.hidden || is_joined(&entry.shown),
                        ..entry.clone()
                    }));
                }
                Content::Source(source, names) => {
                    let table = item.alias.as_deref().or(names.name()).unwrap_or_default();
                    let entry = |name: &str, target, rowid| Entry {
                        table: Some(table.into()),
                        unnamed: item.alias.is_none() && matches!(names, SourceNames::Table(_)),
                        stored: !matches!(names, SourceNames::Query { view: false, .. }),
                        name: name.into(),
                        // So that it takes no name from a column called so.
                        shown: if rowid { "_ROWID_" } else { name }.into(),
                        target,
                        rowid,
                        hidden: is_joined(name),
                    };
                    for column in 0..names.width() {
                        let name = names.column_name(column).unwrap_or_default();
                        all.push(entry(name, Target::Column(*source, column), false));
                    }
                    if names.has_rowid() {
                        all.push(entry("rowid", Target::Rowid(*source), true));
                    }
                }
            }
            self.spend(all.len().saturating_sub(before))?;
        }
        let shown = all.iter().map(|entry| entry.shown.clone()).collect();
        let (shown, hidden) = unique(shown, |place| {
            all.get(place).is_some_and(|entry| entry.table.is_none())
        });
        for (entry, (shown, hidden)) in all.iter_mut().zip(shown.into_iter().zip(hidden)) {
            entry.shown = shown;
            entry.hidden |= hidden;
        }
        Ok(Entries::new(all))
    }

    /// What a column that a list is joined by stands for in all of it.
    pub(super) fn joined(
        &self,
        context: Context<'a>,
        items: &[Visible],
        name: &str,
    ) -> Result<Target> {
        let path = Path {
            schema: Within::Any,
            table: None,
            column: name,
        };
        self.target(context, items, path)
    }

    /// What a name of a `*` stands for, which is an error if several have it.
    pub(super) fn target(
        &self,
        context: Context<'a>,
        items: &[Visible],
        path: Path<'_>,
    ) -> Result<Target> {
        super::scope::target(items, path)
            .ok_or_else(|| self.fail(context, None, ErrorKind::Ambiguous(path.to_string())))
    }

    fn is_common(&self, (with, place): (WithId, usize), name: &ObjectName) -> bool {
        name.schema.is_none()
            && self
                .common_at(with, place)
                .is_some_and(|own| same_name(own, &name.name.text))
    }

    /// The rows that a recursive query has found last.
    fn recursive(&self, common: (WithId, usize), name: &str) -> Result<SourceId> {
        let Some(Busy::Recursive(query, names)) = self.busy(common) else {
            return Err(ErrorKind::Invalid(format!("circular reference: {name}")).into());
        };
        let source = Source {
            kind: SourceKind::Recursive(query),
            indexed: None,
        };
        let names = SourceNames::of_query(names, Some(name.into()), false);
        self.push_source(source, names)
    }

    /// A table, view or common table expression by its name.
    pub(super) async fn table(
        &self,
        context: Context<'a>,
        name: &'a ObjectName,
        indexed: Option<&IndexedBy>,
    ) -> Result<SourceId> {
        let text = &name.name.text;
        if name.schema.is_none()
            && let Some((with, place, table, busy)) = self.common(context.with, text)
        {
            let kind = match (indexed, busy) {
                (Some(IndexedBy::Index(index)), _) => ErrorKind::NoSuch {
                    what: "index",
                    name: index.text.as_ref().into(),
                },
                (_, None) => return self.common_table(context, (with, place), table).await,
                (_, Some(Busy::First)) => ErrorKind::Invalid(format!("circular reference: {text}")),
                (_, Some(Busy::Recursive(..))) => {
                    ErrorKind::Invalid(format!("recursive reference in a subquery: {text}"))
                }
            };
            return Err(self.fail_name(context, &name.name, kind));
        }
        self.stored(context, name, indexed, true).await
    }

    /// A table or view by its name, and whether the statement reads it.
    pub(super) async fn stored(
        &self,
        context: Context<'a>,
        name: &'a ObjectName,
        indexed: Option<&IndexedBy>,
        read: bool,
    ) -> Result<SourceId> {
        let text = &name.name.text;
        let missing = |what, name: &Name| {
            let kind = ErrorKind::NoSuch {
                what,
                name: name.text.as_ref().into(),
            };
            self.fail_name(context, name, kind)
        };
        if let Some(schema) = &name.schema
            && !same_name(&schema.text, "main")
        {
            let kind = ErrorKind::NoSuch {
                what: "table",
                name: format!("{}.{text}", schema.text),
            };
            return Err(self.fail_name(context, schema, kind));
        }
        if let Some(table) = self.schema.table(text) {
            if read {
                self.check(context, Action::ReadTable(&table.name))?;
            }
            if let TableKind::Virtual { module, .. } = &table.kind {
                let kind = ErrorKind::Unsupported(format!("tables of the module {module}"));
                return Err(self.fail_name(context, &name.name, kind));
            }
            let indexed = match indexed {
                None => None,
                Some(IndexedBy::None) => Some(None),
                Some(IndexedBy::Index(index)) => {
                    let mut own = table.indexes.iter();
                    let place = own.position(|own| same_name(&own.name, &index.text));
                    Some(Some(place.ok_or_else(|| missing("index", index))?))
                }
            };
            let source = Source {
                kind: SourceKind::Table(Arc::clone(table)),
                indexed,
            };
            self.meet(&table.name);
            self.searches(table);
            let own = super::Meaning::Table(folded(&table.name));
            self.note_name(context, &name.name, own);
            return self.push_source(source, SourceNames::Table(Arc::clone(table)));
        }
        let Some(view) = self.schema.view(text) else {
            if let Some(lister) = pragma(text).and_then(Lister::named) {
                return self.listed(context, name, lister, false);
            }
            if let Some(deep) = json(text) {
                return self.json(context, name, deep, 0);
            }
            if pragma(text).is_some() {
                let kind = ErrorKind::Unsupported(format!("the table function {text}"));
                return Err(self.fail_name(context, &name.name, kind));
            }
            // With the schema if that was given, as SQLite names it.
            let schema = name.schema.as_ref();
            let kind = ErrorKind::NoSuch {
                what: "table",
                name: schema.map_or(text.to_string(), |own| format!("{}.{text}", own.text)),
            };
            return Err(self.fail_name(context, &name.name, kind));
        };
        self.check(context, Action::ReadTable(&view.name))?;
        let met = self.met();
        self.meet(&view.name);
        let changing = self.met() != met;
        if let Some(IndexedBy::Index(index)) = indexed {
            return Err(missing("index", index));
        }
        let inside = {
            let state = self.state.borrow();
            let mut next = context.inside;
            while let Some((own, outer)) = next.and_then(|place| state.insides.get(place)) {
                if matches!(own, Inside::View(own) if same_name(own, &view.name)) {
                    drop(state);
                    let why = format!("view {} is circularly defined", view.name);
                    let kind = ErrorKind::Invalid(why);
                    return Err(self.fail_name(context, &name.name, kind));
                }
                next = *outer;
            }
            drop(state);
            Context {
                quiet: context.quiet,
                ..self.inside(Inside::View(&view.name), context.inside, &view.definition)
            }
        };
        let answer = self.query(inside, view.create.select, None).await?;
        if changing {
            // What it shows can be another after each row.
            self.with_query(answer.0, |query| query.correlated = true);
        }
        self.of_view(inside, view, answer)
    }

    /// A view as a source, by what its query came to.
    fn of_view(
        &self,
        inside: Context<'a>,
        view: &View,
        (query, names): (QueryId, ResultNames),
    ) -> Result<SourceId> {
        let names = if view.create.columns.is_empty() {
            names.settled
        } else {
            let own = &view.create.columns;
            if own.len() != names.settled.len() {
                let why = format!(
                    "expected {} columns for '{}' but got {}",
                    own.len(),
                    view.name,
                    names.settled.len()
                );
                return Err(self.invalid(inside, None, why));
            }
            own.iter().map(|name| name.text.clone()).collect()
        };
        let names = unique(names, |_| false).0;
        let names = SourceNames::of_query(names.into(), Some(view.name.clone()), true);
        let source = Source {
            kind: SourceKind::Query(query),
            indexed: None,
        };
        self.push_source(source, names)
    }

    /// A view that no statement names here.
    pub(super) fn view_source(&self, inside: Context<'a>, view: &'a View) -> Result<SourceId> {
        match self.run(Request::Query(inside, view.create.select, None))? {
            Answer::Query(query, names) => self.of_view(inside, view, (query, names)),
            _ => Err(ErrorKind::Limit("nesting").into()),
        }
    }

    /// A common table expression, copied for this use.
    async fn common_table(
        &self,
        context: Context<'a>,
        common: (WithId, usize),
        table: &'a syntax::CommonTable,
    ) -> Result<SourceId> {
        self.set_busy(common, Some(Busy::First));
        let inside = Context {
            with: Some(common.0),
            ..context
        };
        let (query, names) = self.query(inside, table.select, Some(common)).await?;
        self.set_busy(common, None);
        self.with_query(query, |query| query.materialized = table.materialized);
        let names = self.common_names(context, table, names.written)?;
        let names = SourceNames::of_query(names, Some(table.name.text.clone()), false);
        let source = Source {
            kind: SourceKind::Query(query),
            indexed: None,
        };
        self.push_source(source, names)
    }

    /// The names of its columns: those it lists, or those of its query.
    pub(super) fn common_names(
        &self,
        context: Context<'a>,
        table: &syntax::CommonTable,
        names: Vec<Box<str>>,
    ) -> Result<Rc<[Box<str>]>> {
        let names = if table.columns.is_empty() {
            names
        } else if table.columns.len() == names.len() {
            table.columns.iter().map(|name| name.text.clone()).collect()
        } else {
            let why = format!(
                "table {} has {} values for {} columns",
                table.name.text,
                names.len(),
                table.columns.len()
            );
            return Err(self.fail_name(context, &table.name, ErrorKind::Invalid(why)));
        };
        Ok(unique(names, |_| false).0.into())
    }

    /// Checks that no two in a `WITH` have the same name.
    pub(super) fn check_with(&self, context: Context<'a>, with: &syntax::With) -> Result<()> {
        let mut seen = BTreeMap::new();
        for table in &with.tables {
            if seen.insert(folded(&table.name.text), ()).is_some() {
                let why = format!("duplicate WITH table name: {}", table.name.text);
                return Err(self.fail_name(context, &table.name, ErrorKind::Invalid(why)));
            }
        }
        Ok(())
    }
}
