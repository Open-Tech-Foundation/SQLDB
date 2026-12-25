//! What the names written in the schema stand for, so that a change of a table can
//! find those it is about, and tell whether others changed their meaning.

use std::sync::Arc;

use otf_sqldb_syntax::{
    ColumnConstraint, Expr as Written, ExprId, Literal, Name, Ordering, Statement, TableBody,
    TableConstraint, TriggerEvent, TriggerStep,
};

use super::schema::Job;
use super::scope::{Content, SourceNames, Visible};
use super::{Answer, Context, Purpose, QueryLimits, Request, Resolver, Rows, Rule};
use crate::error::{Error, ErrorKind, Result};
use crate::policy::{AllowAll, Inside};
use crate::resolved::{Expr, ExprId as Value, SourceId};
use crate::schema::{Schema, Trigger, View};
use crate::table::{Definition, Indexed, Table, folded};

/// A name in the text of an object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Note {
    /// The bytes it takes, with its quotes.
    pub(crate) at: (u32, u32),
    pub(crate) meaning: Meaning,
}

/// What a name stands for. Names of tables are in lower case.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Meaning {
    Table(Box<str>),
    /// A column by its place.
    Column(Box<str>, usize),
    /// The row number, by one of its own names.
    Rowid(Box<str>),
    /// A column that tables are joined by, with `USING` or `NATURAL`. The latter has no
    /// name, so no place in the text.
    Joined(Box<str>, usize),
    /// A column by its name in lower case, to which a foreign key refers. Neither it
    /// nor the table need exist.
    Key(Box<str>, Box<str>),
    /// Nothing: a string in double quotes, as old schemas have.
    Text,
    /// Nothing: a column that a trigger writes to, and that is not there. The trigger
    /// fails when it runs, which hinders no change of a table.
    Nothing,
}

/// Something of the schema that has a text.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Object<'a> {
    Table(&'a Arc<Table>),
    /// An index, by its place in the table.
    Index(&'a Arc<Table>, usize),
    View(&'a Arc<View>),
    Trigger(&'a Arc<Trigger>),
}

impl<'a> Object<'a> {
    /// All of a schema, but for the tables of modules.
    pub(crate) fn all(schema: &'a Schema) -> Vec<Self> {
        let mut found = Vec::new();
        // The first is that of the schema itself.
        for table in schema.tables().skip(1) {
            if !matches!(table.kind, crate::table::TableKind::Virtual { .. }) {
                found.push(Self::Table(table));
            }
            for (place, index) in table.indexes.iter().enumerate() {
                if index.definition.is_some() {
                    found.push(Self::Index(table, place));
                }
            }
        }
        found.extend(schema.views().map(Self::View));
        found.extend(schema.triggers().map(Self::Trigger));
        found
    }

    pub(crate) fn definition(self) -> &'a Arc<Definition> {
        match self {
            Self::Table(table) => &table.definition,
            Self::Index(table, place) => {
                let index = table.indexes.get(place);
                let own = index.and_then(|index| index.definition.as_ref());
                own.unwrap_or(&table.definition)
            }
            Self::View(view) => &view.definition,
            Self::Trigger(trigger) => &trigger.definition,
        }
    }

    /// Its kind as the schema's table has it, and its name.
    pub(crate) fn named(self) -> (&'static str, &'a str) {
        match self {
            Self::Table(table) => ("table", &table.name),
            Self::Index(table, place) => {
                let index = table.indexes.get(place);
                ("index", index.map_or("", |index| &index.name))
            }
            Self::View(view) => ("view", &view.name),
            Self::Trigger(trigger) => ("trigger", &trigger.name),
        }
    }
}

/// What the names in the text of an object stand for, in the order they stand there.
///
/// # Errors
///
/// When one stands for nothing, or the object makes no sense in another way.
pub(crate) fn notes(
    schema: &Schema,
    object: Object<'_>,
    limits: &QueryLimits,
) -> Result<Vec<Note>> {
    let definition = object.definition();
    let most = limits.expanded.saturating_add(definition.sql.len());
    let resolver = Resolver::new(schema, &AllowAll, limits, most, Purpose::Names);
    resolver.state.borrow_mut().noting = Some(definition.sql.as_ptr());
    resolver.names_in(object).map_err(|error| {
        if error.inside.is_some() || matches!(error.kind, ErrorKind::Limit(_)) {
            return error;
        }
        let (kind, name) = object.named();
        Error {
            at: None,
            inside: Some(format!("the {kind} {name}").into()),
            ..error
        }
    })?;
    let notes = std::mem::take(&mut resolver.state.borrow_mut().notes);
    Ok(notes.into_iter().collect())
}

/// Where a string or a name in quotes ends that starts here.
fn end_of(sql: &str, start: usize) -> Option<usize> {
    let mut bytes = sql.as_bytes().get(start..)?.iter().enumerate();
    let (_, quote) = bytes.next().filter(|(_, first)| **first == b'\'')?;
    let mut bytes = bytes.peekable();
    while let Some((place, byte)) = bytes.next() {
        if byte == quote && bytes.next_if(|(_, next)| *next == quote).is_none() {
            return start.checked_add(place)?.checked_add(1);
        }
    }
    None
}

impl<'a> Resolver<'a> {
    /// Whether what this text says is to be noted.
    fn is_noted(&self, context: Context<'_>) -> bool {
        self.state.borrow().noting == Some(context.sql.as_ptr())
    }

    pub(super) fn note(&self, context: Context<'_>, at: (u32, u32), meaning: Meaning) {
        if self.is_noted(context) {
            let mut state = self.state.borrow_mut();
            state.notes.insert(Note { at, meaning });
        }
    }

    pub(super) fn note_name(&self, context: Context<'_>, name: &Name, meaning: Meaning) {
        self.note(context, (name.at.start, name.at.end), meaning);
    }

    /// The table whose columns a source has.
    fn stored_table(&self, source: SourceId) -> Option<Box<str>> {
        let state = self.state.borrow();
        let mut names = state.names.get(source.0 as usize)?;
        loop {
            names = match names {
                SourceNames::Table(table) => return Some(folded(&table.name)),
                SourceNames::Row(of, _) => of,
                SourceNames::Query { .. } => return None,
            };
        }
    }

    /// The columns of tables that a value is just one of, with their tables.
    fn columns_in(&self, value: Value) -> Vec<(Box<str>, Option<usize>)> {
        let sources: Vec<(SourceId, Option<usize>)> = {
            let state = self.state.borrow();
            let one = |value: Value| match state.out.expr(value) {
                Expr::Column(source, place) => Some((*source, Some(*place))),
                Expr::Rowid(source) => Some((*source, None)),
                _ => None,
            };
            match state.out.expr(value) {
                Expr::Coalesce(values) => values.iter().copied().filter_map(one).collect(),
                _ => one(value).into_iter().collect(),
            }
        };
        let table = |(source, place)| Some((self.stored_table(source)?, place));
        sources.into_iter().filter_map(table).collect()
    }

    /// Notes what a name was found to be.
    pub(super) fn note_value(&self, context: Context<'_>, name: &Name, value: Value) {
        if !self.is_noted(context) {
            return;
        }
        for (table, place) in self.columns_in(value) {
            let meaning = match place {
                Some(place) => Meaning::Column(table, place),
                None => Meaning::Rowid(table),
            };
            self.note_name(context, name, meaning);
        }
    }

    /// Notes the name of a table before that of a column, if it is no alias.
    pub(super) fn note_table(&self, context: Context<'_>, name: &Name, item: &Visible) {
        if !self.is_noted(context) {
            return;
        }
        let table = match &item.content {
            Content::Source(source, _) if item.alias.is_none() => self.stored_table(*source),
            Content::Source(..) => None,
            Content::Nested(entries) => entries.own_table(&name.text).map(folded),
        };
        if let Some(table) = table {
            self.note_name(context, name, Meaning::Table(table));
        }
    }

    /// Notes the columns that tables are joined by.
    pub(super) fn note_joined(&self, context: Context<'_>, name: Option<&Name>, value: Value) {
        if !self.is_noted(context) {
            return;
        }
        let at = name.map_or((0, 0), |name| (name.at.start, name.at.end));
        for (table, place) in self.columns_in(value) {
            if let Some(place) = place {
                self.note(context, at, Meaning::Joined(table, place));
            }
        }
    }

    fn names_in(&self, object: Object<'a>) -> Result<()> {
        match object {
            Object::Table(table) => self.names_in_table(table),
            Object::Index(table, place) => self.names_in_index(table, place),
            Object::View(view) => {
                let context = self.inside(Inside::View(&view.name), None, &view.definition);
                match self.run(Request::Query(context, view.create.select, None))? {
                    Answer::Query(..) => Ok(()),
                    _ => Err(ErrorKind::Limit("nesting").into()),
                }
            }
            Object::Trigger(trigger) => self.names_in_trigger(trigger),
        }
    }

    fn names_in_table(&self, table: &'a Arc<Table>) -> Result<()> {
        let Statement::CreateTable(create) = &table.definition.parsed.statement else {
            return Ok(());
        };
        let context = self.own(table, None, Rule::Free);
        let own = folded(&table.name);
        self.note_name(context, &create.name.name, Meaning::Table(own.clone()));
        let TableBody::Columns {
            columns,
            constraints,
            ..
        } = &create.body
        else {
            return Ok(());
        };
        let column = |name: &Name| {
            if let Some(place) = table.column(&name.text) {
                self.note_name(context, name, Meaning::Column(own.clone(), place));
            }
        };
        let refers = |to: &otf_sqldb_syntax::Reference| {
            let parent = folded(&to.table.text);
            for name in &to.columns {
                let key = Meaning::Key(parent.clone(), folded(&name.text));
                self.note_name(context, name, key);
            }
            self.note_name(context, &to.table, Meaning::Table(parent));
        };
        for written in columns {
            self.spend(1)?;
            column(&written.name);
            for constraint in &written.constraints {
                if let ColumnConstraint::References(to) = &constraint.rule {
                    refers(to);
                }
            }
        }
        for constraint in constraints {
            self.spend(1)?;
            match &constraint.rule {
                TableConstraint::PrimaryKey { columns, .. }
                | TableConstraint::Unique { columns, .. } => {
                    self.note_parts(context, table, columns);
                }
                TableConstraint::ForeignKey {
                    columns,
                    references,
                    ..
                } => {
                    columns.iter().for_each(column);
                    refers(references);
                }
                TableConstraint::Nothing | TableConstraint::Check(..) => {}
            }
        }
        self.run(Request::Job(Job::Values(table)))?;
        for (place, column) in table.columns.iter().enumerate() {
            if column.generated.is_some() {
                let job = Job::Generated {
                    table,
                    column: place,
                    quiet: true,
                };
                self.run(Request::Job(job))?;
            }
        }
        Ok(())
    }

    /// Notes the columns in the list of a key or an index. Expressions are left out.
    fn note_parts(&self, context: Context<'a>, table: &Table, terms: &[Ordering]) {
        for term in terms {
            let mut expr = term.expr;
            while let Written::Collate(value, _) = context.tree.expr(expr) {
                expr = *value;
            }
            let (at, name) = match context.tree.expr(expr) {
                Written::Column {
                    schema: None,
                    table: None,
                    column,
                } => (Some((column.at.start, column.at.end)), &column.text),
                Written::Literal(Literal::Text(text)) => (self.string(context, expr), text),
                _ => continue,
            };
            if let (Some(at), Some(place)) = (at, table.column(name)) {
                self.note(context, at, Meaning::Column(folded(&table.name), place));
            }
        }
    }

    /// The bytes of a string that stands for a name.
    fn string(&self, context: Context<'a>, expr: ExprId) -> Option<(u32, u32)> {
        let start = context.tree.start(expr);
        let end = end_of(context.sql, start)?;
        Some((u32::try_from(start).ok()?, u32::try_from(end).ok()?))
    }

    fn names_in_index(&self, table: &'a Arc<Table>, place: usize) -> Result<()> {
        let Some((index, definition)) = table
            .indexes
            .get(place)
            .and_then(|index| Some((index, index.definition.as_ref()?)))
        else {
            return Ok(());
        };
        let Statement::CreateIndex(create) = &definition.parsed.statement else {
            return Ok(());
        };
        let (_, scope) = self.table_scope(table)?;
        let of = |rule| Context {
            tree: definition.tree(),
            sql: &definition.sql,
            ..self.own(table, Some(scope), rule)
        };
        let context = of(Rule::Index);
        let own = Meaning::Table(folded(&table.name));
        self.note_name(context, &create.table, own);
        self.note_parts(context, table, &create.columns);
        let exprs = index.parts.iter().filter_map(|part| match part.value {
            Indexed::Expr(expr) => Some((context, expr)),
            _ => None,
        });
        let filter = index.filter.map(|filter| (of(Rule::Filter), filter));
        for (context, expr) in exprs.chain(filter) {
            self.run(Request::Expr(context, expr))?;
        }
        Ok(())
    }

    fn names_in_trigger(&self, trigger: &'a Arc<Trigger>) -> Result<()> {
        let create = &trigger.create;
        let schema = self.schema;
        let (source, table) = match (
            schema.table(&create.table.name.text),
            schema.view(&create.table.name.text),
        ) {
            (Some(table), _) => (self.table_scope(table)?.0, Some(table)),
            (None, Some(view)) => {
                let context = self.inside(Inside::View(&view.name), None, &view.definition);
                (self.view_source(context, view)?, None)
            }
            (None, None) => return Ok(()),
        };
        let row = |has: bool| has.then(|| self.row(source, true)).transpose();
        let rows = Rows {
            old: row(create.event != TriggerEvent::Insert)?,
            new: row(create.event != TriggerEvent::Delete)?,
        };
        let context = Context {
            rows: Some(rows),
            ..self.inside(Inside::Trigger(&trigger.name), None, &trigger.definition)
        };
        if let Some(table) = table {
            let own = folded(&table.name);
            self.note_name(context, &create.table.name, Meaning::Table(own.clone()));
            if let TriggerEvent::Update(columns) = &create.event {
                for name in columns {
                    if let Some(place) = table.column(&name.text) {
                        self.note_name(context, name, Meaning::Column(own.clone(), place));
                    }
                }
            }
        }
        if let Some(when) = create.when {
            self.run(Request::Expr(context, when))?;
        }
        for step in &create.steps {
            self.run(match step {
                TriggerStep::Select(select) => Request::Query(context, *select, None),
                TriggerStep::Insert(insert) => {
                    Request::Write(context, super::Writing::Insert(insert))
                }
                TriggerStep::Update(update) => {
                    Request::Write(context, super::Writing::Update(update))
                }
                TriggerStep::Delete(delete) => {
                    Request::Write(context, super::Writing::Delete(delete))
                }
            })?;
        }
        Ok(())
    }
}
