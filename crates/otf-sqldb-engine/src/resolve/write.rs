//! Statements that write: `INSERT`, `UPDATE`, `DELETE`, and the triggers they set
//! off.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::{
    self as syntax, Assignment, Conflict, Core, FromId, IndexedBy, Name, ObjectName, TriggerEvent,
    TriggerStep,
};

use super::from::named_tables;
use super::keys::{Change, replaces};
use super::schema::Job;
use super::scope::{Content, Scope, ScopeId, SourceNames, Visible, is_rowid};
use super::{Context, Purpose, Resolver, Rows, Rule, Writing, number};
use crate::error::{ErrorKind, Result};
use crate::policy::{Action, Inside};
use crate::resolved::{
    Expr, ExprId, Field, Fired, FiredId, Item, Join, Part, Returning, Set, Source, SourceId,
    SourceKind, Step, Unique, Upsert, Write, WriteId, WriteKind, collation,
};
use crate::schema::Trigger;
use crate::table::{Indexed, Table, folded, same_name};

/// A value of a key, and how it compares, if that is said.
type Term = (ExprId, Option<Collation>);

/// The table or view that a statement writes to.
struct Goal<'a> {
    source: SourceId,
    names: SourceNames,
    name: &'a str,
    /// `None` for a view.
    table: Option<&'a Arc<Table>>,
}

/// What sets off a trigger. An update has the columns it sets, as written.
enum Event<'n> {
    Insert,
    Delete,
    Update(&'n [&'n str]),
}

impl Event<'_> {
    fn sets_off(&self, trigger: &Trigger) -> bool {
        match (self, &trigger.create.event) {
            (Self::Insert, TriggerEvent::Insert) | (Self::Delete, TriggerEvent::Delete) => true,
            (Self::Update(set), TriggerEvent::Update(of)) => {
                of.is_empty()
                    || of
                        .iter()
                        .any(|name| set.iter().any(|set| same_name(set, &name.text)))
            }
            _ => false,
        }
    }
}

/// The columns that an update sets.
fn columns_set(table: &Table, set: &[Set]) -> BTreeSet<usize> {
    let fields = set.iter().flat_map(|set| set.fields.iter().flatten());
    let columns = fields.filter_map(|field| match field {
        Field::Column(column) => Some(*column),
        Field::Rowid => table.rowid_column,
    });
    columns.collect()
}

/// An item that no join has changed.
fn visible(alias: Option<&Name>, source: SourceId, names: SourceNames) -> Visible {
    Visible {
        left: false,
        right: false,
        using: Vec::new(),
        alias: alias.map(|name| name.text.clone()),
        content: Content::Source(source, names),
    }
}

/// Whether a table stands after `FROM` under the name of the one that is updated.
/// `common` says which names are those of common table expressions.
fn stands_again(
    tree: &syntax::Tree,
    from: FromId,
    (table, alias): (&str, Option<&Name>),
    common: impl Fn(&str) -> bool,
) -> bool {
    named_tables(tree, from).iter().any(|(name, other)| {
        let same = match (alias, other) {
            (None, None) => true,
            (Some(one), Some(two)) => same_name(&one.text, &two.text),
            _ => false,
        };
        same && same_name(&name.name.text, table)
            && !(name.schema.is_none() && common(&name.name.text))
    })
}

/// Keeps of several values for one field the last, as SQLite does.
fn keep_last(set: &mut [Set]) {
    let mut seen = BTreeSet::new();
    for set in set.iter_mut().rev() {
        for field in set.fields.iter_mut().rev() {
            *field = field.filter(|field| seen.insert(*field));
        }
    }
}

impl<'a> Resolver<'a> {
    /// A statement that writes, and the names of what it returns.
    pub(super) async fn write(
        &self,
        context: Context<'a>,
        what: Writing<'a>,
    ) -> Result<(WriteId, Vec<Box<str>>)> {
        let with = match what {
            Writing::Insert(insert) => &insert.with,
            Writing::Update(update) => &update.with,
            Writing::Delete(delete) => &delete.with,
        };
        let context = match with {
            Some(with) => {
                self.check_with(context, with)?;
                Context {
                    with: Some(self.push_with(with, context.with)),
                    ..context
                }
            }
            None => context,
        };
        let (write, returning) = match what {
            Writing::Insert(insert) => (self.insert(context, insert).await?, &insert.returning),
            Writing::Update(update) => (self.update(context, update).await?, &update.returning),
            Writing::Delete(delete) => (self.delete(context, delete).await?, &delete.returning),
        };
        let mut write = write;
        let mut names = Vec::new();
        if !returning.is_empty() {
            let row = self.row(write.target, true)?;
            let own = self.names_of(row);
            let scope = self.push_scope(Scope {
                items: Rc::new(vec![visible(None, row, own)]),
                row: true,
                ..Scope::default()
            });
            let context = Context {
                scope: Some(scope),
                ..context
            };
            let name = match what {
                Writing::Insert(insert) => &insert.table,
                Writing::Update(update) => &update.table,
                Writing::Delete(delete) => &delete.table,
            };
            self.state.borrow_mut().changing = self.known_as(name);
            let shown = self.returning(context, scope, returning).await;
            self.state.borrow_mut().changing = None;
            let (columns, shown) = shown?;
            let end = SourceId(number(self.state.borrow().out.sources.len())?);
            write.returning = Some(Returning { row, columns, end });
            names = shown;
        }
        self.spend(1)?;
        let mut state = self.state.borrow_mut();
        let id = WriteId(number(state.out.writes.len())?);
        state.out.writes.push(write);
        Ok((id, names))
    }

    /// What the schema calls the table or view with this name.
    fn known_as(&self, name: &ObjectName) -> Option<Box<str>> {
        let text = &name.name.text;
        let table = self.schema.table(text).map(|table| &table.name);
        let name = table.or_else(|| self.schema.view(text).map(|view| &view.name));
        name.cloned()
    }

    fn names_of(&self, source: SourceId) -> SourceNames {
        let names = self.state.borrow().names.get(source.0 as usize).cloned();
        names.unwrap_or_else(|| SourceNames::of_query(Rc::new([]), None, false))
    }

    /// A source that stands for one row of another.
    pub(super) fn row(&self, of: SourceId, asked: bool) -> Result<SourceId> {
        self.row_as(SourceKind::Row(of), of, asked)
    }

    fn row_as(&self, kind: SourceKind, of: SourceId, asked: bool) -> Result<SourceId> {
        let names = SourceNames::Row(Rc::new(self.names_of(of)), asked);
        let source = Source {
            kind,
            indexed: None,
        };
        self.push_source(source, names)
    }

    async fn goal(
        &self,
        context: Context<'a>,
        name: &'a ObjectName,
        indexed: Option<&IndexedBy>,
        event: &Event<'_>,
    ) -> Result<Goal<'a>> {
        let table = self.schema.table(&name.name.text);
        // An insert needs of a view only what its columns are called.
        let quiet = context.quiet || (table.is_none() && matches!(event, Event::Insert));
        let asking = Context { quiet, ..context };
        let source = self.stored(asking, name, indexed, table.is_none()).await?;
        let own = match (table, self.schema.view(&name.name.text)) {
            (Some(table), _) => &*table.name,
            (None, Some(view)) => &*view.name,
            (None, None) => &*name.name.text,
        };
        let why = if table.is_some() {
            // The user makes none with such a name. A dump of SQLite's fills these
            // two (D20).
            let system = own
                .get(..7)
                .is_some_and(|start| same_name(start, "sqlite_"))
                && !["sqlite_sequence", "sqlite_stat1"]
                    .iter()
                    .any(|open| same_name(own, open));
            system.then(|| format!("table {own} may not be modified"))
        } else {
            let mut triggers = self.schema.triggers_on(own);
            let none = !triggers.any(|trigger| event.sets_off(trigger));
            none.then(|| format!("cannot modify {own} because it is a view"))
        };
        if let Some(why) = why.filter(|_| self.purpose != Purpose::Names) {
            return Err(self.fail_name(context, &name.name, ErrorKind::Invalid(why)));
        }
        if let Some(table) = table {
            self.writes_to(table, !matches!(event, Event::Delete))?;
        }
        Ok(Goal {
            source,
            names: self.names_of(source),
            name: own,
            table,
        })
    }

    /// What a name in the list of an `INSERT`, or after `SET`, writes to, and its
    /// column.
    fn field(
        &self,
        context: Context<'a>,
        goal: &Goal<'a>,
        name: &Name,
        verb: &str,
    ) -> Result<Option<(Field, Option<usize>)>> {
        let Some(place) = goal.names.column(&name.text) else {
            let rowid = is_rowid(&name.text) && goal.names.has_rowid();
            if !rowid {
                self.note_name(context, name, super::Meaning::Nothing);
            }
            return Ok(rowid.then_some((Field::Rowid, None)));
        };
        if let Some(table) = goal.table {
            let own = super::Meaning::Column(folded(&table.name), place);
            self.note_name(context, name, own);
            if table.rowid_column == Some(place) {
                return Ok(Some((Field::Rowid, Some(place))));
            }
            if table
                .columns
                .get(place)
                .is_some_and(|column| column.generated.is_some())
            {
                let why = format!("cannot {verb} generated column \"{}\"", name.text);
                return Err(self.fail_name(context, name, ErrorKind::Invalid(why)));
            }
        } else {
            let own = super::Meaning::Key(folded(goal.name), folded(&name.text));
            self.note_name(context, name, own);
        }
        Ok(Some((Field::Column(place), Some(place))))
    }

    /// Where the values of a row go.
    fn fields(
        &self,
        context: Context<'a>,
        goal: &Goal<'a>,
        insert: &syntax::Insert,
    ) -> Result<Vec<Option<Field>>> {
        if insert.columns.is_empty() {
            let fields = (0..goal.names.width()).filter_map(|place| {
                let Some(table) = goal.table else {
                    return Some(Some(Field::Column(place)));
                };
                let column = table.columns.get(place)?;
                if table.rowid_column == Some(place) {
                    Some(Some(Field::Rowid))
                } else {
                    let given = column.generated.is_none();
                    given.then_some(Some(Field::Column(place)))
                }
            });
            return Ok(fields.collect());
        }
        let mut fields = Vec::with_capacity(insert.columns.len());
        for name in &insert.columns {
            let Some((field, _)) = self.field(context, goal, name, "INSERT into")? else {
                // It is noted that this stands for nothing.
                if self.purpose == Purpose::Names {
                    fields.push(None);
                    continue;
                }
                let why = format!("table {} has no column named {}", goal.name, name.text);
                return Err(self.fail_name(context, name, ErrorKind::Invalid(why)));
            };
            fields.push(Some(field));
        }
        // Of several values for a column SQLite takes the first, and for the row
        // number the last.
        let mut seen = BTreeSet::new();
        for field in &mut fields {
            *field = field.filter(|field| *field == Field::Rowid || seen.insert(*field));
        }
        for field in fields.iter_mut().rev() {
            *field = field.filter(|field| *field != Field::Rowid || seen.insert(*field));
        }
        Ok(fields)
    }

    async fn insert(&self, context: Context<'a>, insert: &'a syntax::Insert) -> Result<Write> {
        let conflict = context.or.or(insert.or);
        let goal = self
            .goal(context, &insert.table, None, &Event::Insert)
            .await?;
        self.check(context, Action::Insert(goal.name))?;
        let fields = self.fields(context, &goal, insert)?;
        let mut rows = None;
        let mut width = 0;
        if let Some(select) = insert.rows {
            let (query, _) = self.query(context, select, None).await?;
            let written = context.tree.select(select);
            let state = self.state.borrow();
            let query_is = state.out.query(query);
            width = query_is.columns.len();
            // One row of values is no query for SQLite, so groups nothing.
            if let Core::Values(values) = &written.first
                && values.len() == 1
                && written.rest.is_empty()
                && matches!(query_is.parts.as_slice(), [(None, Part::Select(_))])
            {
                drop(state);
                let why = "misuse of an aggregate or window function in VALUES";
                return Err(self.invalid(context, None, why));
            }
            rows = Some(query);
        }
        let checked = self.purpose != Purpose::Names;
        if checked && (rows.is_some() || !insert.columns.is_empty()) && width != fields.len() {
            let why = if insert.columns.is_empty() {
                format!(
                    "table {} has {} columns but {width} values were supplied",
                    goal.name,
                    fields.len()
                )
            } else {
                format!("{width} values for {} columns", fields.len())
            };
            return Err(self.fail_name(context, &insert.table.name, ErrorKind::Invalid(why)));
        }
        if let Some(table) = goal.table {
            self.keys(table, Change::Insert)?;
            if replaces(table, conflict) {
                self.keys(table, Change::Delete)?;
            }
            if table.autoincrement && checked {
                let numbers = self.schema.table("sqlite_sequence");
                let root = numbers.and_then(|numbers| numbers.root);
                let lost = || ErrorKind::Schema {
                    object: "sqlite_sequence".to_owned(),
                    why: "it is missing".to_owned(),
                };
                self.state.borrow_mut().out.sequence = Some(root.ok_or_else(lost)?);
            }
        }
        let mut triggers = Vec::new();
        self.fire(&goal, &Event::Insert, conflict, &mut triggers)?;
        let row = self.row(goal.source, false)?;
        let upserts = self.upserts(context, insert, &goal, row).await?;
        Ok(Write {
            target: goal.source,
            conflict,
            kind: WriteKind::Insert {
                fields,
                rows,
                row,
                upserts,
            },
            returning: None,
            triggers,
            replaced: self.replaced(&goal, conflict)?,
        })
    }

    async fn upserts(
        &self,
        context: Context<'a>,
        insert: &'a syntax::Insert,
        goal: &Goal<'a>,
        row: SourceId,
    ) -> Result<Vec<Upsert>> {
        let mut upserts = Vec::with_capacity(insert.upserts.len().min(1000));
        if insert.upserts.is_empty() {
            return Ok(upserts);
        }
        let Some(table) = goal.table else {
            return Err(self.invalid(context, None, "cannot UPSERT a view"));
        };
        let items = Rc::new(vec![visible(
            insert.alias.as_ref(),
            goal.source,
            goal.names.clone(),
        )]);
        let scope = |excluded| {
            let scope = self.push_scope(Scope {
                items: Rc::clone(&items),
                excluded,
                ..Scope::default()
            });
            Context {
                scope: Some(scope),
                ..context
            }
        };
        let (on_row, setting) = (scope(None), scope(Some(row)));
        for upsert in &insert.upserts {
            let on = if upsert.target.is_empty() {
                None
            } else {
                Some(self.unique(on_row, goal.source, table, upsert).await?)
            };
            let mut triggers = Vec::new();
            let update = match &upsert.update {
                None => None,
                Some((set, filter)) => {
                    // What reads the table sees what the rows before have changed.
                    self.state.borrow_mut().changing = Some(table.name.clone());
                    let update = self.upsert(setting, goal, set, *filter).await;
                    self.state.borrow_mut().changing = None;
                    let (set, names, filter) = update?;
                    self.keys(table, Change::Update(columns_set(table, &set)))?;
                    // As in SQLite, no other `OR` holds for it, nor for its triggers.
                    let conflict = Some(Conflict::Abort);
                    self.fire(goal, &Event::Update(&names), conflict, &mut triggers)?;
                    Some((set, filter))
                }
            };
            upserts.push(Upsert {
                on,
                update,
                triggers,
            });
        }
        Ok(upserts)
    }

    async fn upsert(
        &self,
        context: Context<'a>,
        goal: &Goal<'a>,
        set: &'a [Assignment],
        filter: Option<syntax::ExprId>,
    ) -> Result<(Vec<Set>, Vec<&'a str>, Option<ExprId>)> {
        let (set, names) = self.set(context, goal, set).await?;
        let filter = match filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        Ok((set, names, filter))
    }

    /// The constraint that `ON CONFLICT (…)` means.
    async fn unique(
        &self,
        context: Context<'a>,
        source: SourceId,
        table: &'a Arc<Table>,
        upsert: &'a syntax::Upsert,
    ) -> Result<Unique> {
        let mut terms = Vec::with_capacity(upsert.target.len().min(1000));
        for term in &upsert.target {
            if term.nulls_first.is_some() {
                let why = "unsupported use of NULLS FIRST or NULLS LAST";
                return Err(self.invalid(context, term.expr, why));
            }
            let value = self.scalar(context, term.expr).await?;
            let own = match self.state.borrow().out.expr(value) {
                Expr::Collate(_, own) => Some(*own),
                _ => None,
            };
            terms.push((value, own));
        }
        let filter = match upsert.target_filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        if let [(term, _)] = terms.as_slice() {
            let is_rowid = match self.state.borrow().out.expr(*term) {
                Expr::Rowid(own) => *own == source,
                Expr::Column(own, place) => *own == source && table.rowid_column == Some(*place),
                _ => false,
            };
            if is_rowid {
                return Ok(Unique::Rowid);
            }
        }
        // SQLite asks the newest first, but those that replace last.
        let all = || table.indexes.iter().enumerate();
        let replaces =
            |(_, index): &(usize, &crate::table::Index)| index.conflict == Some(Conflict::Replace);
        let ordered = all()
            .rev()
            .filter(|index| !replaces(index))
            .chain(all().filter(replaces));
        for (place, index) in ordered {
            // SQLite finds none that holds the column of the row number.
            let mut parts = index.parts.iter().take(index.key);
            let of_rowid = |part: &crate::table::IndexPart| matches!((part.value, table.rowid_column), (Indexed::Column(one), Some(own)) if one == own);
            if !index.unique || index.key != terms.len() || parts.any(of_rowid) {
                continue;
            }
            // Its expressions are of the schema, and seen from there.
            let own = self.own(table, context.scope, Rule::Index);
            let definition = index.definition.as_ref();
            let own = |rule| match definition {
                Some(definition) => Context {
                    tree: definition.tree(),
                    sql: &definition.sql,
                    rule,
                    ..own
                },
                None => own,
            };
            if let Some(partial) = index.filter {
                let Some(filter) = filter else { continue };
                let partial = self.scalar(own(Rule::Filter), partial).await?;
                if !self.same(filter, partial)? {
                    continue;
                }
            }
            let mut parts = Vec::with_capacity(index.key);
            for part in index.parts.iter().take(index.key) {
                let value = match part.value {
                    Indexed::Column(column) => self.push(Expr::Column(source, column))?,
                    Indexed::Rowid => self.push(Expr::Rowid(source))?,
                    Indexed::Expr(expr) => self.scalar(own(Rule::Index), expr).await?,
                };
                let own = part.collation.as_deref();
                parts.push((value, own.map_or(Some(Collation::Binary), collation)));
            }
            if self.is_key(&terms, &parts)? {
                return Ok(Unique::Index(place));
            }
        }
        let why = "ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint";
        let first = upsert.target.first().map(|term| term.expr);
        Err(self.invalid(context, first, why))
    }

    fn same(&self, one: ExprId, two: ExprId) -> Result<bool> {
        self.spend(1)?;
        Ok(super::query::same(&self.state.borrow().out, one, two))
    }

    /// Whether each term is a part of the index and the other way round. Mostly
    /// they stand at the same places.
    fn is_key(&self, terms: &[Term], parts: &[Term]) -> Result<bool> {
        let same = |term: &Term, part: &Term| -> Result<bool> {
            // One that says how it compares must do so as the index does.
            Ok(term.1.is_none_or(|own| part.1 == Some(own)) && self.same(term.0, part.0)?)
        };
        for (place, (term, part)) in terms.iter().zip(parts).enumerate() {
            if same(term, part)? {
                continue;
            }
            let (mut one, mut two) = (false, false);
            for (other, (also, own)) in terms.iter().zip(parts).enumerate() {
                if other != place {
                    one = one || same(term, own)?;
                    two = two || same(also, part)?;
                }
            }
            if !(one && two) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// What stands after `SET`, and the names of the columns.
    async fn set(
        &self,
        context: Context<'a>,
        goal: &Goal<'a>,
        written: &'a [Assignment],
    ) -> Result<(Vec<Set>, Vec<&'a str>)> {
        let mut set = Vec::with_capacity(written.len().min(1000));
        let mut names = Vec::new();
        for one in written {
            let mut fields = Vec::with_capacity(one.columns.len());
            for name in &one.columns {
                let Some((field, column)) = self.field(context, goal, name, "UPDATE")? else {
                    if self.purpose == Purpose::Names {
                        fields.push(None);
                        continue;
                    }
                    let kind = ErrorKind::NoSuch {
                        what: "column",
                        name: name.text.as_ref().into(),
                    };
                    return Err(self.fail_name(context, name, kind));
                };
                let column = column.and_then(|column| goal.names.column_name(column));
                let action = Action::Update {
                    table: goal.name,
                    column: column.unwrap_or(goal.names.rowid_name()),
                };
                self.check(context, action)?;
                names.push(&*name.text);
                fields.push(Some(field));
            }
            let value = if one.row {
                self.expr(context, one.value).await?
            } else {
                self.scalar(context, one.value).await?
            };
            let width = self.width(value);
            if width != fields.len() {
                let why = format!("{} columns assigned {width} values", fields.len());
                return Err(self.invalid(context, one.value, why));
            }
            set.push(Set { fields, value });
        }
        keep_last(&mut set);
        Ok((set, names))
    }

    /// The names after `SET`, before anything is known of them.
    fn set_names(set: &[Assignment]) -> Vec<&str> {
        let names = set.iter().flat_map(|set| &set.columns);
        names.map(|name| &*name.text).collect()
    }

    async fn update(&self, context: Context<'a>, update: &'a syntax::Update) -> Result<Write> {
        let conflict = context.or.or(update.or);
        let names = Self::set_names(&update.set);
        let event = Event::Update(&names);
        let goal = self
            .goal(context, &update.table, update.indexed.as_ref(), &event)
            .await?;
        let alias = update.alias.as_ref();
        let mut items = vec![visible(alias, goal.source, goal.names.clone())];
        let mut from = Vec::new();
        if let Some(written) = update.from {
            let common = |name: &str| self.common(context.with, name).is_some();
            if stands_again(context.tree, written, (goal.name, alias), common) {
                let why = format!(
                    "target object/alias may not appear in FROM clause: {}",
                    alias.map_or(goal.name, |alias| &alias.text)
                );
                return Err(self.fail_name(context, &update.table.name, ErrorKind::Invalid(why)));
            }
            let (item, joins) = self.others(context, written).await?;
            items.push(item);
            from = joins;
        }
        let context = self.over(context, items);
        let (set, _) = self.set(context, &goal, &update.set).await?;
        let filter = match update.filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        if let Some(table) = goal.table {
            self.keys(table, Change::Update(columns_set(table, &set)))?;
            if replaces(table, conflict) {
                self.keys(table, Change::Delete)?;
            }
        }
        let mut triggers = Vec::new();
        self.fire(&goal, &event, conflict, &mut triggers)?;
        Ok(Write {
            target: goal.source,
            conflict,
            kind: WriteKind::Update { set, from, filter },
            returning: None,
            triggers,
            replaced: self.replaced(&goal, conflict)?,
        })
    }

    /// What an `UPDATE` is joined with. Several are joined before, and do not see
    /// the table that is updated.
    async fn others(&self, context: Context<'a>, from: FromId) -> Result<(Visible, Vec<Join>)> {
        let (scope, mut joins, flat) = self.from(context, from, None).await?;
        self.conditions(context, scope, &flat, &mut joins).await?;
        let items = self.in_scope(scope, |scope| Rc::clone(&scope.items));
        if let [one] = items.as_slice() {
            return Ok((one.clone(), joins));
        }
        let entries = self.entries(context, scope)?;
        let item = Visible {
            left: false,
            right: false,
            using: Vec::new(),
            alias: None,
            content: Content::Nested(Rc::new(entries)),
        };
        let join = Join {
            left: false,
            right: false,
            cross: false,
            item: Item::Nested(joins),
            on: Vec::new(),
        };
        Ok((item, vec![join]))
    }

    fn over(&self, context: Context<'a>, items: Vec<Visible>) -> Context<'a> {
        let scope = self.push_scope(Scope {
            items: Rc::new(items),
            ..Scope::default()
        });
        Context {
            scope: Some(scope),
            ..context
        }
    }

    async fn delete(&self, context: Context<'a>, delete: &'a syntax::Delete) -> Result<Write> {
        let event = Event::Delete;
        let goal = self
            .goal(context, &delete.table, delete.indexed.as_ref(), &event)
            .await?;
        self.check(context, Action::Delete(goal.name))?;
        let item = visible(delete.alias.as_ref(), goal.source, goal.names.clone());
        let context = self.over(context, vec![item]);
        let filter = match delete.filter {
            Some(filter) => Some(self.scalar(context, filter).await?),
            None => None,
        };
        if let Some(table) = goal.table {
            self.keys(table, Change::Delete)?;
        }
        let mut triggers = Vec::new();
        self.fire(&goal, &event, None, &mut triggers)?;
        if let Some(table) = goal.table
            && (!delete.returning.is_empty() || !triggers.is_empty())
        {
            // They see all of a row that goes.
            for column in 0..table.columns.len() {
                self.needs(table, column, true);
            }
        }
        Ok(Write {
            target: goal.source,
            conflict: None,
            kind: WriteKind::Delete { filter },
            returning: None,
            triggers,
            replaced: Vec::new(),
        })
    }

    /// Notes the triggers that something sets off, in the order in which they run.
    /// Each is resolved once, later, so they can set each other off.
    fn fire(
        &self,
        goal: &Goal<'a>,
        event: &Event<'_>,
        conflict: Option<Conflict>,
        triggers: &mut Vec<FiredId>,
    ) -> Result<()> {
        self.set_off((goal.name, goal.source), event, conflict, triggers)
    }

    /// The triggers of rows that a new one replaces.
    fn replaced(&self, goal: &Goal<'a>, conflict: Option<Conflict>) -> Result<Vec<FiredId>> {
        let mut triggers = Vec::new();
        let replaces = goal.table.is_some_and(|table| replaces(table, conflict));
        if self.limits.recursive_triggers && replaces {
            let conflict = Some(Conflict::Replace);
            self.fire(goal, &Event::Delete, conflict, &mut triggers)?;
        }
        Ok(triggers)
    }

    /// The triggers of rows that a foreign key changes.
    pub(super) fn set_off_by_key(
        &self,
        table: &'a Table,
        children: SourceId,
        change: &Change,
    ) -> Result<Vec<FiredId>> {
        let mut triggers = Vec::new();
        let own = (&*table.name, children);
        match change {
            Change::Insert => {}
            Change::Delete => self.set_off(own, &Event::Delete, None, &mut triggers)?,
            Change::Update(columns) => {
                let names = columns
                    .iter()
                    .filter_map(|column| table.columns.get(*column));
                let names: Vec<_> = names.map(|column| &*column.name).collect();
                let conflict = Some(Conflict::Abort);
                self.set_off(own, &Event::Update(&names), conflict, &mut triggers)?;
            }
        }
        Ok(triggers)
    }

    fn set_off(
        &self,
        (table, source): (&str, SourceId),
        event: &Event<'_>,
        conflict: Option<Conflict>,
        triggers: &mut Vec<FiredId>,
    ) -> Result<()> {
        if self.purpose == Purpose::Names {
            return Ok(());
        }
        let own = self.schema.triggers_on(table);
        for trigger in own.filter(|trigger| event.sets_off(trigger)) {
            self.spend(1)?;
            let key = (
                folded(&trigger.name),
                conflict.map(|conflict| conflict as u8),
            );
            let known = self.state.borrow().fired.get(&key).copied();
            let id = match known {
                Some(id) => id,
                None => self.fired(source, trigger, conflict)?,
            };
            if !triggers.contains(&id) {
                triggers.push(id);
            }
        }
        Ok(())
    }

    fn fired(
        &self,
        target: SourceId,
        trigger: &'a Arc<Trigger>,
        conflict: Option<Conflict>,
    ) -> Result<FiredId> {
        let event = &trigger.create.event;
        let row = |has: bool| {
            let fired = || self.row_as(SourceKind::Fired(target), target, true);
            has.then(fired).transpose()
        };
        let old = row(*event != TriggerEvent::Insert)?;
        let new = row(*event != TriggerEvent::Delete)?;
        let mut state = self.state.borrow_mut();
        let id = FiredId(number(state.out.fired.len())?);
        state.out.fired.push(Fired {
            trigger: Arc::clone(trigger),
            old,
            new,
            when: None,
            steps: Vec::new(),
        });
        let key = (
            folded(&trigger.name),
            conflict.map(|conflict| conflict as u8),
        );
        state.fired.insert(key, id);
        let rows = Rows { old, new };
        state
            .jobs
            .push_back(Job::Trigger(id, trigger, rows, conflict));
        Ok(id)
    }

    /// The condition and the statements of a trigger.
    pub(super) async fn trigger(
        &self,
        id: FiredId,
        trigger: &'a Arc<Trigger>,
        rows: Rows,
        or: Option<Conflict>,
    ) -> Result<()> {
        let context = Context {
            rows: Some(rows),
            or,
            ..self.inside(Inside::Trigger(&trigger.name), None, &trigger.definition)
        };
        let when = match trigger.create.when {
            Some(when) => Some(self.scalar(context, when).await?),
            None => None,
        };
        let mut steps = Vec::with_capacity(trigger.create.steps.len());
        for step in &trigger.create.steps {
            let writing = match step {
                TriggerStep::Select(select) => {
                    steps.push(Step::Query(self.query(context, *select, None).await?.0));
                    continue;
                }
                TriggerStep::Insert(insert) => Writing::Insert(insert),
                TriggerStep::Update(update) => Writing::Update(update),
                TriggerStep::Delete(delete) => Writing::Delete(delete),
            };
            steps.push(Step::Write(self.write(context, writing).await?.0));
        }
        if let Some(fired) = self.state.borrow_mut().out.fired.get_mut(id.0 as usize) {
            fired.when = when;
            fired.steps = steps;
        }
        Ok(())
    }

    pub(super) fn table_scope(&self, table: &Arc<Table>) -> Result<(SourceId, ScopeId)> {
        let names = SourceNames::Table(Arc::clone(table));
        let source = Source {
            kind: SourceKind::Table(Arc::clone(table)),
            indexed: None,
        };
        let source = self.push_source(source, names.clone())?;
        let scope = self.push_scope(Scope {
            items: Rc::new(vec![visible(None, source, names)]),
            ..Scope::default()
        });
        Ok((source, scope))
    }
}
