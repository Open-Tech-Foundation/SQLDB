use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use otf_sqldb_format::{PageNumber, Record, Value, write_record};
use otf_sqldb_storage::{Cursor, Source};
use otf_sqldb_syntax::{CreateTrigger, CreateView, Options, Statement, parse};

use crate::error::{Error, ErrorKind, Result, invalid};
use crate::table::{Definition, Index, Origin, Rules, Table, TableKind, folded};

/// The table of the schema itself, as SQLite declares it.
const SCHEMA: &str =
    "CREATE TABLE sqlite_schema(type text,name text,tbl_name text,rootpage int,sql text)";

/// The tables, indexes, views and triggers of a database.
#[derive(Debug, Clone, PartialEq)]
pub struct Schema {
    tables: Vec<Arc<Table>>,
    views: Vec<Arc<View>>,
    /// By their names in lower case, which other objects may have too.
    triggers: BTreeMap<Box<str>, Arc<Trigger>>,
    /// Those of each table or view, in the order they were made. All in lower case.
    owned: BTreeMap<Box<str>, Vec<Box<str>>>,
    /// The foreign keys that refer to a table, by its name in lower case: the table
    /// of each, and its place there.
    referring: BTreeMap<Box<str>, Vec<(usize, usize)>>,
    /// Names in lower case. Tables, views and indexes share theirs.
    names: BTreeMap<Box<str>, Named>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Named {
    Table(usize),
    View(usize),
    /// The table, and the place among its indexes.
    Index(usize, usize),
}

/// A view. Its query is resolved where the view is used.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// Its name, as written.
    pub name: Box<str>,
    /// The statement that made it.
    pub create: CreateView,
    /// The same with its text.
    pub definition: Arc<Definition>,
}

/// A trigger. Its statements are resolved with those that set it off.
#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    /// Its name, as written.
    pub name: Box<str>,
    /// The statement that made it.
    pub create: CreateTrigger,
    /// The same with its text.
    pub definition: Arc<Definition>,
}

/// A row of the schema's table.
pub(crate) struct Row {
    pub kind: Box<str>,
    pub name: Box<str>,
    pub table: Box<str>,
    pub root: Option<PageNumber>,
    pub sql: Option<Box<str>>,
}

impl Row {
    /// Its record.
    pub fn write(&self) -> Vec<u8> {
        let root = self.root.map_or(0, PageNumber::get);
        write_record(&[
            Value::Text(self.kind.as_bytes()),
            Value::Text(self.name.as_bytes()),
            Value::Text(self.table.as_bytes()),
            Value::Integer(root.into()),
            self.sql
                .as_deref()
                .map_or(Value::Null, |sql| Value::Text(sql.as_bytes())),
        ])
    }

    pub fn read(record: &[u8], pages: u32) -> Result<Self> {
        let mut values = Record::parse(record)?.values();
        let mut texts = [const { None }; 5];
        let mut number = None;
        for text in &mut texts {
            match values.next().transpose()? {
                Some(Value::Text(bytes)) => {
                    let known = std::str::from_utf8(bytes)
                        .map_err(|_| damaged("an entry", "a text that is not UTF-8"))?;
                    *text = Some(Box::<str>::from(known));
                }
                Some(Value::Integer(value)) => number = Some(value),
                _ => {}
            }
        }
        let [kind, name, table, _, sql] = texts;
        let name = name.ok_or_else(|| damaged("an entry", "it has no name"))?;
        // SQLite calls the root page of what has none 0 or `NULL`.
        let root = match number.map(u32::try_from) {
            None | Some(Ok(0)) => None,
            Some(Ok(number)) if number <= pages => PageNumber::new(number),
            Some(_) => return Err(damaged(&name, "a root page outside the file")),
        };
        Ok(Self {
            kind: kind.unwrap_or_default(),
            table: table.unwrap_or_default(),
            name,
            root,
            sql,
        })
    }

    fn damaged(&self, why: &str) -> Error {
        damaged(&self.name, why)
    }

    /// The page its tree starts at. Page 1 is that of the schema.
    fn stored(&self) -> Result<PageNumber> {
        self.root
            .filter(|root| root.get() > 1)
            .ok_or_else(|| self.damaged("it has no root page"))
    }

    fn not_stored(&self) -> Result<()> {
        match self.root {
            None => Ok(()),
            Some(_) => Err(self.damaged("a root page for what is not stored")),
        }
    }

    /// Checks what the row says against its SQL.
    fn describes(&self, kind: &str, name: &str, table: &str) -> Result<()> {
        let same = [
            (&*self.kind, kind),
            (&self.name, name),
            (&self.table, table),
        ]
        .iter()
        .all(|(row, sql)| row.eq_ignore_ascii_case(sql));
        if same {
            Ok(())
        } else {
            Err(self.damaged("its name or type differs from its SQL"))
        }
    }
}

fn damaged(object: &str, why: impl Into<String>) -> Error {
    ErrorKind::Schema {
        object: object.to_owned(),
        why: why.into(),
    }
    .into()
}

pub(crate) fn define(sql: &str, limits: &Options) -> Result<Arc<Definition>> {
    let options = Options {
        schema: true,
        ..*limits
    };
    let parsed = parse(sql, 0, &options)?.ok_or_else(|| invalid("no statement"))?;
    if parsed.explain.is_some() || parsed.next < sql.len() {
        return Err(invalid("more than one statement"));
    }
    Ok(Arc::new(Definition {
        sql: sql.into(),
        parsed,
    }))
}

/// The most of a schema that is read.
#[derive(Debug, Clone, Copy)]
#[allow(missing_docs)]
pub struct Limits {
    /// Tables, indexes, views and triggers together.
    pub objects: usize,
    pub columns: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            objects: 100_000,
            columns: 2000,
        }
    }
}

impl Schema {
    /// That of a database without tables. It has the table of the schema itself.
    ///
    /// # Errors
    ///
    /// None: the statement it is made from is fixed.
    pub fn empty() -> Result<Self> {
        let mut schema = Self {
            tables: Vec::new(),
            views: Vec::new(),
            triggers: BTreeMap::new(),
            owned: BTreeMap::new(),
            referring: BTreeMap::new(),
            names: BTreeMap::new(),
        };
        let rules = Rules {
            columns: Limits::default().columns,
            descending: true,
        };
        let definition = define(SCHEMA, &Options::default())?;
        if let Statement::CreateTable(create) = &definition.parsed.statement {
            let mut table = Table::define(create, &definition, rules)?;
            table.root = Some(PageNumber::MIN);
            schema.add_table(table)?;
        }
        Ok(schema)
    }

    /// Reads that of a database whose header has this schema format.
    ///
    /// Expressions in it are not resolved: one that names a column that does not
    /// exist is an error when it is used.
    ///
    /// # Errors
    ///
    /// When it cannot be read, an entry is damaged, or it is over a limit.
    pub fn read<S: Source>(
        source: &S,
        format: u32,
        limits: Limits,
        statements: &Options,
    ) -> Result<Self> {
        let mut schema = Self::empty()?;
        let mut rows = Vec::new();
        let mut cursor = Cursor::on_table(source, PageNumber::MIN);
        let mut more = cursor.first()?;
        while more {
            if rows.len() >= limits.objects {
                return Err(ErrorKind::Limit("objects in the schema").into());
            }
            let record = cursor.record()?;
            rows.push(Row::read(&record.unwrap_or_default(), source.pages())?);
            more = cursor.forward()?;
        }
        schema.add(&rows, format, limits, statements)?;
        Ok(schema)
    }

    /// Adds what these rows define.
    fn add(
        &mut self,
        rows: &[Row],
        format: u32,
        limits: Limits,
        statements: &Options,
    ) -> Result<()> {
        let schema = self;
        let known = schema.tables.len();
        let rules = Rules {
            columns: limits.columns,
            descending: format >= 4,
        };
        let mut later = Vec::new();
        for row in rows {
            let Some(sql) = row.sql.as_deref().filter(|sql| !sql.is_empty()) else {
                later.push((row, None));
                continue;
            };
            let wrong = |error: Error| match error.kind {
                // Over a limit is no damage.
                ErrorKind::Limit(_) | ErrorKind::Syntax(otf_sqldb_syntax::ErrorKind::Limit(_)) => {
                    error
                }
                _ => row.damaged(&error.to_string()),
            };
            let definition = define(sql, statements).map_err(wrong)?;
            match &definition.parsed.statement {
                Statement::CreateTable(create) => {
                    let name = &create.name.name.text;
                    row.describes("table", name, name)?;
                    let mut table = Table::define(create, &definition, rules).map_err(wrong)?;
                    table.root = Some(row.stored()?);
                    schema.add_table(table)?;
                }
                Statement::CreateVirtualTable(create) => {
                    let name = &create.name.name.text;
                    row.describes("table", name, name)?;
                    row.not_stored()?;
                    schema.add_table(Table {
                        name: name.clone(),
                        kind: TableKind::Virtual {
                            module: create.module.text.clone(),
                            arguments: create.arguments.clone(),
                        },
                        root: None,
                        columns: Vec::new(),
                        rowid_column: None,
                        rowid_conflict: None,
                        autoincrement: false,
                        indexes: Vec::new(),
                        checks: Vec::new(),
                        foreign_keys: Vec::new(),
                        definition: Arc::clone(&definition),
                        places: BTreeMap::new(),
                    })?;
                }
                Statement::CreateView(create) => {
                    let name = &create.name.name.text;
                    row.describes("view", name, name)?;
                    row.not_stored()?;
                    schema.name(name, Named::View(schema.views.len()))?;
                    schema.views.push(Arc::new(View {
                        name: name.clone(),
                        create: create.clone(),
                        definition: Arc::clone(&definition),
                    }));
                }
                _ => later.push((row, Some(definition))),
            }
        }
        for (row, definition) in later {
            schema.add_to_table(row, definition, rules)?;
        }
        schema.check_roots(known)
    }

    /// This schema with more in it, whose rows were just written.
    pub(crate) fn with(&self, rows: &[Row], limits: Limits, statements: &Options) -> Result<Self> {
        let count = |table: &Arc<Table>| table.indexes.len().saturating_add(1);
        // The schema's own table is no row of it.
        let own: usize = self.tables.iter().skip(1).map(count).sum();
        let own = [self.views.len(), self.triggers.len(), rows.len()]
            .iter()
            .fold(own, |sum, more| sum.saturating_add(*more));
        if own > limits.objects {
            return Err(ErrorKind::Limit("objects in the schema").into());
        }
        let mut schema = self.clone();
        schema.add(rows, 4, limits, statements)?;
        Ok(schema)
    }

    /// What needs its table first: indexes and triggers.
    fn add_to_table(
        &mut self,
        row: &Row,
        definition: Option<Arc<Definition>>,
        rules: Rules,
    ) -> Result<()> {
        let Some(definition) = definition else {
            // The index of a constraint, which its table has already defined.
            let index = match self.names.get(&*folded(&row.name)) {
                Some(Named::Index(table, place)) => self
                    .tables
                    .get_mut(*table)
                    .and_then(|table| Arc::make_mut(table).indexes.get_mut(*place)),
                _ => None,
            };
            let Some(index) = index.filter(|index| index.definition.is_none()) else {
                return Err(row.damaged("no table has such an index"));
            };
            if index.root.is_some() {
                return Err(row.damaged("it is there twice"));
            }
            index.root = Some(row.stored()?);
            return Ok(());
        };
        match &definition.parsed.statement {
            Statement::CreateIndex(create) => {
                let name = &create.name.name.text;
                row.describes("index", name, &create.table.text)?;
                let Some(Named::Table(place)) =
                    self.names.get(&*folded(&create.table.text)).copied()
                else {
                    return Err(row.damaged("its table does not exist"));
                };
                let Some(table) = self.tables.get(place).map(Arc::clone) else {
                    return Err(row.damaged("its table does not exist"));
                };
                self.name(name, Named::Index(place, table.indexes.len()))?;
                let mut index = Index::define(create, &table, &definition, rules)
                    .map_err(|error| row.damaged(&error.to_string()))?;
                index.root = Some(row.stored()?);
                drop(table);
                if let Some(table) = self.tables.get_mut(place) {
                    Arc::make_mut(table).indexes.push(index);
                }
            }
            Statement::CreateTrigger(create) => {
                let name = &create.name.name.text;
                row.describes("trigger", name, &create.table.name.text)?;
                row.not_stored()?;
                if !matches!(
                    self.names.get(&*folded(&create.table.name.text)),
                    Some(Named::Table(_) | Named::View(_))
                ) {
                    return Err(row.damaged("its table does not exist"));
                }
                let trigger = Arc::new(Trigger {
                    name: name.clone(),
                    create: create.clone(),
                    definition: Arc::clone(&definition),
                });
                if self.triggers.insert(folded(name), trigger).is_some() {
                    return Err(row.damaged("it is there twice"));
                }
                let owned = self.owned.entry(folded(&create.table.name.text));
                owned.or_default().push(folded(name));
            }
            _ => return Err(row.damaged("its SQL is no CREATE statement")),
        }
        Ok(())
    }

    fn name(&mut self, name: &str, what: Named) -> Result<()> {
        match self.names.insert(folded(name), what) {
            None => Ok(()),
            Some(_) => Err(damaged(name, "it is there twice")),
        }
    }

    fn add_table(&mut self, table: Table) -> Result<()> {
        let place = self.tables.len();
        self.name(&table.name, Named::Table(place))?;
        for (at, index) in table.indexes.iter().enumerate() {
            self.name(&index.name, Named::Index(place, at))?;
        }
        for (at, key) in table.foreign_keys.iter().enumerate() {
            let own = self.referring.entry(folded(&key.table)).or_default();
            own.push((place, at));
        }
        self.tables.push(Arc::new(table));
        Ok(())
    }

    /// Every tree has a page of its own to start at. `known` tables were checked
    /// before.
    fn check_roots(&mut self, known: usize) -> Result<()> {
        let mut seen = BTreeSet::new();
        for table in self.tables.iter_mut().skip(known.max(1)) {
            let name = table.name.clone();
            let own = table.root;
            let without_rowid = table.without_rowid();
            if own.is_some_and(|root| !seen.insert(root)) {
                return Err(damaged(&name, "it shares its root page"));
            }
            for index in &mut Arc::make_mut(table).indexes {
                if without_rowid && index.origin == Origin::PrimaryKey {
                    if index.root.is_some() {
                        return Err(damaged(&index.name, "a root page for the table's own tree"));
                    }
                    // The tree of the table is that of its primary key.
                    index.root = own;
                    continue;
                }
                match index.root {
                    None => return Err(damaged(&index.name, "it is missing from the schema")),
                    Some(root) if !seen.insert(root) => {
                        return Err(damaged(&index.name, "it shares its root page"));
                    }
                    Some(_) => {}
                }
            }
        }
        Ok(())
    }

    /// The tables, first that of the schema itself.
    pub fn tables(&self) -> impl Iterator<Item = &Arc<Table>> {
        self.tables.iter()
    }

    /// The views.
    pub fn views(&self) -> impl Iterator<Item = &Arc<View>> {
        self.views.iter()
    }

    /// The triggers.
    pub fn triggers(&self) -> impl Iterator<Item = &Arc<Trigger>> {
        self.triggers.values()
    }

    /// A table by its name.
    #[must_use]
    pub fn table(&self, name: &str) -> Option<&Arc<Table>> {
        let name = folded(name);
        let name = if &*name == "sqlite_master" {
            "sqlite_schema"
        } else {
            &name
        };
        match self.names.get(name)? {
            Named::Table(place) => self.tables.get(*place),
            _ => None,
        }
    }

    /// A view by its name.
    #[must_use]
    pub fn view(&self, name: &str) -> Option<&Arc<View>> {
        match self.names.get(&*folded(name))? {
            Named::View(place) => self.views.get(*place),
            _ => None,
        }
    }

    /// An index by its name, with its table.
    #[must_use]
    pub fn index(&self, name: &str) -> Option<(&Arc<Table>, &Index)> {
        let Named::Index(table, place) = self.names.get(&*folded(name))? else {
            return None;
        };
        let table = self.tables.get(*table)?;
        Some((table, table.indexes.get(*place)?))
    }

    /// The foreign keys that refer to a table: the table that has each, and its place
    /// there.
    pub fn referring(&self, table: &str) -> impl Iterator<Item = (&Arc<Table>, usize)> {
        let keys = self.referring.get(&*folded(table)).into_iter().flatten();
        keys.filter_map(|(table, key)| Some((self.tables.get(*table)?, *key)))
    }

    /// The triggers of a table or view, in the order in which SQLite runs them:
    /// the newest first.
    pub fn triggers_on(&self, table: &str) -> impl Iterator<Item = &Arc<Trigger>> {
        let names = self.owned.get(&*folded(table)).into_iter().flatten();
        names.rev().filter_map(|name| self.triggers.get(name))
    }

    /// A trigger by its name.
    #[must_use]
    pub fn trigger(&self, name: &str) -> Option<&Arc<Trigger>> {
        self.triggers.get(&*folded(name))
    }
}
