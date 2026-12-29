//! What the pragmas say that describe the schema: `PRAGMA table_info(t)`, or as a table
//! `pragma_table_info('t')`. The rows are made when a statement is resolved, from the
//! schema it is resolved for.

use std::collections::BTreeMap;

use otf_sqldb_syntax::{Action, Conflict, Options, Parsed, parse};

use crate::affinity::Affinity;
use crate::error::{Error, ErrorKind, Result};
use crate::functions::{Function, FunctionKind, supported};
use crate::resolve::{QueryLimits, resolve_view};
use crate::resolved::{Expr, ExprId, Part, Query, Resolved, SourceKind};
use crate::schema::{Schema, View};
use crate::table::{Index, Indexed, Origin, Table, TableKind, folded, same_name};
use crate::value::OwnedValue;

/// What a pragma is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    Nothing,
    /// A name, without which it would have no rows.
    Name,
    /// A name, or nothing for all.
    Any,
}

/// A pragma that lists something.
#[derive(Debug, PartialEq, Eq)]
pub struct Lister {
    name: &'static str,
    takes: Takes,
    columns: &'static [&'static str],
}

/// By name.
static LISTERS: [Lister; 11] = [
    Lister {
        name: "collation_list",
        takes: Takes::Nothing,
        columns: &["seq", "name"],
    },
    Lister {
        name: "database_list",
        takes: Takes::Nothing,
        columns: &["seq", "name", "file"],
    },
    Lister {
        name: "foreign_key_list",
        takes: Takes::Name,
        columns: &[
            "id",
            "seq",
            "table",
            "from",
            "to",
            "on_update",
            "on_delete",
            "match",
        ],
    },
    Lister {
        name: "function_list",
        takes: Takes::Nothing,
        columns: &["name", "builtin", "type", "enc", "narg", "flags"],
    },
    Lister {
        name: "index_info",
        takes: Takes::Name,
        columns: &["seqno", "cid", "name"],
    },
    Lister {
        name: "index_list",
        takes: Takes::Name,
        columns: &["seq", "name", "unique", "origin", "partial"],
    },
    Lister {
        name: "index_xinfo",
        takes: Takes::Name,
        columns: &["seqno", "cid", "name", "desc", "coll", "key"],
    },
    Lister {
        name: "pragma_list",
        takes: Takes::Nothing,
        columns: &["name"],
    },
    Lister {
        name: "table_info",
        takes: Takes::Name,
        columns: &["cid", "name", "type", "notnull", "dflt_value", "pk"],
    },
    Lister {
        name: "table_list",
        takes: Takes::Any,
        columns: &["schema", "name", "type", "ncol", "wr", "strict"],
    },
    Lister {
        name: "table_xinfo",
        takes: Takes::Name,
        columns: &[
            "cid",
            "name",
            "type",
            "notnull",
            "dflt_value",
            "pk",
            "hidden",
        ],
    },
];

/// The other pragmas there are.
const SETTINGS: [&str; 4] = [
    "busy_timeout",
    "defer_foreign_keys",
    "foreign_keys",
    "recursive_triggers",
];

/// The pragmas that check something.
pub(crate) const CHECKS: [&str; 3] = ["foreign_key_check", "integrity_check", "quick_check"];

impl Lister {
    /// The pragma of that name, if it is one that lists something.
    #[must_use]
    pub fn named(name: &str) -> Option<&'static Self> {
        LISTERS.iter().find(|own| same_name(own.name, name))
    }

    /// Its name, in lower case.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn columns(&self) -> &'static [&'static str] {
        self.columns
    }

    pub(crate) fn needs_name(&self) -> bool {
        self.takes == Takes::Name
    }

    /// Checks whether it is given what it needs.
    pub(crate) fn takes(&self, given: bool) -> std::result::Result<(), ErrorKind> {
        let why = match (self.takes, given) {
            (Takes::Nothing, true) => "takes no argument",
            (Takes::Name, false) => "needs the name of a table or index",
            _ => return Ok(()),
        };
        Err(ErrorKind::Invalid(format!("{} {why}", self.name)))
    }
}

type Row = Vec<OwnedValue>;

/// The rows for one name, or what is wrong with it.
type Group = std::result::Result<Vec<Row>, Box<str>>;

/// What a pragma lists, by what it is asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    lister: &'static Lister,
    /// The rows for each name, or what is wrong with it.
    groups: Vec<Group>,
    /// The groups by names in lower case.
    places: BTreeMap<Box<str>, usize>,
}

fn text(text: &str) -> OwnedValue {
    OwnedValue::text(text)
}

fn number(number: usize) -> OwnedValue {
    OwnedValue::Integer(i64::try_from(number).unwrap_or(i64::MAX))
}

fn truth(truth: bool) -> OwnedValue {
    OwnedValue::Integer(truth.into())
}

/// Makes a listing, and counts what that takes.
struct Lists<'a> {
    schema: &'a Schema,
    limits: &'a QueryLimits,
    /// The work that is left.
    left: usize,
    out: Listing,
}

impl Listing {
    /// Of nothing, when only the columns matter.
    pub(crate) fn empty(lister: &'static Lister) -> Self {
        Self {
            lister,
            groups: Vec::new(),
            places: BTreeMap::new(),
        }
    }

    /// All there is, or only what is there for one name. Says how much work is `left`
    /// after it.
    pub(crate) fn new(
        lister: &'static Lister,
        only: Option<&str>,
        schema: &Schema,
        limits: &QueryLimits,
        left: &mut usize,
    ) -> Result<Self> {
        let mut lists = Lists {
            schema,
            limits,
            left: *left,
            out: Self::empty(lister),
        };
        match only {
            Some(name) => lists.named(name)?,
            None => lists.all()?,
        }
        *left = lists.left;
        Ok(lists.out)
    }

    pub(crate) fn lister(&self) -> &'static Lister {
        self.lister
    }

    /// The rows for a name, or without one all.
    pub(crate) fn rows(&self, name: Option<&str>) -> Result<impl Iterator<Item = &Row>> {
        let groups = match name {
            None => &self.groups[..],
            Some(name) => {
                let place = self.places.get(&*canonical(name)).copied();
                let group = place.and_then(|place| self.groups.get(place));
                group.map_or(&[][..], std::slice::from_ref)
            }
        };
        for group in groups {
            if let Err(why) = group {
                return Err(ErrorKind::Invalid(why.to_string()).into());
            }
        }
        Ok(groups.iter().flatten().flatten())
    }
}

/// A name as it is looked up. The table of the schema has two.
fn canonical(name: &str) -> Box<str> {
    let name = folded(name);
    if &*name == "sqlite_master" {
        "sqlite_schema".into()
    } else {
        name
    }
}

/// A limit is one of the statement, and anything else a fault of a view.
fn fault(error: Error) -> Result<Box<str>> {
    match error.kind {
        ErrorKind::Limit(_) | ErrorKind::Internal(_) => Err(error),
        _ => Ok(error.to_string().into()),
    }
}

/// Indexes as SQLite goes through them: the newest first, but those that replace rows
/// last.
fn newest_first(table: &Table) -> impl Iterator<Item = &Index> {
    let replaces = |index: &&Index| index.conflict == Some(Conflict::Replace);
    let own = move || table.indexes.iter().rev();
    let first = own().filter(move |index| !replaces(index));
    first.chain(own().filter(replaces))
}

impl Lists<'_> {
    fn spend(&mut self, work: usize) -> Result<()> {
        let left = self.left.checked_sub(work);
        self.left = left.ok_or(ErrorKind::Limit("the size of the query with its views"))?;
        Ok(())
    }

    fn push(&mut self, name: &str, group: Group) -> Result<()> {
        self.spend(
            group
                .as_ref()
                .map_or(1, |rows| rows.len().saturating_add(1)),
        )?;
        let place = self.out.groups.len();
        self.out.groups.push(group);
        // An index hides a table of its name, which comes later.
        self.out.places.entry(canonical(name)).or_insert(place);
        Ok(())
    }

    /// What there is for one name.
    fn named(&mut self, name: &str) -> Result<()> {
        if self.out.lister.name.starts_with("index_") && self.out.lister.name != "index_list" {
            if let Some((table, index)) = self.schema.index(name) {
                return self.index(table, index, &index.name);
            }
            return match self.schema.table(name) {
                Some(table) => self.key(table),
                None => Ok(()),
            };
        }
        if let Some(table) = self.schema.table(name) {
            return self.table(table);
        }
        match self.schema.view(name) {
            Some(view) => self.view(view),
            None => Ok(()),
        }
    }

    fn all(&mut self) -> Result<()> {
        let schema = self.schema;
        match self.out.lister.name {
            "index_info" | "index_xinfo" => {
                for table in schema.tables() {
                    for index in &table.indexes {
                        self.index(table, index, &index.name)?;
                    }
                }
                for table in schema.tables() {
                    self.key(table)?;
                }
            }
            "collation_list" => {
                let names = ["RTRIM", "NOCASE", "BINARY"].iter().enumerate();
                let rows = names.map(|(seq, name)| vec![number(seq), text(name)]);
                self.push("", Ok(rows.collect()))?;
            }
            // The engine knows no path.
            "database_list" => {
                self.push("", Ok(vec![vec![number(0), text("main"), text("")]]))?;
            }
            "function_list" => {
                let rows = supported().map(function_row);
                self.push("", Ok(rows.collect()))?;
            }
            "pragma_list" => {
                let names = LISTERS.iter().map(|own| own.name);
                let names = names.chain(SETTINGS).chain(CHECKS);
                self.push("", Ok(names.map(|name| vec![text(name)]).collect()))?;
            }
            _ => {
                for table in schema.tables() {
                    self.table(table)?;
                }
                for view in schema.views() {
                    self.view(view)?;
                }
            }
        }
        Ok(())
    }

    fn table(&mut self, table: &Table) -> Result<()> {
        let stored = matches!(table.kind, TableKind::Stored { .. });
        let rows = match self.out.lister.name {
            "table_list" => vec![vec![
                text("main"),
                text(&table.name),
                text(if stored { "table" } else { "virtual" }),
                // Only its module knows the columns of a virtual one.
                if stored {
                    number(table.columns.len())
                } else {
                    OwnedValue::Null
                },
                truth(table.without_rowid()),
                truth(table.strict()),
            ]],
            "index_list" => newest_first(table)
                .enumerate()
                .map(|(seq, index)| {
                    vec![
                        number(seq),
                        text(&index.name),
                        truth(index.unique),
                        text(match index.origin {
                            Origin::CreateIndex => "c",
                            Origin::Unique => "u",
                            Origin::PrimaryKey => "pk",
                        }),
                        truth(index.filter.is_some()),
                    ]
                })
                .collect(),
            "foreign_key_list" => key_rows(table),
            name if !stored => {
                let why = format!("{name}: the columns of virtual table {}", table.name);
                return self.push(&table.name, Err(why.into()));
            }
            name => column_rows(table, name == "table_xinfo"),
        };
        self.push(&table.name, Ok(rows))
    }

    fn view(&mut self, view: &View) -> Result<()> {
        let list = match self.out.lister.name {
            "table_list" => true,
            "table_info" | "table_xinfo" => false,
            // It has no indexes and no keys.
            _ => return self.push(&view.name, Ok(Vec::new())),
        };
        let columns = match self.view_columns(view) {
            Ok(columns) => Ok(columns),
            Err(error) => Err(fault(error)?),
        };
        let extended = self.out.lister.name == "table_xinfo";
        let rows = match columns {
            // SQLite lists a view that makes no sense too, and knows no columns of it.
            columns if list => Ok(vec![vec![
                text("main"),
                text(&view.name),
                text("view"),
                number(columns.map_or(0, |columns| columns.len())),
                truth(false),
                truth(false),
            ]]),
            columns => columns.map(|columns| {
                let columns = columns.iter().enumerate();
                let rows = columns.map(|(cid, (name, kind))| {
                    let mut row = vec![
                        number(cid),
                        text(name),
                        text(kind),
                        truth(false),
                        OwnedValue::Null,
                        number(0),
                    ];
                    row.extend(extended.then(|| number(0)));
                    row
                });
                rows.collect()
            }),
        };
        self.push(&view.name, rows)
    }

    /// The names and types of a view's columns.
    fn view_columns(&mut self, view: &View) -> Result<Vec<(Box<str>, Box<str>)>> {
        let (parsed, sql) = query_of(view)?;
        let (resolved, names) =
            resolve_view(&parsed, &sql, self.schema, self.limits, &mut self.left)?;
        let query = view_query(&resolved);
        let query = query.ok_or_else(|| ErrorKind::Internal("a view".into()))?;
        let columns = names.into_iter().enumerate().map(|(place, name)| {
            let kind = view_type(&resolved, query, place);
            (name, kind)
        });
        Ok(columns.collect())
    }

    /// The parts of an index, under a name.
    fn index(&mut self, table: &Table, index: &Index, name: &str) -> Result<()> {
        let extended = self.out.lister.name == "index_xinfo";
        let count = if extended {
            index.parts.len()
        } else {
            index.key
        };
        let parts = index.parts.iter().take(count).enumerate();
        let rows = parts.map(|(place, part)| {
            let (cid, column) = match part.value {
                Indexed::Column(column) => (number(column), table.columns.get(column)),
                Indexed::Rowid => (OwnedValue::Integer(-1), None),
                Indexed::Expr(_) => (OwnedValue::Integer(-2), None),
            };
            let name = column.map_or(OwnedValue::Null, |column| text(&column.name));
            let mut row = vec![number(place), cid, name];
            if extended {
                row.extend([
                    truth(part.descending),
                    text(part.collation.as_deref().unwrap_or("BINARY")),
                    truth(place < index.key),
                ]);
            }
            row
        });
        self.push(name, Ok(rows.collect()))
    }

    /// The primary key of a table without row numbers, under the table's name.
    fn key(&mut self, table: &Table) -> Result<()> {
        let mut indexes = table.indexes.iter();
        let key = indexes.find(|index| index.origin == Origin::PrimaryKey);
        match key.filter(|_| table.without_rowid()) {
            Some(key) => self.index(table, key, &table.name),
            None => Ok(()),
        }
    }
}

fn column_rows(table: &Table, extended: bool) -> Vec<Row> {
    let key = table.primary_key();
    let columns = table.columns.iter().enumerate();
    let columns = columns.filter(|(_, column)| extended || column.generated.is_none());
    let rows = columns.enumerate().map(|(cid, (place, column))| {
        let default = column.default.as_ref();
        let default = default.map(|value| text(table.definition.text(value)));
        let in_key = key.iter().position(|own| *own == place);
        let mut row = vec![
            number(cid),
            text(&column.name),
            text(&column.type_name),
            truth(column.not_null),
            default.unwrap_or(OwnedValue::Null),
            number(in_key.map_or(0, |place| place.saturating_add(1))),
        ];
        if extended {
            let hidden = match &column.generated {
                None => 0,
                Some(how) if how.stored => 3,
                Some(_) => 2,
            };
            row.push(number(hidden));
        }
        row
    });
    rows.collect()
}

fn key_rows(table: &Table) -> Vec<Row> {
    let does = |action| {
        text(match action {
            Action::SetNull => "SET NULL",
            Action::SetDefault => "SET DEFAULT",
            Action::Cascade => "CASCADE",
            Action::Restrict => "RESTRICT",
            Action::NoAction => "NO ACTION",
        })
    };
    let mut rows = Vec::new();
    // SQLite counts from the last.
    for (id, key) in table.foreign_keys.iter().rev().enumerate() {
        for (seq, column) in key.columns.iter().enumerate() {
            let from = table.columns.get(*column);
            let to = key.references.get(seq);
            rows.push(vec![
                number(id),
                number(seq),
                text(&key.table),
                from.map_or(OwnedValue::Null, |column| text(&column.name)),
                to.map_or(OwnedValue::Null, |name| text(name)),
                does(key.on_update),
                does(key.on_delete),
                // What `MATCH` says has no effect, as in SQLite.
                text("NONE"),
            ]);
        }
    }
    rows
}

fn function_row(function: &Function) -> Row {
    /// SQLite's marks for one that always gives the same, and one without effects.
    const DETERMINISTIC: i64 = 0x800;
    const INNOCUOUS: i64 = 0x20_0000;
    let same = if function.deterministic {
        DETERMINISTIC
    } else {
        0
    };
    let count = function.most.filter(|most| *most == function.least);
    vec![
        text(function.name),
        truth(true),
        text(match function.kind {
            FunctionKind::Scalar => "s",
            FunctionKind::Aggregate => "a",
            FunctionKind::Window => "w",
        }),
        text("utf8"),
        count.map_or(OwnedValue::Integer(-1), number),
        OwnedValue::Integer(INNOCUOUS | same),
    ]
}

/// The query of the one view that a statement reads.
fn view_query(resolved: &Resolved) -> Option<&Query> {
    let (_, part) = resolved.root()?.parts.first()?;
    let Expr::Column(source, _) = resolved.expr(*part.columns().first()?) else {
        return None;
    };
    match resolved.source(*source).kind {
        SourceKind::Query(query) => Some(resolved.query(query)),
        _ => None,
    }
}

/// The type that the definition of a table gives a column, through queries.
fn declared(resolved: &Resolved, mut expr: ExprId) -> Option<&str> {
    let of = |part: &Part, column: usize| part.columns().get(column).copied();
    // Each step goes to an expression that was made before.
    loop {
        expr = match resolved.expr(expr) {
            Expr::Column(source, column) => match &resolved.source(*source).kind {
                SourceKind::Table(table) => {
                    let name = &*table.columns.get(*column)?.type_name;
                    return Some(name).filter(|name| !name.is_empty());
                }
                SourceKind::Query(query) => of(&resolved.query(*query).parts.last()?.1, *column)?,
                _ => return None,
            },
            Expr::Rowid(_) => return Some("INTEGER"),
            Expr::Subquery(query) => of(&resolved.query(*query).parts.last()?.1, 0)?,
            _ => return None,
        };
    }
}

/// The type of a view's column, by SQLite's rules: that of a table's column it shows, if
/// it still says how its values are compared.
fn view_type(resolved: &Resolved, query: &Query, place: usize) -> Box<str> {
    let columns = query.parts.iter();
    let columns = columns.filter_map(|(_, part)| part.columns().get(place).copied());
    let columns: Vec<ExprId> = columns.collect();
    let mut affinity = columns.iter().find_map(|expr| resolved.affinity(*expr));
    let settled = query.columns.get(place).and_then(|column| column.affinity);
    if columns.len() > 1 && affinity.is_some() {
        affinity = settled.or(Some(Affinity::Blob));
    }
    let first = columns.first().copied();
    if let Some(name) = first.and_then(|expr| declared(resolved, expr))
        && affinity == Some(Affinity::of(name))
    {
        return name.into();
    }
    match affinity {
        None => "",
        Some(Affinity::Blob) => "BLOB",
        Some(Affinity::Text) => "TEXT",
        Some(Affinity::Numeric) => "NUM",
        Some(Affinity::Integer) => "INT",
        Some(Affinity::Real) => "REAL",
    }
    .into()
}

/// A query for all that a view shows, and its text.
pub(crate) fn query_of(view: &View) -> Result<(Parsed, String)> {
    let sql = format!("SELECT * FROM \"{}\"", view.name.replace('"', "\"\""));
    let parsed = parse(&sql, 0, &Options::default())?;
    let parsed = parsed.ok_or_else(|| ErrorKind::Internal("a view".into()))?;
    Ok((parsed, sql))
}
