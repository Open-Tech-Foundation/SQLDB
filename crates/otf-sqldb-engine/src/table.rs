//! What a `CREATE TABLE` or `CREATE INDEX` defines, by SQLite's rules.

use std::collections::BTreeMap;
use std::sync::Arc;

use otf_sqldb_format::PageNumber;
use otf_sqldb_syntax::{
    Action, Column as Written, ColumnConstraint, Conflict, Constraint, CreateIndex, CreateTable,
    Deferrable, Expr, ExprId, Literal, Name, Ordering, Parsed, Quote, Reference, TableBody,
    TableConstraint, Tree, TypeName, Written as Text,
};

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result, invalid};

/// A statement of the schema, and its text.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The text. Positions in the tree are of bytes here.
    pub sql: Box<str>,
    /// What it says.
    pub parsed: Parsed,
}

impl Definition {
    /// The expressions of the statement.
    #[must_use]
    pub fn tree(&self) -> &Tree {
        &self.parsed.tree
    }

    /// The text of a part.
    #[must_use]
    pub fn text(&self, part: &Text) -> &str {
        let (start, end) = (part.at.start as usize, part.at.end as usize);
        self.sql.get(start..end).unwrap_or_default().trim()
    }
}

/// A table.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    /// Its name, as written.
    pub name: Box<str>,
    /// What it is.
    pub kind: TableKind,
    /// Where its tree starts. `None` for one that is not stored, or not yet.
    pub root: Option<PageNumber>,
    /// Its columns. Those of a virtual table are known to its module only.
    pub columns: Vec<Column>,
    /// The column that is another name for the row number.
    pub rowid_column: Option<usize>,
    /// What a conflict of row numbers does.
    pub rowid_conflict: Option<Conflict>,
    /// Whether row numbers are never used again.
    pub autoincrement: bool,
    /// Its indexes, in the order they were made. Those of its constraints come
    /// first.
    pub indexes: Vec<Index>,
    /// `CHECK` constraints, with the names of those that have one.
    pub checks: Vec<(Option<Box<str>>, Text)>,
    /// Its foreign keys, in the order written.
    pub foreign_keys: Vec<ForeignKey>,
    /// The statement that made it.
    pub definition: Arc<Definition>,
    /// The places of its columns by their names in lower case.
    pub(crate) places: BTreeMap<Box<str>, usize>,
}

/// What a table is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableKind {
    /// Rows by their numbers, or `WITHOUT ROWID` by the primary key.
    #[allow(missing_docs)]
    Stored { without_rowid: bool, strict: bool },
    /// Rows from the module of that name, made with these arguments.
    #[allow(missing_docs)]
    Virtual {
        module: Box<str>,
        arguments: Vec<Box<str>>,
    },
}

/// A column of a [`Table`].
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// Its name, as written.
    pub name: Box<str>,
    /// Its type as written, or empty. The six types of `STRICT` tables are in
    /// capitals.
    pub type_name: Box<str>,
    /// The values it prefers.
    pub affinity: Affinity,
    /// Whether it refuses `NULL`.
    pub not_null: bool,
    /// What a `NULL` does then.
    pub null_conflict: Option<Conflict>,
    /// How its texts compare. `None` for byte by byte. May be one that is not
    /// known.
    pub collation: Option<Box<str>>,
    /// Its value when none is given.
    pub default: Option<Text>,
    /// How it is calculated, if it is.
    pub generated: Option<Generated>,
}

/// How a column is calculated.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Generated {
    pub value: Text,
    /// In the row, or each time it is read.
    pub stored: bool,
}

/// An index, or the tree of a table `WITHOUT ROWID`.
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    /// Its name, as written.
    pub name: Box<str>,
    /// Why it is there.
    pub origin: Origin,
    /// Where its tree starts.
    pub root: Option<PageNumber>,
    /// Whether no two keys may be equal.
    pub unique: bool,
    /// What such keys do.
    pub conflict: Option<Conflict>,
    /// The parts of its entries: those of the key, then what finds the row.
    pub parts: Vec<IndexPart>,
    /// How many of the parts are the key.
    pub key: usize,
    /// Which rows it holds, if not all.
    pub filter: Option<ExprId>,
    /// The statement that made it, unless a constraint did.
    pub definition: Option<Arc<Definition>>,
}

/// Why an index is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Origin {
    CreateIndex,
    Unique,
    PrimaryKey,
}

/// One value of the entries of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexPart {
    /// What the value is.
    pub value: Indexed,
    /// How its texts compare. `None` for byte by byte.
    pub collation: Option<Box<str>>,
    /// Whether larger values come first.
    pub descending: bool,
}

impl IndexPart {
    /// Whether two parts sort the same way, but for the direction.
    fn equals(&self, other: &Self) -> bool {
        // Two expressions are told apart by their numbers, so never equal.
        self.value == other.value && self.order() == other.order()
    }

    fn order(&self) -> Box<str> {
        folded(self.collation.as_deref().unwrap_or("BINARY"))
    }
}

/// What an index holds a value of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Indexed {
    /// A column, by its place in the table.
    Column(usize),
    /// An expression in the index's definition.
    Expr(ExprId),
    /// The row number.
    Rowid,
}

/// A foreign key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// The columns, by their place in the table.
    pub columns: Vec<usize>,
    /// The table they refer to. It need not exist.
    pub table: Box<str>,
    /// Its columns, or none for its primary key.
    pub references: Vec<Box<str>>,
    /// What deleting a row does that is referred to.
    pub on_delete: Action,
    /// What changing its key does.
    pub on_update: Action,
    /// Whether it is checked when the transaction ends.
    pub deferred: bool,
}

/// What a definition may have, and how the file is written.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules {
    pub(crate) columns: usize,
    /// Schema formats before 4 ignore `DESC`.
    pub(crate) descending: bool,
}

/// The six types that `STRICT` tables know.
const TYPES: [(&str, Affinity); 6] = [
    ("ANY", Affinity::Numeric),
    ("BLOB", Affinity::Blob),
    ("INT", Affinity::Integer),
    ("INTEGER", Affinity::Integer),
    ("REAL", Affinity::Real),
    ("TEXT", Affinity::Text),
];

/// A name as those of tables and columns are found by.
pub(crate) fn folded(name: &str) -> Box<str> {
    name.to_ascii_lowercase().into()
}

pub(crate) fn same_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

impl Table {
    /// The place of a column.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<usize> {
        self.places.get(&*folded(name)).copied()
    }

    /// Whether its rows have no numbers.
    #[must_use]
    pub fn without_rowid(&self) -> bool {
        matches!(
            self.kind,
            TableKind::Stored {
                without_rowid: true,
                ..
            }
        )
    }

    /// Whether its columns hold only values of their type.
    #[must_use]
    pub fn strict(&self) -> bool {
        matches!(self.kind, TableKind::Stored { strict: true, .. })
    }

    /// The columns of its primary key, in order. Empty if it has none.
    #[must_use]
    pub fn primary_key(&self) -> Vec<usize> {
        if let Some(column) = self.rowid_column {
            return vec![column];
        }
        let index = self
            .indexes
            .iter()
            .find(|index| index.origin == Origin::PrimaryKey);
        let key = index.map_or(&[][..], |index| {
            index.parts.get(..index.key).unwrap_or_default()
        });
        key.iter()
            .filter_map(|part| match part.value {
                Indexed::Column(column) => Some(column),
                _ => None,
            })
            .collect()
    }

    /// What a `CREATE TABLE` defines.
    pub(crate) fn define(
        create: &CreateTable,
        definition: &Arc<Definition>,
        rules: Rules,
    ) -> Result<Self> {
        let TableBody::Columns {
            columns,
            constraints,
            without_rowid,
            strict,
            close: _,
        } = &create.body
        else {
            return Err(invalid("a table defined by a query"));
        };
        let table = Self {
            name: create.name.name.text.clone(),
            kind: TableKind::Stored {
                without_rowid: *without_rowid,
                strict: *strict,
            },
            root: None,
            columns: Vec::with_capacity(columns.len().min(rules.columns)),
            rowid_column: None,
            rowid_conflict: None,
            autoincrement: false,
            indexes: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
            definition: Arc::clone(definition),
            places: BTreeMap::new(),
        };
        let mut building = Building {
            tree: definition.tree(),
            table,
            rules,
            primary_key: Vec::new(),
            has_primary_key: false,
            rowid_descending: false,
            keys: BTreeMap::new(),
        };
        for column in columns {
            building.column(column)?;
        }
        for constraint in constraints {
            building.constraint(constraint)?;
        }
        building.finish(*without_rowid, *strict)
    }
}

struct Building<'t> {
    tree: &'t Tree,
    table: Table,
    rules: Rules,
    /// The columns named in the primary key.
    primary_key: Vec<usize>,
    has_primary_key: bool,
    rowid_descending: bool,
    /// The place of the index for each key, by its columns and collations.
    keys: BTreeMap<Vec<(usize, Box<str>)>, usize>,
}

/// A primary key or `UNIQUE`, before its index is made.
struct Key {
    parts: Vec<IndexPart>,
    origin: Origin,
    conflict: Option<Conflict>,
}

impl Building<'_> {
    fn column(&mut self, written: &Written) -> Result<()> {
        if self.table.columns.len() >= self.rules.columns {
            return Err(ErrorKind::Limit("columns").into());
        }
        let name = &written.name.text;
        let place = self.table.columns.len();
        if self.table.places.insert(folded(name), place).is_some() {
            return Err(invalid(format!("duplicate column name: {name}")));
        }
        let (type_name, affinity) = type_of(&written.type_name);
        let mut column = Column {
            name: name.clone(),
            type_name,
            affinity,
            not_null: false,
            null_conflict: None,
            collation: None,
            default: None,
            generated: None,
        };
        let failed = || invalid(format!("error in generated column \"{name}\""));
        // The keys come later, as `COLLATE` may stand after them.
        for constraint in &written.constraints {
            match &constraint.rule {
                ColumnConstraint::NotNull(conflict) => {
                    column.not_null = true;
                    column.null_conflict = *conflict;
                }
                ColumnConstraint::Collate(name) => column.collation = Some(name.text.clone()),
                ColumnConstraint::Default(value) => {
                    if column.generated.is_some() {
                        return Err(invalid("a generated column cannot have a DEFAULT"));
                    }
                    if !self.is_constant(value.expr) {
                        let why = format!("default value of column [{name}] is not constant");
                        return Err(invalid(why));
                    }
                    column.default = Some(value.clone());
                }
                ColumnConstraint::Generated { value, storage } => {
                    if column.default.is_some() || column.generated.is_some() {
                        return Err(failed());
                    }
                    let is = |kind| {
                        let plain = |name: &&Name| name.quote == Quote::None;
                        let storage = storage.as_ref().filter(plain);
                        storage.is_some_and(|name| same_name(&name.text, kind))
                    };
                    if storage.is_some() && !is("stored") && !is("virtual") {
                        return Err(failed());
                    }
                    column.generated = Some(Generated {
                        value: value.clone(),
                        stored: is("stored"),
                    });
                }
                _ => {}
            }
        }
        self.table.columns.push(column);
        for constraint in &written.constraints {
            let part = |descending: Option<bool>| IndexPart {
                value: Indexed::Column(place),
                collation: self.collation(place),
                descending: descending == Some(true) && self.rules.descending,
            };
            match &constraint.rule {
                ColumnConstraint::PrimaryKey {
                    descending,
                    conflict,
                    autoincrement,
                } => {
                    let key = Key {
                        parts: vec![part(*descending)],
                        origin: Origin::PrimaryKey,
                        conflict: *conflict,
                    };
                    let descending = *descending == Some(true);
                    self.primary_key(key, *autoincrement, descending)?;
                }
                ColumnConstraint::Unique(conflict) => {
                    let key = Key {
                        parts: vec![part(None)],
                        origin: Origin::Unique,
                        conflict: *conflict,
                    };
                    self.index(key)?;
                }
                ColumnConstraint::Check(check) => self.check(constraint.name.as_ref(), check),
                ColumnConstraint::References(reference) => {
                    if reference.columns.len() > 1 {
                        return Err(invalid(format!(
                            "foreign key on {name} should reference only one column of table {}",
                            reference.table.text
                        )));
                    }
                    self.foreign_key(vec![place], reference, None);
                }
                ColumnConstraint::Deferrable(deferrable) => {
                    if let Some(key) = self.table.foreign_keys.last_mut() {
                        key.deferred = is_deferred(*deferrable);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn constraint(&mut self, constraint: &Constraint<TableConstraint>) -> Result<()> {
        match &constraint.rule {
            TableConstraint::Nothing => {}
            TableConstraint::PrimaryKey {
                columns,
                autoincrement,
                conflict,
            } => {
                let key = Key {
                    parts: self.parts(columns)?,
                    origin: Origin::PrimaryKey,
                    conflict: *conflict,
                };
                // Here `DESC` does not keep it from being the row number.
                self.rowid_descending = key.parts.first().is_some_and(|part| part.descending);
                self.primary_key(key, *autoincrement, false)?;
            }
            TableConstraint::Unique { columns, conflict } => {
                let key = Key {
                    parts: self.parts(columns)?,
                    origin: Origin::Unique,
                    conflict: *conflict,
                };
                self.index(key)?;
            }
            TableConstraint::Check(check, _) => self.check(constraint.name.as_ref(), check),
            TableConstraint::ForeignKey {
                columns,
                references,
                deferrable,
            } => {
                if !references.columns.is_empty() && references.columns.len() != columns.len() {
                    return Err(invalid(
                        "number of columns in foreign key does not match the number of columns \
                         in the referenced table",
                    ));
                }
                let places = columns.iter().map(|column| {
                    let name = &column.text;
                    let unknown = || format!("unknown column \"{name}\" in foreign key definition");
                    self.table.column(name).ok_or_else(|| invalid(unknown()))
                });
                let places = places.collect::<Result<_>>()?;
                self.foreign_key(places, references, *deferrable);
            }
        }
        Ok(())
    }

    fn check(&mut self, name: Option<&Name>, check: &Text) {
        let name = name.map(|name| name.text.clone());
        self.table.checks.push((name, check.clone()));
    }

    fn foreign_key(
        &mut self,
        columns: Vec<usize>,
        reference: &Reference,
        deferrable: Option<Deferrable>,
    ) {
        self.table.foreign_keys.push(ForeignKey {
            columns,
            table: reference.table.text.clone(),
            references: reference
                .columns
                .iter()
                .map(|column| column.text.clone())
                .collect(),
            on_delete: reference.on_delete.unwrap_or(Action::NoAction),
            on_update: reference.on_update.unwrap_or(Action::NoAction),
            deferred: deferrable.is_some_and(is_deferred),
        });
    }

    fn collation(&self, column: usize) -> Option<Box<str>> {
        self.table.columns.get(column)?.collation.clone()
    }

    fn parts(&self, terms: &[Ordering]) -> Result<Vec<IndexPart>> {
        let parts = index_parts(self.tree, &self.table, terms, self.rules)?;
        if parts
            .iter()
            .any(|part| matches!(part.value, Indexed::Expr(_)))
        {
            return Err(invalid(
                "expressions prohibited in PRIMARY KEY and UNIQUE constraints",
            ));
        }
        Ok(parts)
    }

    fn primary_key(&mut self, key: Key, autoincrement: bool, descending: bool) -> Result<()> {
        if self.has_primary_key {
            return Err(invalid(format!(
                "table \"{}\" has more than one primary key",
                self.table.name
            )));
        }
        self.has_primary_key = true;
        self.primary_key = key
            .parts
            .iter()
            .filter_map(|part| match part.value {
                Indexed::Column(column) => Some(column),
                _ => None,
            })
            .collect();
        if let [column] = self.primary_key[..]
            && !descending
            && self
                .table
                .columns
                .get(column)
                .is_some_and(|column| &*column.type_name == "INTEGER")
        {
            self.table.rowid_column = Some(column);
            self.table.rowid_conflict = key.conflict;
            self.table.autoincrement = autoincrement;
            return Ok(());
        }
        if autoincrement {
            return Err(invalid(
                "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
            ));
        }
        self.index(key)
    }

    /// The index of a constraint, unless there is one like it.
    fn index(&mut self, key: Key) -> Result<()> {
        let places = key.parts.iter().filter_map(|part| match part.value {
            Indexed::Column(column) => Some((column, part.order())),
            _ => None,
        });
        let place = self.table.indexes.len();
        let known = *self.keys.entry(places.collect()).or_insert(place);
        if let Some(index) = self.table.indexes.get_mut(known) {
            match (index.conflict, key.conflict) {
                (Some(one), Some(other)) if one != other => {
                    return Err(invalid("conflicting ON CONFLICT clauses specified"));
                }
                (None, other) => index.conflict = other,
                _ => {}
            }
            if key.origin == Origin::PrimaryKey {
                index.origin = Origin::PrimaryKey;
            }
            return Ok(());
        }
        let number = place.saturating_add(1);
        self.table.indexes.push(Index {
            name: format!("sqlite_autoindex_{}_{number}", self.table.name).into(),
            origin: key.origin,
            root: None,
            unique: true,
            conflict: key.conflict,
            key: key.parts.len(),
            parts: key.parts,
            filter: None,
            definition: None,
        });
        Ok(())
    }

    fn finish(mut self, without_rowid: bool, strict: bool) -> Result<Table> {
        if strict {
            self.strict()?;
        }
        if without_rowid {
            self.without_rowid()?;
        } else {
            for index in &mut self.table.indexes {
                index.parts.push(ROWID);
            }
        }
        if self
            .table
            .columns
            .iter()
            .all(|column| column.generated.is_some())
        {
            return Err(invalid("must have at least one non-generated column"));
        }
        for column in &self.primary_key {
            let column = self.table.columns.get(*column);
            if column.is_some_and(|column| column.generated.is_some()) {
                return Err(invalid(
                    "generated columns cannot be part of the PRIMARY KEY",
                ));
            }
        }
        Ok(self.table)
    }

    fn strict(&mut self) -> Result<()> {
        let name = &self.table.name;
        for (place, column) in self.table.columns.iter_mut().enumerate() {
            if !TYPES.iter().any(|(known, _)| *known == &*column.type_name) {
                return Err(invalid(if column.type_name.is_empty() {
                    format!("missing datatype for {name}.{}", column.name)
                } else {
                    let kind = &column.type_name;
                    format!("unknown datatype for {name}.{}: \"{kind}\"", column.name)
                }));
            }
            if &*column.type_name == "ANY" {
                column.affinity = Affinity::Blob;
            }
            if self.primary_key.contains(&place) && self.table.rowid_column != Some(place) {
                column.not_null = true;
            }
        }
        Ok(())
    }

    fn without_rowid(&mut self) -> Result<()> {
        if self.table.autoincrement {
            return Err(invalid("AUTOINCREMENT not allowed on WITHOUT ROWID tables"));
        }
        if !self.has_primary_key {
            let name = &self.table.name;
            return Err(invalid(format!("PRIMARY KEY missing on table {name}")));
        }
        for column in &self.primary_key {
            if let Some(column) = self.table.columns.get_mut(*column) {
                column.not_null = true;
            }
        }
        if let Some(column) = self.table.rowid_column.take() {
            let conflict = self.table.rowid_conflict.take();
            self.index(Key {
                parts: vec![IndexPart {
                    value: Indexed::Column(column),
                    collation: self.collation(column),
                    descending: self.rowid_descending,
                }],
                origin: Origin::PrimaryKey,
                conflict,
            })?;
        }
        let Some(primary) = self
            .table
            .indexes
            .iter_mut()
            .find(|index| index.origin == Origin::PrimaryKey)
        else {
            return Err(invalid("a table without its primary key"));
        };
        let mut key: Vec<IndexPart> = Vec::new();
        add_missing(&mut key, &primary.parts, usize::MAX);
        primary.parts.clone_from(&key);
        primary.key = key.len();
        for (place, column) in self.table.columns.iter().enumerate() {
            let there = primary
                .parts
                .iter()
                .any(|part| part.value == Indexed::Column(place));
            let calculated = column.generated.as_ref().is_some_and(|how| !how.stored);
            if !there && !calculated {
                primary.parts.push(IndexPart {
                    value: Indexed::Column(place),
                    collation: column.collation.clone(),
                    descending: false,
                });
            }
        }
        // SQLite forgets here that a part may be descending, and only here: an
        // index made later has it (its ticket bba7b69f98). The files are so.
        for part in &mut key {
            part.descending = false;
        }
        for index in &mut self.table.indexes {
            if index.origin != Origin::PrimaryKey {
                add_missing(&mut index.parts, &key, index.key);
            }
        }
        Ok(())
    }

    /// Whether an expression has no column, subquery or parameter in it.
    fn is_constant(&self, expr: ExprId) -> bool {
        let mut constant = true;
        walk(self.tree, expr, &mut |expr| {
            constant &= match expr {
                Expr::Column {
                    schema: None,
                    table: None,
                    column,
                } => is_truth(column).is_some(),
                Expr::Column { .. }
                | Expr::Parameter(_)
                | Expr::Exists(_)
                | Expr::Subquery(_)
                | Expr::Raise(..) => false,
                Expr::In { among, .. } => matches!(among, otf_sqldb_syntax::Among::List(_)),
                Expr::Call(call) => call.over.is_none(),
                _ => true,
            };
        });
        constant
    }
}

const ROWID: IndexPart = IndexPart {
    value: Indexed::Rowid,
    collation: None,
    descending: false,
};

/// Adds the parts of a key that `parts` does not have among its first `within`.
fn add_missing(parts: &mut Vec<IndexPart>, key: &[IndexPart], within: usize) {
    for part in key {
        if !parts.iter().take(within).any(|known| known.equals(part)) {
            parts.push(part.clone());
        }
    }
}

fn is_deferred(deferrable: Deferrable) -> bool {
    deferrable.deferrable && deferrable.initially_deferred == Some(true)
}

/// Whether a name is `TRUE` or `FALSE`, when it is no column.
pub(crate) fn is_truth(name: &Name) -> Option<bool> {
    if name.quote != Quote::None {
        return None;
    }
    match &name.text {
        text if same_name(text, "true") => Some(true),
        text if same_name(text, "false") => Some(false),
        _ => None,
    }
}

/// Calls `visit` with an expression and all below it, but not with those of
/// subqueries.
pub(crate) fn walk<'t>(tree: &'t Tree, expr: ExprId, visit: &mut impl FnMut(&'t Expr)) {
    let mut left = vec![expr];
    while let Some(id) = left.pop() {
        let expr = tree.expr(id);
        visit(expr);
        expr.children(&mut |child| {
            if let otf_sqldb_syntax::Child::Expr(id) = child {
                left.push(id);
            }
        });
    }
}

/// The type of a column without quotes, and the affinity it gives.
fn type_of(written: &TypeName) -> (Box<str>, Affinity) {
    let text = unquoted(&written.0);
    if text.is_empty() {
        return (text.into(), Affinity::Blob);
    }
    for (name, affinity) in TYPES {
        if same_name(name, &text) {
            return (name.into(), affinity);
        }
    }
    let affinity = Affinity::of(&text);
    (text.into(), affinity)
}

/// A type that starts with a quoted word, as SQLite keeps it.
fn unquoted(text: &str) -> String {
    let quote = match text.chars().next() {
        Some('[') => ']',
        Some(quote @ ('"' | '\'' | '`')) => quote,
        _ => return text.to_owned(),
    };
    let is_quote = |char| matches!(char, '"' | '\'' | '`' | '[');
    let mut chars = text.chars();
    chars.next();
    chars.next_back();
    // SQLite first cuts both ends, if no quote is between them.
    if text.len() >= 3 && !chars.as_str().contains(is_quote) {
        return chars.as_str().to_owned();
    }
    let mut chars = text.chars().skip(1).peekable();
    let mut found = String::new();
    while let Some(char) = chars.next() {
        if char == quote && chars.next_if_eq(&quote).is_none() {
            break;
        }
        found.push(char);
    }
    found
}

/// The key of an index as its terms give it, without what finds the row.
fn index_parts(
    tree: &Tree,
    table: &Table,
    terms: &[Ordering],
    rules: Rules,
) -> Result<Vec<IndexPart>> {
    if terms.len() > rules.columns {
        return Err(ErrorKind::Limit("columns").into());
    }
    let mut parts = Vec::with_capacity(terms.len());
    for term in terms {
        if term.nulls_first.is_some() {
            let what = if term.nulls_first == Some(true) {
                "FIRST"
            } else {
                "LAST"
            };
            return Err(invalid(format!("unsupported use of NULLS {what}")));
        }
        let mut expr = tree.expr(term.expr);
        let mut collation = None;
        // A string alone stands for a name, also below one `COLLATE`.
        let mut depth = 0_usize;
        while let Expr::Collate(value, name) = expr {
            collation.get_or_insert_with(|| name.text.clone());
            expr = tree.expr(*value);
            depth = depth.saturating_add(1);
        }
        let name = match expr {
            Expr::Column {
                schema: None,
                table: None,
                column,
            } => Some((&column.text, column.quote)),
            Expr::Literal(Literal::Text(text)) if depth <= 1 => Some((text, Quote::Single)),
            _ => None,
        };
        let value = match name {
            None => Indexed::Expr(term.expr),
            Some((name, quote)) => match table.column(name) {
                Some(column) => Indexed::Column(column),
                // An old string in double quotes, `TRUE` or `FALSE`.
                None if quote == Quote::Double
                    || quote == Quote::None
                        && (same_name(name, "true") || same_name(name, "false")) =>
                {
                    Indexed::Expr(term.expr)
                }
                None => return Err(invalid(format!("no such column: {name}"))),
            },
        };
        if let (None, Indexed::Column(column)) = (&collation, value) {
            let column = table.columns.get(column);
            collation = column.and_then(|column| column.collation.clone());
        }
        parts.push(IndexPart {
            value,
            collation,
            descending: term.descending == Some(true) && rules.descending,
        });
    }
    Ok(parts)
}

impl Index {
    /// What a `CREATE INDEX` defines on a table.
    pub(crate) fn define(
        create: &CreateIndex,
        table: &Table,
        definition: &Arc<Definition>,
        rules: Rules,
    ) -> Result<Self> {
        if matches!(table.kind, TableKind::Virtual { .. }) {
            return Err(invalid("virtual tables may not be indexed"));
        }
        let mut parts = index_parts(definition.tree(), table, &create.columns, rules)?;
        let key = parts.len();
        let primary = table
            .indexes
            .iter()
            .find(|index| table.without_rowid() && index.origin == Origin::PrimaryKey);
        if let Some(primary) = primary {
            let finds = primary.parts.get(..primary.key).unwrap_or_default();
            add_missing(&mut parts, finds, key);
        } else {
            parts.push(ROWID);
        }
        Ok(Self {
            name: create.name.name.text.clone(),
            origin: Origin::CreateIndex,
            root: None,
            unique: create.unique,
            conflict: None,
            parts,
            key,
            filter: create.filter,
            definition: Some(Arc::clone(definition)),
        })
    }
}
