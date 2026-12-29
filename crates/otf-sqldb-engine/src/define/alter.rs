//! `ALTER TABLE`: edits the text of what the schema holds, and leaves the rest of each
//! text as it was written.
//!
//! What a name in the schema stands for says whether a change is about it. After a
//! change every other name must still stand for what it did, or the change fails.

use std::collections::{BTreeMap, BTreeSet};

use otf_sqldb_format::{KeyPart, PageNumber, Record, write_record};
use otf_sqldb_storage::{Cursor, Source, Storage};
use otf_sqldb_syntax::{
    Alteration, Column as WrittenColumn, ColumnConstraint, Conflict, Constraint as Written, Name,
    ObjectName, Quote, Statement, TableBody, TableConstraint, Written as Text,
};

use super::{Maker, in_main, is_reserved, no_such, quoted, text_value, unsupported};
use crate::compile::{default, written};
use crate::error::{Constraint, ConstraintKind, Error, ErrorKind, Result, Undoes, invalid};
use crate::resolve::{ForeignKeys, Meaning, Note, Object, notes, own_expressions, unwritten};
use crate::resolved::collation;
use crate::schema::{Row, Schema, define};
use crate::table::{Indexed, Origin, Table, TableKind, folded, same_name};
use crate::value::OwnedValue;

/// Rows of a table that are written at once, and about how many bytes.
const ROWS: usize = 1000;
const BYTES: usize = 1 << 20;

/// What stands instead of the bytes of a text.
type Edit = ((u32, u32), String);

/// The parts of a `CREATE TABLE` that lists its columns.
struct Body<'t> {
    columns: &'t [WrittenColumn],
    constraints: &'t [Written<TableConstraint>],
    close: u32,
}

fn body(table: &Table) -> Result<Body<'_>> {
    if let Statement::CreateTable(create) = &table.definition.parsed.statement
        && let TableBody::Columns {
            columns,
            constraints,
            close,
            ..
        } = &create.body
    {
        return Ok(Body {
            columns,
            constraints,
            close: *close,
        });
    }
    Err(ErrorKind::Internal("a table without columns".into()).into())
}

/// A text with some of its parts replaced. Of two edits that overlap, the second starts
/// where the first ends.
fn edited(sql: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|((from, to), _)| (*from, *to));
    let mut out = String::with_capacity(sql.len());
    let mut done = 0;
    for ((from, to), text) in edits {
        let from = (from as usize).max(done);
        out.push_str(sql.get(done..from).unwrap_or_default());
        out.push_str(&text);
        done = (to as usize).max(from);
    }
    out.push_str(sql.get(done..).unwrap_or_default());
    out
}

/// Takes something out of a list, with the comma before it if it was the last or stood
/// alone between two.
fn cut(sql: &str, from: u32, to: u32) -> Edit {
    let (start, end) = (from as usize, to as usize);
    let rest = sql.get(end..).unwrap_or_default();
    if !rest.starts_with([',', ')']) {
        return ((from, to), " ".to_owned());
    }
    let before = sql.get(..start).unwrap_or_default();
    let from = if before.ends_with(',') {
        from.saturating_sub(1)
    } else {
        from
    };
    ((from, to), String::new())
}

/// The string that a text in double quotes is.
fn as_string(sql: &str, (from, to): (u32, u32)) -> String {
    let text = sql.get(from as usize..to as usize).unwrap_or_default();
    let inner = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'));
    let inner = inner.unwrap_or_default().replace("\"\"", "\"");
    let after = sql
        .get(to as usize..)
        .is_some_and(|rest| rest.starts_with('\''));
    let space = if after { " " } else { "" };
    format!("'{}'{space}", inner.replace('\'', "''"))
}

/// The names of a text by what they stand for, but not where they are.
fn meanings(notes: &[Note], map: impl Fn(&Meaning) -> Meaning) -> BTreeSet<(usize, Meaning)> {
    let mut place = 0_usize;
    let mut before = None;
    let mut found = BTreeSet::new();
    for note in notes.iter().filter(|note| note.meaning != Meaning::Text) {
        if before
            .replace(note.at)
            .is_some_and(|before| before != note.at)
        {
            place = place.saturating_add(1);
        }
        found.insert((place, map(&note.meaning)));
    }
    found
}

/// An object of the schema with what its names stand for.
struct Known<'a> {
    object: Object<'a>,
    notes: Vec<Note>,
}

impl Known<'_> {
    fn key(&self) -> (&'static str, Box<str>) {
        let (kind, name) = self.object.named();
        (kind, folded(name))
    }

    fn sql(&self) -> &str {
        &self.object.definition().sql
    }

    /// An error about it.
    fn refused(&self, why: &str) -> Error {
        let (kind, name) = self.object.named();
        invalid(format!("{why} the {kind} {name}"))
    }
}

/// Says that a definition is what is wrong, and when.
fn broken(error: Error, when: &str) -> Error {
    let Some(inside) = error.inside.clone().filter(|_| {
        // Over a limit is no fault of the definition.
        !matches!(error.kind, ErrorKind::Limit(_) | ErrorKind::Storage(_))
    }) else {
        return error;
    };
    let error = Error {
        inside: None,
        at: None,
        ..error
    };
    invalid(format!("{inside} {when}: {error}"))
}

fn on_conflict(conflict: Option<Conflict>) -> &'static str {
    match conflict {
        None => "",
        Some(Conflict::Rollback) => " ON CONFLICT ROLLBACK",
        Some(Conflict::Abort) => " ON CONFLICT ABORT",
        Some(Conflict::Fail) => " ON CONFLICT FAIL",
        Some(Conflict::Ignore) => " ON CONFLICT IGNORE",
        Some(Conflict::Replace) => " ON CONFLICT REPLACE",
    }
}

fn violated(kind: ConstraintKind, table: &Table, columns: &[&str], name: Option<&str>) -> Error {
    ErrorKind::Constraint(Constraint {
        kind,
        table: table.name.clone(),
        columns: columns.iter().map(|name| (*name).into()).collect(),
        name: name.map(Into::into),
        undoes: Undoes::Statement,
    })
    .into()
}

fn is_rowid(table: &Table, name: &str) -> bool {
    let names = ["rowid", "oid", "_rowid_"];
    !table.without_rowid() && names.iter().any(|own| same_name(own, name))
}

impl<'a, S: Storage> Maker<'a, S> {
    pub(super) fn alter(&mut self, name: &ObjectName, how: &Alteration) -> Result<Schema> {
        in_main(name)?;
        let schema = self.schema;
        let Some(table) = schema.table(&name.name.text) else {
            return Err(match schema.view(&name.name.text) {
                Some(view) => invalid(format!("view {} may not be altered", view.name)),
                None => no_such("table", &name.name),
            });
        };
        if is_reserved(&table.name) {
            return Err(invalid(format!("table {} may not be altered", table.name)));
        }
        if matches!(table.kind, TableKind::Virtual { .. }) {
            return Err(unsupported("altering tables of a module"));
        }
        match how {
            Alteration::RenameTo(to) => self.rename_table(table, to),
            Alteration::RenameColumn { from, to } => self.rename_column(table, from, to),
            Alteration::AddColumn(column) => self.add_column(table, column),
            Alteration::DropColumn(column) => self.drop_column(table, column),
            Alteration::DropConstraint(name) => self.drop_constraint(table, name),
            Alteration::DropNotNull(column) => self.drop_not_null(table, column),
            Alteration::SetNotNull(column, conflict) => self.set_not_null(table, column, *conflict),
            Alteration::AddCheck {
                name,
                check,
                conflict,
            } => self.add_check(table, name.as_ref(), check, *conflict),
        }
    }

    /// What the names of the whole schema stand for. It must make sense as it is.
    fn known<'s>(&self, schema: &'s Schema, when: &str) -> Result<Vec<Known<'s>>> {
        let mut known = Vec::new();
        for object in Object::all(schema) {
            self.go_on()?;
            let notes = notes(schema, object, self.making.query);
            let notes = notes.map_err(|error| broken(error, when))?;
            known.push(Known { object, notes });
        }
        Ok(known)
    }

    fn go_on(&self) -> Result<()> {
        if self.making.stop.is_some_and(|stop| stop()) {
            return Err(ErrorKind::Interrupted.into());
        }
        Ok(())
    }

    /// Writes new texts into the schema, by the kind and the name in lower case of what
    /// they define, and reads it again.
    fn store(
        &mut self,
        texts: &BTreeMap<(&str, Box<str>), String>,
        renamed: Option<(&str, &str)>,
    ) -> Result<Schema> {
        let mut rows = Vec::new();
        let pages = self.changes.pages();
        let mut cursor = Cursor::on_table(&*self.changes, PageNumber::MIN);
        let mut more = cursor.first()?;
        while more {
            let record = cursor.record()?.unwrap_or_default();
            let mut row = Row::read(&record, pages)?;
            let mut changed = false;
            if row.sql.is_some()
                && let Some(text) = texts.get(&(&*row.kind, folded(&row.name)))
            {
                row.sql = Some(text.as_str().into());
                changed = true;
            }
            if let Some((from, to)) = renamed
                && same_name(&row.table, from)
            {
                const AUTOMATIC: &str = "sqlite_autoindex_";
                let number = AUTOMATIC.len().saturating_add(from.len());
                match (&*row.kind, row.name.get(number..)) {
                    ("table", _) => row.name = to.into(),
                    ("index", Some(number)) if row.sql.is_none() => {
                        row.name = format!("{AUTOMATIC}{to}{number}").into();
                    }
                    _ => {}
                }
                row.table = to.into();
                changed = true;
            }
            if changed && let Some(rowid) = cursor.rowid()? {
                rows.push((rowid, row.write()));
            }
            more = cursor.forward()?;
        }
        for (rowid, record) in rows {
            self.changes.put_row(PageNumber::MIN, rowid, &record)?;
        }
        self.changes.schema_changed()?;
        Schema::read(
            &*self.changes,
            4,
            self.making.schema,
            self.making.statements,
        )
    }

    /// Checks a new text for a table, for errors that say what is wrong with it, and
    /// stores it.
    fn redefine(&mut self, table: &Table, text: String) -> Result<Schema> {
        let definition = define(&text, self.making.statements)?;
        if let Statement::CreateTable(create) = &definition.parsed.statement {
            Table::define(create, &definition, self.rules())?;
        }
        let texts = BTreeMap::from([(("table", folded(&table.name)), text)]);
        let schema = self.store(&texts, None)?;
        own_expressions(&schema, altered(&schema, &table.name)?, self.making.query)
            .map_err(unwritten)?;
        Ok(schema)
    }

    /// Refuses strings in double quotes in what is new to a table, as a `CREATE TABLE`
    /// does.
    fn no_strings(&self, schema: &Schema, table: &str, (from, to): (usize, usize)) -> Result<()> {
        let table = altered(schema, table)?;
        let is_new = |note: &&Note| {
            let at = note.at.0 as usize;
            note.meaning == Meaning::Text && from <= at && at < to
        };
        let notes = notes(schema, Object::Table(table), self.making.query)?;
        let Some(note) = notes.iter().find(is_new) else {
            return Ok(());
        };
        let text = as_string(&table.definition.sql, note.at);
        let name = text.trim().trim_matches('\'').replace("''", "'");
        Err(ErrorKind::NoSuch {
            what: "column",
            name,
        }
        .into())
    }

    /// Whether a query that nobody wrote finds a row.
    fn finds(&mut self, schema: &Schema, sql: &str) -> Result<bool> {
        let program = self.program_of(schema, sql)?;
        let mut rows = program
            .write(self.changes, &[], self.making.run, self.making.stop)
            .within(self.making.session);
        Ok(rows.next()?.is_some())
    }

    fn rename_table(&mut self, table: &Table, to: &Name) -> Result<Schema> {
        let schema = self.schema;
        let (own, new) = (folded(&table.name), folded(&to.text));
        if is_reserved(&new) {
            let why = format!("object name reserved for internal use: {}", to.text);
            return Err(invalid(why));
        }
        if schema.table(&new).is_some()
            || schema.view(&new).is_some()
            || schema.index(&new).is_some()
        {
            let why = "there is already another table or index with this name";
            return Err(invalid(format!("{why}: {}", to.text)));
        }
        let before = self.known(schema, "does not work as it is")?;
        let mut texts = BTreeMap::new();
        for known in &before {
            let is_own =
                |note: &&Note| matches!(&note.meaning, Meaning::Table(name) if *name == own);
            let edits = known.notes.iter().filter(is_own);
            let edits: Vec<_> = edits.map(|note| (note.at, quoted(&to.text))).collect();
            if !edits.is_empty() {
                texts.insert(known.key(), edited(known.sql(), edits));
            }
        }
        if schema.table("sqlite_sequence").is_some() {
            let sql = "UPDATE sqlite_sequence SET name = ?2 WHERE name = ?1";
            let names = [text_value(&table.name), text_value(&to.text)];
            self.run_text(schema, sql, &names)?;
        }
        let schema = self.store(&texts, Some((&table.name, &to.text)))?;
        let moved = |name: &str| Box::<str>::from(if *name == *own { &*new } else { name });
        self.unchanged(&before, &schema, |meaning| match meaning {
            Meaning::Table(name) => Meaning::Table(moved(name)),
            Meaning::Column(name, place) => Meaning::Column(moved(name), *place),
            Meaning::Rowid(name) => Meaning::Rowid(moved(name)),
            Meaning::Joined(name, place) => Meaning::Joined(moved(name), *place),
            Meaning::Key(name, column) => Meaning::Key(moved(name), column.clone()),
            Meaning::Text => Meaning::Text,
            Meaning::Nothing => Meaning::Nothing,
        })?;
        Ok(schema)
    }

    /// Checks that all names stand for what they did, as `map` says.
    fn unchanged(
        &self,
        before: &[Known<'_>],
        schema: &Schema,
        map: impl Fn(&Meaning) -> Meaning,
    ) -> Result<()> {
        let after = self.known(schema, "would not work after this")?;
        for (before, after) in before.iter().zip(&after) {
            let mut old = meanings(&before.notes, &map);
            let mut new = meanings(&after.notes, Meaning::clone);
            // What stood for nothing may come to stand for something.
            let nothing: BTreeSet<usize> = old
                .iter()
                .filter(|(_, meaning)| *meaning == Meaning::Nothing)
                .map(|(place, _)| *place)
                .collect();
            for meanings in [&mut old, &mut new] {
                meanings.retain(|(place, _)| !nothing.contains(place));
            }
            if old != new {
                return Err(before.refused("this would change what a name stands for in"));
            }
        }
        if before.len() != after.len() {
            return Err(ErrorKind::Internal("another schema".into()).into());
        }
        Ok(())
    }

    /// The place of a column that is to be renamed or dropped.
    fn column(&self, table: &Table, name: &Name, verb: &str) -> Result<usize> {
        let place = table.column(&name.text);
        let place = place.ok_or_else(|| no_such("column", name))?;
        if is_rowid(table, &name.text) {
            let why = format!("cannot {verb} rowid alias: {}", name.text);
            return Err(invalid(why));
        }
        Ok(place)
    }

    fn rename_column(&mut self, table: &Table, from: &Name, to: &Name) -> Result<Schema> {
        let place = self.column(table, from, "rename")?;
        if is_rowid(table, &to.text) {
            let why = format!("cannot rename to rowid alias: {}", to.text);
            return Err(invalid(why));
        }
        if table.column(&to.text).is_some_and(|other| other != place) {
            return Err(invalid(format!("duplicate column name: {}", to.text)));
        }
        let own = folded(&table.name);
        let (old, new) = (folded(&from.text), folded(&to.text));
        let before = self.known(self.schema, "does not work as it is")?;
        let mut texts = BTreeMap::new();
        for known in &before {
            let mut edits = Vec::new();
            for note in &known.notes {
                let text = match &note.meaning {
                    Meaning::Column(name, at) if *name == own && *at == place => {
                        renaming(known.sql(), note.at, to)
                    }
                    Meaning::Key(name, column) if *name == own && *column == old => {
                        renaming(known.sql(), note.at, to)
                    }
                    Meaning::Joined(name, at) if *name == own && *at == place => {
                        let why = format!("cannot rename {}, as tables are joined by it", old);
                        return Err(known.refused(&format!("{why} (USING or NATURAL) in")));
                    }
                    // Or it could be taken for the new name.
                    Meaning::Text => as_string(known.sql(), note.at),
                    _ => continue,
                };
                edits.push((note.at, text));
            }
            if !edits.is_empty() {
                texts.insert(known.key(), edited(known.sql(), edits));
            }
        }
        let schema = self.store(&texts, None)?;
        self.unchanged(&before, &schema, |meaning| match meaning {
            Meaning::Key(name, column) if *name == own && *column == old => {
                Meaning::Key(name.clone(), new.clone())
            }
            other => other.clone(),
        })?;
        Ok(schema)
    }

    fn drop_column(&mut self, table: &Table, column: &Name) -> Result<Schema> {
        let place = self.column(table, column, "drop")?;
        let refused = |what: &str| invalid(format!("cannot drop {what}: {}", column.text));
        if table.primary_key().contains(&place) {
            return Err(refused("PRIMARY KEY column"));
        }
        let is_unique = |index: &crate::table::Index| {
            index.definition.is_none()
                && index.origin == Origin::Unique
                && index
                    .parts
                    .iter()
                    .take(index.key)
                    .any(|part| part.value == Indexed::Column(place))
        };
        if table.indexes.iter().any(is_unique) {
            return Err(refused("UNIQUE column"));
        }
        let body = body(table)?;
        let written = body.columns.get(place);
        let written = written.ok_or_else(|| ErrorKind::Internal("a column".into()))?;
        let range = match body.columns.get(place.saturating_add(1)) {
            Some(next) => (written.at.start, next.at.start),
            None => match place
                .checked_sub(1)
                .and_then(|place| body.columns.get(place))
            {
                Some(before) => (before.next, written.next),
                None => return Err(refused("a column that is the only one")),
            },
        };
        let own = folded(&table.name);
        let mut before = self.known(self.schema, "does not work as it is")?;
        let mut texts = BTreeMap::new();
        for known in &mut before {
            let is_table = matches!(known.object, Object::Table(of) if folded(&of.name) == own);
            if is_table {
                known
                    .notes
                    .retain(|note| note.at.0 < range.0 || note.at.0 >= range.1);
            }
            let mut edits = Vec::new();
            for note in &known.notes {
                match &note.meaning {
                    Meaning::Column(name, at) | Meaning::Joined(name, at)
                        if *name == own && *at == place =>
                    {
                        let why = format!("cannot drop column {}, as it is used in", column.text);
                        return Err(known.refused(&why));
                    }
                    Meaning::Text => edits.push((note.at, as_string(known.sql(), note.at))),
                    _ => {}
                }
            }
            if is_table {
                edits.push((range, String::new()));
            }
            if !edits.is_empty() {
                texts.insert(known.key(), edited(known.sql(), edits));
            }
        }
        // For errors that say what is wrong with it.
        if let Some(text) = texts.get(&("table", own.clone())) {
            let definition = define(text, self.making.statements)?;
            if let Statement::CreateTable(create) = &definition.parsed.statement {
                Table::define(create, &definition, self.rules())?;
            }
        }
        let schema = self.store(&texts, None)?;
        let moved = |name: &str, at: usize| {
            if *name == *own && at > place {
                at.saturating_sub(1)
            } else {
                at
            }
        };
        self.unchanged(&before, &schema, |meaning| match meaning {
            Meaning::Column(name, at) => Meaning::Column(name.clone(), moved(name, *at)),
            Meaning::Joined(name, at) => Meaning::Joined(name.clone(), moved(name, *at)),
            other => other.clone(),
        })?;
        self.drop_values(table, place)?;
        Ok(schema)
    }

    /// Takes the values of a column out of all rows. Those that a row does not have, as
    /// it is older than the column, stay left out.
    fn drop_values(&mut self, table: &Table, column: usize) -> Result<()> {
        let is_virtual = |column: &crate::table::Column| {
            column.generated.as_ref().is_some_and(|how| !how.stored)
        };
        let own = table.columns.get(column);
        if own.is_none_or(is_virtual) {
            return Ok(());
        }
        let root = table
            .root
            .ok_or_else(|| ErrorKind::Internal("no root".into()))?;
        let key = table
            .indexes
            .iter()
            .find(|index| table.without_rowid() && index.origin == Origin::PrimaryKey);
        let place = match key {
            Some(key) => {
                let mut parts = key.parts.iter();
                parts.position(|part| part.value == Indexed::Column(column))
            }
            None => {
                let before = table.columns.iter().take(column);
                Some(before.filter(|column| !is_virtual(column)).count())
            }
        };
        let place = place.ok_or_else(|| ErrorKind::Internal("a column of no row".into()))?;
        // A row holds at least one value. If it had no other, it gets that of the next
        // column, which it had all the same.
        let next = table
            .columns
            .iter()
            .enumerate()
            .skip(column.saturating_add(1));
        let next = next
            .filter(|(_, column)| !is_virtual(column))
            .map(|(next, _)| default(table, next))
            .next();
        let next = next.transpose()?.unwrap_or_default();
        let without = |record: &[u8]| -> Result<Vec<u8>> {
            let record = Record::parse(record)?;
            let mut values = record
                .values()
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if place < values.len() {
                values.remove(place);
            }
            if values.is_empty() {
                values.push(next.borrowed());
            }
            Ok(write_record(&values))
        };
        let mut left = self.making.run.steps;
        let mut last: Option<(i64, Vec<u8>)> = None;
        loop {
            self.go_on()?;
            let mut rows = Vec::new();
            let mut bytes = 0_usize;
            {
                let mut cursor = match key {
                    Some(_) => Cursor::on_index(&*self.changes, root),
                    None => Cursor::on_table(&*self.changes, root),
                };
                let mut more = match (&last, key) {
                    (None, _) => cursor.first()?,
                    (Some((_, record)), Some(key)) => cursor.seek_after(&key_of(record, key)?)?,
                    (Some((rowid, _)), None) => {
                        // It is there, as it was just written.
                        cursor.seek_row(*rowid)?;
                        cursor.forward()?
                    }
                };
                while more && rows.len() < ROWS && bytes < BYTES {
                    let record = cursor.record()?.unwrap_or_default();
                    let record = without(&record)?;
                    bytes = bytes.saturating_add(record.len());
                    rows.push((cursor.rowid()?.unwrap_or_default(), record));
                    more = cursor.forward()?;
                }
            }
            if let Some(left) = &mut left {
                let done = u64::try_from(rows.len()).unwrap_or(u64::MAX);
                *left = left
                    .checked_sub(done)
                    .ok_or(ErrorKind::Limit("instructions run"))?;
            }
            for (rowid, record) in &rows {
                match key {
                    Some(key) => {
                        let parts = key_of(record, key)?;
                        self.changes.put_entry(root, &parts, record)?;
                    }
                    None => {
                        self.changes.put_row(root, *rowid, record)?;
                    }
                }
            }
            last = rows.pop();
            if last.is_none() {
                return Ok(());
            }
        }
    }

    fn add_column(&mut self, table: &Table, column: &WrittenColumn) -> Result<Schema> {
        let name = &column.name;
        if is_rowid(table, &name.text) {
            return Err(invalid(format!("cannot add rowid alias: {}", name.text)));
        }
        let mut checks = Vec::new();
        let mut given = None;
        let (mut refers, mut not_null, mut generated) = (false, false, false);
        for constraint in &column.constraints {
            match &constraint.rule {
                ColumnConstraint::PrimaryKey { .. } => {
                    return Err(invalid("cannot add a PRIMARY KEY column"));
                }
                ColumnConstraint::Unique(_) => {
                    return Err(invalid("cannot add a UNIQUE column"));
                }
                ColumnConstraint::Generated { .. } => generated = true,
                ColumnConstraint::Check(check) => checks.push(check),
                ColumnConstraint::Default(value) => given = Some(value),
                ColumnConstraint::References(_) => refers = true,
                ColumnConstraint::NotNull(_) => not_null = true,
                _ => {}
            }
        }
        let last = body(table)?.columns.last().map(|last| last.next);
        let at = last.ok_or_else(|| ErrorKind::Internal("no columns".into()))?;
        let new = self
            .sql
            .get(column.at.start as usize..column.at.end as usize);
        let new = new.unwrap_or_default();
        let text = edited(&table.definition.sql, vec![((at, at), format!(", {new}"))]);
        let has_rows = self.finds(
            self.schema,
            &format!("SELECT 1 FROM {}", quoted(&table.name)),
        )?;
        let schema = self.redefine(table, text)?;
        let from = (at as usize).saturating_add(2);
        self.no_strings(&schema, &table.name, (from, from.saturating_add(new.len())))?;
        if !has_rows {
            return Ok(schema);
        }
        let new = altered(&schema, &table.name)?.columns.last();
        let new = new.ok_or_else(|| ErrorKind::Internal("no columns".into()))?;
        let (own, column) = (quoted(&table.name), quoted(&name.text));
        if new.generated.as_ref().is_some_and(|how| how.stored) {
            return Err(invalid(
                "cannot add a STORED generated column to a table with rows",
            ));
        }
        // The rows that there are get the default when they are read.
        let value = match given {
            None => OwnedValue::Null,
            Some(value) => written(&self.parsed.tree, value.expr).ok_or_else(|| {
                invalid("cannot add a column to a table with rows if its default is calculated")
            })?,
        };
        let is_null = matches!(value, OwnedValue::Null);
        if refers && !is_null && self.making.query.foreign_keys != ForeignKeys::Off {
            return Err(invalid(
                "cannot add a REFERENCES column to a table with rows if its default is not NULL",
            ));
        }
        if generated {
            let sql = format!("SELECT 1 FROM {own} WHERE {column} IS NULL LIMIT 1");
            if not_null && self.finds(&schema, &sql)? {
                let names = [&*new.name];
                return Err(violated(ConstraintKind::NotNull, table, &names, None));
            }
            let sql = format!("SELECT 1 FROM {own} WHERE {column} IS NOT NULL LIMIT 1");
            let checked = self.making.query.foreign_keys != ForeignKeys::Off;
            if refers && checked && self.finds(&schema, &sql)? {
                return Err(invalid(
                    "cannot add a generated REFERENCES column to a table with rows in which it \
                     is not NULL",
                ));
            }
        } else if not_null && is_null {
            return Err(invalid(
                "cannot add a NOT NULL column to a table with rows if its default is NULL",
            ));
        }
        for check in checks {
            let check = self.text_of(check);
            let sql = format!("SELECT 1 FROM {own} WHERE ({check}) IS FALSE LIMIT 1");
            if self.finds(&schema, &sql)? {
                return Err(invalid(format!(
                    "the rows of {} do not meet the CHECK of the new column: {check}",
                    table.name
                )));
            }
        }
        let kind = match &*new.type_name {
            "INT" | "INTEGER" => "integer",
            "REAL" => "real",
            "TEXT" => "text",
            "BLOB" => "blob",
            _ => "",
        };
        if table.strict() && !kind.is_empty() && (generated || !is_null) {
            let sql = format!(
                "SELECT 1 FROM {own} WHERE typeof({column}) NOT IN ('{kind}', 'null') LIMIT 1"
            );
            if self.finds(&schema, &sql)? {
                let what = if generated { "a value" } else { "the default" };
                return Err(invalid(format!("{what} of {} is no {kind}", name.text)));
            }
        }
        Ok(schema)
    }

    fn text_of(&self, text: &Text) -> &'a str {
        let text = self.sql.get(text.at.start as usize..text.at.end as usize);
        text.unwrap_or_default()
    }

    fn drop_not_null(&mut self, table: &Table, column: &Name) -> Result<Schema> {
        let place = table.column(&column.text);
        let place = place.ok_or_else(|| no_such("column", column))?;
        let edits = not_nulls(table, place)?;
        if !edits.is_empty() {
            keeps_key(table, place)?;
        }
        self.redefine(table, edited(&table.definition.sql, edits))
    }

    fn set_not_null(
        &mut self,
        table: &Table,
        column: &Name,
        conflict: Option<Conflict>,
    ) -> Result<Schema> {
        let place = table.column(&column.text);
        let place = place.ok_or_else(|| no_such("column", column))?;
        let name = table.columns.get(place).map(|column| &*column.name);
        let name = name.unwrap_or_default();
        let (from, own) = (quoted(&table.name), quoted(name));
        let sql = format!("SELECT 1 FROM {from} WHERE {own} IS NULL LIMIT 1");
        if self.finds(self.schema, &sql)? {
            return Err(violated(ConstraintKind::NotNull, table, &[name], None));
        }
        let mut edits = not_nulls(table, place)?;
        let next = body(table)?.columns.get(place).map(|column| column.next);
        let next = next.ok_or_else(|| ErrorKind::Internal("a column".into()))?;
        edits.push(((next, next), format!(" NOT NULL{}", on_conflict(conflict))));
        self.redefine(table, edited(&table.definition.sql, edits))
    }

    fn add_check(
        &mut self,
        table: &Table,
        name: Option<&Name>,
        check: &Text,
        conflict: Option<Conflict>,
    ) -> Result<Schema> {
        let body = body(table)?;
        if let Some(name) = name {
            let named =
                |own: Option<&Name>| own.is_some_and(|own| same_name(&own.text, &name.text));
            let columns = body.columns.iter().flat_map(|column| &column.constraints);
            if columns.into_iter().any(|own| named(own.name.as_ref()))
                || body.constraints.iter().any(|own| named(own.name.as_ref()))
            {
                return Err(invalid(format!("constraint {} already exists", name.text)));
            }
        }
        let text = self.text_of(check);
        let constraint = match name {
            Some(name) => format!("CONSTRAINT {} ", quoted(&name.text)),
            None => String::new(),
        };
        let new = format!(", {constraint}CHECK({text}){}", on_conflict(conflict));
        let from = body.close as usize;
        let to = from.saturating_add(new.len());
        let edit = ((body.close, body.close), new);
        let schema = self.redefine(table, edited(&table.definition.sql, vec![edit]))?;
        self.no_strings(&schema, &table.name, (from, to))?;
        let own = quoted(&table.name);
        let sql = format!("SELECT 1 FROM {own} WHERE ({text}) IS FALSE LIMIT 1");
        if self.finds(&schema, &sql)? {
            let name = name.map_or(text, |name| &name.text);
            return Err(violated(ConstraintKind::Check, table, &[], Some(name)));
        }
        Ok(schema)
    }

    fn drop_constraint(&mut self, table: &Table, name: &Name) -> Result<Schema> {
        let sql = &table.definition.sql;
        let body = body(table)?;
        let named = |own: &Option<Name>| {
            let own = own.as_ref().filter(|own| same_name(&own.text, &name.text));
            own.map(|own| own.at.end)
        };
        let fixed = || invalid(format!("constraint may not be dropped: {}", name.text));
        for (place, column) in body.columns.iter().enumerate() {
            for (at, constraint) in column.constraints.iter().enumerate() {
                let Some(end) = named(&constraint.name) else {
                    continue;
                };
                let (from, mut to) = (constraint.at.start, constraint.at.end);
                match &constraint.rule {
                    ColumnConstraint::PrimaryKey { .. }
                    | ColumnConstraint::Unique(_)
                    | ColumnConstraint::Null(_)
                    | ColumnConstraint::Deferrable(_) => return Err(fixed()),
                    // Those are no constraints, and only lose the name.
                    ColumnConstraint::Default(_)
                    | ColumnConstraint::Collate(_)
                    | ColumnConstraint::Generated { .. } => {
                        let edits = vec![((from, end), String::new())];
                        return self.redefine(table, edited(sql, edits));
                    }
                    ColumnConstraint::NotNull(_) => keeps_key(table, place)?,
                    ColumnConstraint::References(_) => {
                        let rest = column.constraints.iter().skip(at.saturating_add(1));
                        let belongs = |own: &&Written<ColumnConstraint>| {
                            own.name.is_none()
                                && matches!(own.rule, ColumnConstraint::Deferrable(_))
                        };
                        if let Some(last) = rest.take_while(belongs).last() {
                            to = last.at.end;
                        }
                    }
                    ColumnConstraint::Nothing | ColumnConstraint::Check(_) => {}
                }
                return self.redefine(table, edited(sql, vec![cut(sql, from, to)]));
            }
        }
        for constraint in body.constraints {
            if named(&constraint.name).is_none() {
                continue;
            }
            if matches!(
                constraint.rule,
                TableConstraint::PrimaryKey { .. } | TableConstraint::Unique { .. }
            ) {
                return Err(fixed());
            }
            let edit = cut(sql, constraint.at.start, constraint.at.end);
            return self.redefine(table, edited(sql, vec![edit]));
        }
        Err(no_such("constraint", name))
    }
}

/// The table that was altered, as it is now.
fn altered<'s>(schema: &'s Schema, name: &str) -> Result<&'s std::sync::Arc<Table>> {
    let table = schema.table(name);
    table.ok_or_else(|| ErrorKind::Internal("the altered table".into()).into())
}

/// A new name for a column where the old one stands. In quotes if either was.
fn renaming(sql: &str, (from, to): (u32, u32), name: &Name) -> String {
    let old = sql
        .get(from as usize..)
        .and_then(|text| text.chars().next());
    let in_quotes = old.is_some_and(|first| matches!(first, '"' | '\'' | '`' | '['));
    if !in_quotes && name.quote == Quote::None {
        return name.text.to_string();
    }
    let after = sql
        .get(to as usize..)
        .is_some_and(|rest| rest.starts_with('"'));
    let space = if after { " " } else { "" };
    format!("{}{space}", quoted(&name.text))
}

/// Takes away each `NOT NULL` of a column.
fn not_nulls(table: &Table, place: usize) -> Result<Vec<Edit>> {
    let column = body(table)?.columns.get(place);
    let constraints = column.map_or(&[][..], |column| &column.constraints);
    let own = constraints
        .iter()
        .filter(|constraint| matches!(constraint.rule, ColumnConstraint::NotNull(_)));
    let sql = &table.definition.sql;
    Ok(own.map(|own| cut(sql, own.at.start, own.at.end)).collect())
}

/// Refuses to let a column of the primary key be `NULL` (D21).
fn keeps_key(table: &Table, place: usize) -> Result<()> {
    if table.rowid_column != Some(place) && table.primary_key().contains(&place) {
        let name = table.columns.get(place).map(|column| &*column.name);
        return Err(invalid(format!(
            "column {} is in the primary key, which cannot be NULL",
            name.unwrap_or_default()
        )));
    }
    Ok(())
}

/// The key of an entry of a `WITHOUT ROWID` table.
fn key_of<'r>(record: &'r [u8], key: &crate::table::Index) -> Result<Vec<KeyPart<'r>>> {
    let mut parts = Vec::with_capacity(key.key);
    let record = Record::parse(record)?;
    for (value, part) in record.values().zip(key.parts.iter().take(key.key)) {
        parts.push(KeyPart {
            value: value?,
            collation: part
                .collation
                .as_deref()
                .and_then(collation)
                .unwrap_or_default(),
            descending: part.descending,
        });
    }
    Ok(parts)
}
