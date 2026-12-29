//! Statements that change the schema: they make and drop tables, indexes, views
//! and triggers, and alter tables.
//!
//! These change rows of the schema's table, the trees of what they make, and the
//! schema's version. What takes a pass over rows, as filling an index does, is a
//! program like that of any other statement.

use otf_sqldb_format::{PageNumber, Value};
use otf_sqldb_storage::{Changes, Cursor, Source, Storage};
use otf_sqldb_syntax::{
    CreateIndex, CreateTable, CreateTrigger, CreateView, Name, ObjectKind, ObjectName, Options,
    Parsed, Statement, TableBody, TriggerEvent, TriggerTime, parse,
};

use crate::affinity::Affinity;
use crate::compile::{compile, fill};
use crate::error::{Error, ErrorKind, Result, invalid};
use crate::host::Session;
use crate::machine::{Later, RunLimits, Stop};
use crate::policy::{AllowAll, Policy};
use crate::program::Program;
use crate::resolve::{ForeignKeys, QueryLimits, definition, emptying, permit, resolve};
use crate::schema::{Limits, Row, Schema, define};
use crate::table::{Rules, Table, TableKind, same_name};
use crate::value::OwnedValue;

mod alter;

/// What a statement that changes the schema may do, and is given.
#[allow(missing_docs)]
pub struct Making<'a> {
    pub policy: &'a dyn Policy,
    pub query: &'a QueryLimits,
    pub run: RunLimits,
    pub schema: Limits,
    pub statements: &'a Options,
    /// Whether every new table must be `STRICT`.
    pub strict_tables: bool,
    pub parameters: &'a [OwnedValue],
    pub stop: Option<Stop<'a>>,
    pub session: Session<'a>,
}

/// What such a statement did.
#[derive(Debug)]
pub struct Made {
    /// The schema now.
    pub schema: Schema,
    /// The foreign keys that a dropped table leaves broken. They are to be checked
    /// when the transaction ends, with [`check_later`](crate::check_later).
    pub later: Vec<Later>,
}

/// Runs a statement that makes, alters or drops a table, or makes or drops an index, a view or a
/// trigger. Returns `None`
/// if there was nothing to do, as `IF EXISTS` and `IF NOT EXISTS` allow.
///
/// `schema` must be that of `changes`. If this fails, what it did until then stays in
/// `changes`, and must be undone.
///
/// # Errors
///
/// When what it makes is already there or makes no sense, what it drops is not there
/// or is needed, the host's policy refuses, or the storage fails.
pub fn change_schema<S: Storage>(
    parsed: &Parsed,
    sql: &str,
    schema: &Schema,
    changes: &mut Changes<S>,
    making: &Making<'_>,
) -> Result<Option<Made>> {
    permit(parsed, sql, making.policy)?;
    let mut maker = Maker {
        parsed,
        sql,
        schema,
        changes,
        making,
        later: Vec::new(),
    };
    let schema = match &parsed.statement {
        Statement::CreateTable(create) => maker.table(create)?,
        Statement::CreateIndex(create) => maker.index(create)?,
        Statement::CreateView(create) => maker.view(create)?,
        Statement::Drop {
            kind,
            if_exists,
            name,
        } => maker.drop(*kind, *if_exists, name)?,
        Statement::CreateTrigger(create) => maker.trigger(create)?,
        Statement::CreateVirtualTable(create) => {
            return Err(unsupported(&format!(
                "tables of the module {}",
                create.module.text
            )));
        }
        Statement::AlterTable(name, how) => Some(maker.alter(name, how)?),
        _ => return Err(ErrorKind::Internal("not a change of the schema".into()).into()),
    };
    let later = maker.later;
    Ok(schema.map(|schema| Made { schema, later }))
}

fn unsupported(what: &str) -> Error {
    ErrorKind::Unsupported(what.into()).into()
}

fn no_such(what: &'static str, name: &Name) -> Error {
    Error {
        at: Some(name.at.start as usize),
        ..ErrorKind::NoSuch {
            what,
            name: name.text.as_ref().into(),
        }
        .into()
    }
}

/// Checks that an object is in the schema that there is.
fn in_main(name: &ObjectName) -> Result<()> {
    match &name.schema {
        None => Ok(()),
        Some(schema) if same_name(&schema.text, "main") => Ok(()),
        Some(schema) if same_name(&schema.text, "temp") => Err(temporary()),
        Some(schema) => Err(no_such("database", schema)),
    }
}

fn temporary() -> Error {
    unsupported("temporary tables and views")
}

fn is_reserved(name: &str) -> bool {
    let start = name.get(..7);
    start.is_some_and(|start| same_name(start, "sqlite_"))
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn text_value(name: &str) -> OwnedValue {
    Value::Text(name.as_bytes()).into()
}

struct Maker<'a, S> {
    parsed: &'a Parsed,
    sql: &'a str,
    schema: &'a Schema,
    changes: &'a mut Changes<S>,
    making: &'a Making<'a>,
    later: Vec<Later>,
}

impl<S: Storage> Maker<'_, S> {
    /// The statement from this name on.
    fn text_from(&self, name: &Name) -> &str {
        let text = self.sql.get(name.at.start as usize..self.parsed.at.end);
        text.unwrap_or_default()
    }

    fn rules(&self) -> Rules {
        Rules {
            columns: self.making.schema.columns,
            descending: true,
        }
    }

    /// Checks that a new table, index or view can have a name. Returns whether there is
    /// one of the same kind, which `IF NOT EXISTS` allows.
    fn is_there(&self, name: &ObjectName, index: bool, allowed: bool) -> Result<bool> {
        in_main(name)?;
        let name = &name.name.text;
        if is_reserved(name) {
            let why = format!("object name reserved for internal use: {name}");
            return Err(invalid(why));
        }
        let kind = if self.schema.table(name).is_some() {
            "table"
        } else if self.schema.view(name).is_some() {
            "view"
        } else if self.schema.index(name).is_some() {
            "index"
        } else {
            return Ok(false);
        };
        if index != (kind == "index") {
            let article = if index { "a table" } else { "an index" };
            return Err(invalid(format!("there is already {article} named {name}")));
        }
        if allowed {
            return Ok(true);
        }
        Err(invalid(format!("{kind} {name} already exists")))
    }

    /// Adds rows to the schema's table.
    fn add(&mut self, schema: &Schema, rows: &[Row]) -> Result<Schema> {
        let mut cursor = Cursor::on_table(&*self.changes, PageNumber::MIN);
        let last = if cursor.last()? {
            cursor.rowid()?.unwrap_or_default()
        } else {
            0
        };
        // First, as it checks the limits.
        let schema = schema.with(rows, self.making.schema, self.making.statements)?;
        for (row, rowid) in rows.iter().zip(last.max(0)..) {
            let rowid = rowid
                .checked_add(1)
                .ok_or(ErrorKind::Limit("rows of the schema"))?;
            self.changes.put_row(PageNumber::MIN, rowid, &row.write())?;
        }
        Ok(schema)
    }

    /// Runs a program to its end.
    fn run(&mut self, program: &Program, parameters: &[OwnedValue]) -> Result<()> {
        let mut rows = program
            .write(self.changes, parameters, self.making.run, self.making.stop)
            .within(self.making.session);
        while rows.next()?.is_some() {}
        self.later.extend(rows.take_later());
        Ok(())
    }

    /// Runs a statement that nobody wrote.
    fn run_text(&mut self, schema: &Schema, sql: &str, parameters: &[OwnedValue]) -> Result<()> {
        let program = self.program_of(schema, sql)?;
        self.run(&program, parameters)
    }

    fn program_of(&self, schema: &Schema, sql: &str) -> Result<Program> {
        let parsed = parse(sql, 0, self.making.statements)?;
        let parsed = parsed.ok_or_else(|| ErrorKind::Internal("no statement".into()))?;
        let limits = QueryLimits {
            foreign_keys: ForeignKeys::Off,
            ..*self.making.query
        };
        let resolved = resolve(&parsed, sql, schema, &AllowAll, &limits)?;
        compile(&resolved, &limits)
    }

    fn table(&mut self, create: &CreateTable) -> Result<Option<Schema>> {
        if create.temporary {
            return Err(temporary());
        }
        if self.is_there(&create.name, false, create.if_not_exists)? {
            return Ok(None);
        }
        let strict = matches!(create.body, TableBody::Columns { strict: true, .. });
        if self.making.strict_tables && !strict {
            let name = &create.name.name.text;
            return Err(invalid(format!("table {name} is not STRICT")));
        }
        let (text, query) = match &create.body {
            TableBody::Columns { .. } => (self.text_from(&create.name.name).to_owned(), None),
            TableBody::Select { at, .. } => {
                let query = self.sql.get(*at as usize..self.parsed.at.end);
                let query = query.unwrap_or_default();
                let columns = self.columns_of(query, *at as usize)?;
                (
                    format!("{}({columns})", quoted(&create.name.name.text)),
                    Some(query.to_owned()),
                )
            }
        };
        let (table, text) = self.without_null(format!("CREATE TABLE {text}"))?;
        let root = if table.without_rowid() {
            self.changes.create_index()?
        } else {
            self.changes.create_table()?
        };
        let name = &table.name;
        let row = |kind: &str, own: &str, root, sql: Option<String>| Row {
            kind: kind.into(),
            name: own.into(),
            table: name.clone(),
            root: Some(root),
            sql: sql.map(Into::into),
        };
        let mut rows = vec![row("table", name, root, Some(text))];
        for index in &table.indexes {
            let is_table =
                table.without_rowid() && index.origin == crate::table::Origin::PrimaryKey;
            if !is_table {
                let root = self.changes.create_index()?;
                rows.push(row("index", &index.name, root, None));
            }
        }
        if table.autoincrement && self.schema.table("sqlite_sequence").is_none() {
            rows.push(Row {
                kind: "table".into(),
                name: "sqlite_sequence".into(),
                table: "sqlite_sequence".into(),
                root: Some(self.changes.create_table()?),
                sql: Some("CREATE TABLE sqlite_sequence(name,seq)".into()),
            });
        }
        let query = match query {
            None => None,
            // Before the schema's table has the new rows, as the query may read it.
            Some(query) => {
                let schema = self
                    .schema
                    .with(&rows, self.making.schema, self.making.statements)?;
                let sql = format!("INSERT INTO {} {query}", quoted(name));
                Some((schema, sql))
            }
        };
        if let Some((schema, sql)) = query {
            self.run_text(&schema, &sql, self.making.parameters)?;
        }
        let schema = self.add(self.schema, &rows)?;
        self.sound(&schema, name)?;
        self.changes.schema_changed()?;
        Ok(Some(schema))
    }

    /// Checks what the definition of a table calculates.
    fn sound(&self, schema: &Schema, table: &str) -> Result<()> {
        let table = schema.table(table);
        let table = table.ok_or_else(|| ErrorKind::Internal("a new table".into()))?;
        definition(schema, table, None, self.making.query).map(|_| ())
    }

    /// The columns of a table that is to hold the rows of a query.
    fn columns_of(&self, query: &str, at: usize) -> Result<String> {
        const START: &str = "SELECT * FROM (";
        let sql = format!("{START}{query}\n)");
        // Errors are about the statement that was given.
        let moved = |mut error: Error| {
            let there = error.at.and_then(|place| place.checked_sub(START.len()));
            error.at = there.and_then(|place| place.checked_add(at));
            error
        };
        let options = Options {
            // Of which this is a part.
            text: usize::MAX,
            nesting: self.making.statements.nesting.saturating_add(2),
            ..self.making.statements.clone()
        };
        let parsed = parse(&sql, 0, &options)
            .map_err(|error| moved(error.into()))?
            .ok_or_else(|| ErrorKind::Internal("no query".into()))?;
        let (policy, limits) = (self.making.policy, self.making.query);
        let resolved = resolve(&parsed, &sql, self.schema, policy, limits).map_err(moved)?;
        let columns = resolved
            .root()
            .map_or(&[][..], |query| query.columns.as_slice());
        let own = resolved.names().iter().zip(columns).map(|(name, column)| {
            let type_name = match column.affinity {
                None | Some(Affinity::Blob) => "",
                Some(Affinity::Text) => " TEXT",
                Some(Affinity::Numeric) => " NUM",
                Some(Affinity::Integer) => " INT",
                Some(Affinity::Real) => " REAL",
            };
            format!("{}{type_name}", quoted(name))
        });
        Ok(own.collect::<Vec<_>>().join(","))
    }

    /// The table that a statement defines, and the statement to store for it: with
    /// `NOT NULL` for each column of its primary key that could be `NULL` in SQLite
    /// (D21).
    fn without_null(&self, text: String) -> Result<(Table, String)> {
        let read = |text: &str| -> Result<(Table, Vec<usize>)> {
            let definition = define(text, self.making.statements)?;
            let Statement::CreateTable(create) = &definition.parsed.statement else {
                return Err(ErrorKind::Internal("a definition".into()).into());
            };
            let table = Table::define(create, &definition, self.rules())?;
            let mut ends = Vec::new();
            if let TableBody::Columns { columns, .. } = &create.body {
                for place in table.primary_key() {
                    let is_null = table
                        .columns
                        .get(place)
                        .is_some_and(|column| !column.not_null);
                    if is_null && table.rowid_column != Some(place) {
                        ends.extend(columns.get(place).map(|column| column.end as usize));
                    }
                }
            }
            Ok((table, ends))
        };
        let (table, mut ends) = read(&text)?;
        if ends.is_empty() {
            return Ok((table, text));
        }
        ends.sort_unstable();
        ends.dedup();
        let mut stored = String::with_capacity(text.len());
        let mut from = 0;
        for end in ends {
            stored.push_str(text.get(from..end).unwrap_or_default());
            stored.push_str(" NOT NULL");
            let next = text.get(end..).and_then(|rest| rest.chars().next());
            if next.is_some_and(|next| !next.is_ascii_whitespace() && !matches!(next, ',' | ')')) {
                stored.push(' ');
            }
            from = end;
        }
        stored.push_str(text.get(from..).unwrap_or_default());
        let (table, left) = read(&stored)?;
        if !left.is_empty() {
            return Err(ErrorKind::Internal("a primary key that can be NULL".into()).into());
        }
        Ok((table, stored))
    }

    fn index(&mut self, create: &CreateIndex) -> Result<Option<Schema>> {
        in_main(&create.name)?;
        if self.schema.view(&create.table.text).is_some() {
            return Err(invalid("views may not be indexed"));
        }
        let table = self.schema.table(&create.table.text);
        let table = table.ok_or_else(|| no_such("table", &create.table))?;
        if is_reserved(&table.name) {
            let why = format!("table {} may not be indexed", table.name);
            return Err(invalid(why));
        }
        if self.is_there(&create.name, true, create.if_not_exists)? {
            return Ok(None);
        }
        let unique = if create.unique { "UNIQUE " } else { "" };
        let sql = format!("CREATE {unique}INDEX {}", self.text_from(&create.name.name));
        let written = define(&sql, self.making.statements)?;
        if let Statement::CreateIndex(create) = &written.parsed.statement {
            // For its errors, which say what is wrong with the statement.
            crate::table::Index::define(create, table, &written, self.rules())?;
        }
        let row = Row {
            kind: "index".into(),
            name: create.name.name.text.clone(),
            table: table.name.clone(),
            root: Some(self.changes.create_index()?),
            sql: Some(sql.into()),
        };
        let name = row.name.clone();
        let schema = self.add(self.schema, &[row])?;
        let Some((table, _)) = schema.index(&name) else {
            return Err(ErrorKind::Internal("a new index".into()).into());
        };
        let place = table.indexes.iter().position(|own| own.name == name);
        let place = place.ok_or_else(|| ErrorKind::Internal("a new index".into()))?;
        let resolved = definition(&schema, table, Some(place), self.making.query)?;
        let program = fill(&resolved, place, self.making.query)?;
        self.run(&program, &[])?;
        self.changes.schema_changed()?;
        Ok(Some(schema))
    }

    /// What it does is not looked at before it runs, as in a view: it can name what is
    /// yet to be made.
    fn trigger(&mut self, create: &CreateTrigger) -> Result<Option<Schema>> {
        if create.temporary {
            return Err(unsupported("temporary triggers"));
        }
        in_main(&create.name)?;
        in_main(&create.table)?;
        let name = &create.name.name;
        let on = &create.table.name;
        let instead = create.time == Some(TriggerTime::InsteadOf);
        let schema = self.schema;
        let missing = || no_such("table", on);
        if schema.table(&on.text).is_none() && schema.view(&on.text).is_none() {
            return Err(missing());
        }
        if schema
            .table(&on.text)
            .is_some_and(|table| matches!(table.kind, TableKind::Virtual { .. }))
        {
            return Err(invalid("cannot create triggers on virtual tables"));
        }
        if is_reserved(&name.text) {
            let why = format!("object name reserved for internal use: {}", name.text);
            return Err(invalid(why));
        }
        if schema.trigger(&name.text).is_some() {
            if create.if_not_exists {
                return Ok(None);
            }
            return Err(invalid(format!("trigger {} already exists", name.text)));
        }
        let table = match (schema.table(&on.text), schema.view(&on.text)) {
            (Some(_), _) if is_reserved(&on.text) => {
                return Err(invalid("cannot create trigger on system table"));
            }
            (Some(table), _) if instead => {
                let why = format!("cannot create INSTEAD OF trigger on table: {}", table.name);
                return Err(invalid(why));
            }
            (Some(table), _) => Some(table),
            (None, Some(_)) if instead => None,
            (None, Some(view)) => {
                let time = match create.time {
                    Some(TriggerTime::After) => "AFTER",
                    _ => "BEFORE",
                };
                let why = format!("cannot create {time} trigger on view: {}", view.name);
                return Err(invalid(why));
            }
            (None, None) => return Err(missing()),
        };
        if let TriggerEvent::Update(columns) = &create.event
            && !columns.is_empty()
        {
            // SQLite takes these, and never runs the trigger for them.
            let names: Vec<Box<str>> = match (table, schema.view(&on.text)) {
                (Some(table), _) => table.columns.iter().map(|own| own.name.clone()).collect(),
                (None, Some(view)) => {
                    let parsed = crate::listing::query_of(view)?;
                    let limits = &self.making.query;
                    let mut left = limits.expanded;
                    crate::resolve::resolve_view(&parsed.0, &parsed.1, schema, limits, &mut left)?.1
                }
                (None, None) => Vec::new(),
            };
            let missing = |column: &&Name| !names.iter().any(|own| same_name(own, &column.text));
            if let Some(column) = columns.iter().find(missing) {
                return Err(no_such("column", column));
            }
        }
        if !self.parsed.tree.parameters().is_empty() {
            return Err(invalid("parameters are not allowed in triggers"));
        }
        let row = Row {
            kind: "trigger".into(),
            name: name.text.clone(),
            table: on.text.clone(),
            root: None,
            sql: Some(format!("CREATE TRIGGER {}", self.text_from(name)).into()),
        };
        let schema = self.add(self.schema, &[row])?;
        self.changes.schema_changed()?;
        Ok(Some(schema))
    }

    fn view(&mut self, create: &CreateView) -> Result<Option<Schema>> {
        if create.temporary {
            return Err(temporary());
        }
        if self.is_there(&create.name, false, create.if_not_exists)? {
            return Ok(None);
        }
        if !self.parsed.tree.parameters().is_empty() {
            return Err(invalid("parameters are not allowed in views"));
        }
        let name = &create.name.name;
        let row = Row {
            kind: "view".into(),
            name: name.text.clone(),
            table: name.text.clone(),
            root: None,
            sql: Some(format!("CREATE VIEW {}", self.text_from(name)).into()),
        };
        let schema = self.add(self.schema, &[row])?;
        self.changes.schema_changed()?;
        Ok(Some(schema))
    }

    fn drop(
        &mut self,
        kind: ObjectKind,
        if_exists: bool,
        name: &ObjectName,
    ) -> Result<Option<Schema>> {
        let missing = |what| {
            if if_exists {
                Ok(None)
            } else {
                Err(no_such(what, &name.name))
            }
        };
        in_main(name)?;
        let schema = self.schema;
        let text = &name.name.text;
        let same = |one: &str, two: &str| same_name(one, two);
        match kind {
            ObjectKind::Table => {
                if let Some(view) = schema.view(text) {
                    let why = format!("use DROP VIEW to delete view {}", view.name);
                    return Err(invalid(why));
                }
                let Some(table) = schema.table(text) else {
                    return missing("table");
                };
                self.drop_table(table)?;
                let name = &table.name;
                self.remove(|row| same(&row.table, name))?;
            }
            ObjectKind::View => {
                if let Some(table) = schema.table(text) {
                    let why = format!("use DROP TABLE to delete table {}", table.name);
                    return Err(invalid(why));
                }
                let Some(view) = schema.view(text) else {
                    return missing("view");
                };
                // Its triggers go with it.
                self.remove(|row| same(&row.table, &view.name))?;
            }
            ObjectKind::Index => {
                let Some((_, index)) = schema.index(text) else {
                    return missing("index");
                };
                if index.definition.is_none() {
                    return Err(invalid(
                        "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
                    ));
                }
                if schema.table("sqlite_stat1").is_some() {
                    let sql = "DELETE FROM sqlite_stat1 WHERE idx = ?1";
                    self.run_text(schema, sql, &[text_value(&index.name)])?;
                }
                if let Some(root) = index.root {
                    self.changes.drop_tree(root)?;
                }
                self.remove(|row| &*row.kind == "index" && same(&row.name, &index.name))?;
            }
            ObjectKind::Trigger => {
                let Some(trigger) = schema.trigger(text) else {
                    return missing("trigger");
                };
                self.remove(|row| &*row.kind == "trigger" && same(&row.name, &trigger.name))?;
            }
        }
        self.changes.schema_changed()?;
        let schema = Schema::read(
            &*self.changes,
            4,
            self.making.schema,
            self.making.statements,
        )?;
        Ok(Some(schema))
    }

    /// Removes the rows of a table, and its trees.
    fn drop_table(&mut self, table: &std::sync::Arc<Table>) -> Result<()> {
        let schema = self.schema;
        let name = &table.name;
        if is_reserved(name) && !name.get(7..11).is_some_and(|name| same_name(name, "stat")) {
            return Err(invalid(format!("table {name} may not be dropped")));
        }
        let Some(root) = table.root else {
            return Err(unsupported("dropping tables of a module"));
        };
        let limits = self.making.query;
        let referred = schema.referring(name).next().is_some();
        if limits.foreign_keys != ForeignKeys::Off && referred {
            let resolved = emptying(schema, table, limits)?;
            self.run(&compile(&resolved, limits)?, &[])?;
        }
        for (own, column) in [("sqlite_sequence", "name"), ("sqlite_stat1", "tbl")] {
            if schema.table(own).is_some() && !same_name(name, own) {
                let sql = format!("DELETE FROM {own} WHERE {column} = ?1");
                self.run_text(schema, &sql, &[text_value(name)])?;
            }
        }
        self.changes.drop_tree(root)?;
        for index in table.indexes.iter().filter_map(|index| index.root) {
            // Without row numbers the primary key is the table.
            if index != root {
                self.changes.drop_tree(index)?;
            }
        }
        Ok(())
    }

    /// Removes rows of the schema's table.
    fn remove(&mut self, goes: impl Fn(&Row) -> bool) -> Result<()> {
        let mut going = Vec::new();
        let pages = self.changes.pages();
        let mut cursor = Cursor::on_table(&*self.changes, PageNumber::MIN);
        let mut more = cursor.first()?;
        while more {
            let record = cursor.record()?;
            if goes(&Row::read(&record.unwrap_or_default(), pages)?) {
                going.extend(cursor.rowid()?);
            }
            more = cursor.forward()?;
        }
        for rowid in going {
            self.changes.remove_row(PageNumber::MIN, rowid)?;
        }
        Ok(())
    }
}
