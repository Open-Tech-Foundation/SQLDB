//! A query whose names are settled: what the planner works on.
//!
//! Like the syntax tree, nodes are in arrays and name each other by number. An
//! expression can have several users: `x` in `SELECT a + b AS x … ORDER BY x` is
//! the node of `a + b`. So walk it by numbers, and visit none twice.

use std::collections::BTreeSet;
use std::sync::Arc;

use otf_sqldb_format::{Collation, PageNumber};
use otf_sqldb_syntax::{Binary, Compound, Conflict, Exclude, FrameUnit, Literal, Now};

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result, invalid};
use crate::functions::Function;
use crate::listing::Listing;
use crate::schema::Trigger;
use crate::table::{Table, same_name};

macro_rules! ids {
    ($($(#[$doc:meta])* $id:ident $array:ident $get:ident $node:ty,)*) => {
        $(
            $(#[$doc])*
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $id(pub(crate) u32);
        )*

        impl Resolved {
            $(
                /// The node of that number.
                ///
                /// # Panics
                ///
                /// If the number is of another, larger statement.
                // Numbers come from the resolver only, never from its input.
                #[allow(clippy::indexing_slicing)]
                #[must_use]
                pub fn $get(&self, id: $id) -> &$node {
                    &self.$array[id.0 as usize]
                }
            )*
        }
    };
}

ids! {
    /// The number of an [`Expr`].
    ExprId exprs expr Expr,
    /// The number of a [`Query`].
    QueryId queries query Query,
    /// The number of a [`Source`].
    SourceId sources source Source,
    /// The number of a [`Write`].
    WriteId writes write Write,
    /// The number of a [`Fired`] trigger.
    FiredId fired trigger Fired,
}

/// A statement whose names are settled.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resolved {
    pub(crate) exprs: Vec<Expr>,
    /// Whether a `COLLATE` in an expression counts for all of it.
    pub(crate) collated: Vec<bool>,
    pub(crate) queries: Vec<Query>,
    pub(crate) sources: Vec<Source>,
    pub(crate) writes: Vec<Write>,
    pub(crate) fired: Vec<Fired>,
    pub(crate) tables: Vec<TableExprs>,
    pub(crate) links: Vec<Link>,
    /// Where the numbers for `AUTOINCREMENT` are, if a table needs that.
    pub(crate) sequence: Option<PageNumber>,
    pub(crate) root: Option<QueryId>,
    pub(crate) root_write: Option<WriteId>,
    pub(crate) names: Vec<Box<str>>,
}

/// An expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A value. `TRUE` and `FALSE` are 1 and 0.
    Literal(Literal),
    /// `CURRENT_DATE` and the like.
    Now(Now),
    /// A parameter, by its number from 1 on.
    Parameter(u32),
    /// A column of a source, by its place there.
    Column(SourceId, usize),
    /// The row number of a source.
    Rowid(SourceId),
    /// The first that is not `NULL`: a `USING` column of a `FULL JOIN`.
    Coalesce(Vec<ExprId>),
    /// `NOT a`
    Not(ExprId),
    /// `~a`
    BitNot(ExprId),
    /// `-a`
    Minus(ExprId),
    /// `+a`, the same value without the affinity of a column.
    Plus(ExprId),
    /// `a + b`. For what compares, see [`Resolved::comparisons`].
    Binary(Binary, ExprId, ExprId),
    /// `a COLLATE name`
    Collate(ExprId, Collation),
    /// `a IS [NOT] NULL`
    #[allow(missing_docs)]
    IsNull { value: ExprId, negated: bool },
    /// `a IS [NOT] TRUE`, or `FALSE`.
    #[allow(missing_docs)]
    IsTruth {
        value: ExprId,
        truth: bool,
        negated: bool,
    },
    /// `a [NOT] BETWEEN b AND c`
    #[allow(missing_docs)]
    Between {
        negated: bool,
        value: ExprId,
        low: ExprId,
        high: ExprId,
    },
    /// `a [NOT] IN (b, c)`. The affinity and collation of `a` count.
    #[allow(missing_docs)]
    InList {
        negated: bool,
        value: ExprId,
        list: Vec<ExprId>,
    },
    /// `a [NOT] IN (SELECT …)`
    #[allow(missing_docs)]
    InQuery {
        negated: bool,
        value: ExprId,
        query: QueryId,
    },
    /// `EXISTS (SELECT …)`
    Exists(QueryId),
    /// `(SELECT …)`: its first row, or `NULL`. With several columns, a row value.
    Subquery(QueryId),
    /// `(a, b)`. Only where rows are compared.
    Row(Vec<ExprId>),
    /// `RAISE(…)`, in a trigger. Without a message for `IGNORE`.
    Raise(Conflict, Option<ExprId>),
    /// `CASE a WHEN b THEN c ELSE d END`
    #[allow(missing_docs)]
    Case {
        value: Option<ExprId>,
        branches: Vec<(ExprId, ExprId)>,
        otherwise: Option<ExprId>,
    },
    /// `CAST(a AS type)`
    Cast(ExprId, Affinity),
    /// A function of its arguments. `a LIKE b` is `like(b, a)`.
    Call(&'static Function, Vec<ExprId>, Fixed),
    /// A function of the rows of a group. Its [`Select`] lists it.
    Aggregate(Box<Aggregate>),
    /// A function of the rows of a window. Its [`Select`] lists it.
    Window(Box<Aggregate>, Box<Window>),
}

/// A call of a function that sees many rows.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Aggregate {
    pub function: &'static Function,
    pub distinct: bool,
    /// None for `count(*)`.
    pub arguments: Vec<ExprId>,
    /// The order in which it sees the rows.
    pub order_by: Vec<Order>,
    /// Only rows where this is true.
    pub filter: Option<ExprId>,
}

/// The window of a function.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Window {
    pub partition_by: Vec<ExprId>,
    pub order_by: Vec<Order>,
    pub frame: Frame,
}

/// Where a function is called whose result must stay the same for the same row. There
/// it may not ask for the time now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fixed {
    /// It may be another each time.
    #[default]
    No,
    /// In a `CHECK`.
    Check,
    /// In a generated column.
    Generated,
    /// In an index, or the condition of one.
    Index,
}

/// Which rows around the current one the function sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: Bound,
    pub end: Bound,
    pub exclude: Exclude,
}

/// One end of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Bound {
    Unbounded,
    Preceding(ExprId),
    CurrentRow,
    Following(ExprId),
}

/// One term of an `ORDER BY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct Order {
    pub key: Key,
    pub descending: bool,
    pub nulls_first: bool,
}

/// What is ordered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A value.
    Expr(ExprId),
    /// A column of the result, of a query with several parts. With the `COLLATE`
    /// it was given.
    Column(usize, Option<Collation>),
}

/// A query.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(missing_docs)]
pub struct Query {
    /// Its parts, each after the first with how it is added to those before.
    pub parts: Vec<(Option<Compound>, Part)>,
    pub order_by: Vec<Order>,
    pub limit: Option<ExprId>,
    pub offset: Option<ExprId>,
    /// The columns of its result.
    pub columns: Vec<QueryColumn>,
    /// Whether it uses rows of a query around it.
    pub correlated: bool,
    /// The first of the parts that read what the query has found so far, by a
    /// [`SourceKind::Recursive`].
    pub recursive: Option<usize>,
    /// What `[NOT] MATERIALIZED` says.
    pub materialized: Option<bool>,
}

/// A column of the result of a query. Its name is in the [`Source`] that reads it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(missing_docs)]
pub struct QueryColumn {
    /// `None` if comparing it changes no other value.
    pub affinity: Option<Affinity>,
    pub collation: Option<Collation>,
}

/// One part of a query.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Rows of values. A window function in one sees only that row.
    Values(Vec<Vec<ExprId>>),
    /// `SELECT …`
    Select(Box<Select>),
}

/// `SELECT`, up to its `ORDER BY`.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(missing_docs)]
pub struct Select {
    pub distinct: bool,
    pub columns: Vec<ExprId>,
    pub from: Vec<Join>,
    pub filter: Option<ExprId>,
    /// Whether it has one row per group. Without `GROUP BY` all rows are one.
    pub grouped: bool,
    pub group_by: Vec<ExprId>,
    pub having: Option<ExprId>,
    /// The [`Expr::Aggregate`]s of its groups, some perhaps deep in subqueries.
    pub aggregates: Vec<ExprId>,
    /// Its [`Expr::Window`]s.
    pub windows: Vec<ExprId>,
}

/// One item after `FROM`, and how it is joined to those before it.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Join {
    /// Keep rows of the left side that match nothing.
    pub left: bool,
    /// Keep rows of the right side that match nothing.
    pub right: bool,
    /// Written `CROSS`, which keeps the order of the tables.
    pub cross: bool,
    pub item: Item,
    /// What must be true of a pair of rows: the `ON`, or a comparison for each
    /// `USING` column.
    pub on: Vec<ExprId>,
}

/// What is joined.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// One source.
    Source(SourceId),
    /// Joins in brackets, which are done first.
    Nested(Vec<Join>),
}

/// Where rows come from.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub struct Source {
    pub kind: SourceKind,
    /// What `INDEXED BY` says: the place of an index in its table, or with
    /// `NOT INDEXED`, none.
    pub indexed: Option<Option<usize>>,
}

/// What kind of rows.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceKind {
    /// Those of a table.
    Table(Arc<Table>),
    /// Those a query finds: a subquery, a view or a common table expression.
    Query(QueryId),
    /// Those the query around it has found last.
    Recursive(QueryId),
    /// What a pragma lists about the schema, for a name if it takes one.
    Listed(Arc<Listing>, Option<ExprId>),
    /// The elements of JSON, or of what the path leads to in it: those of `json_each`,
    /// or all of `json_tree`.
    Json {
        /// Whether also those further inside.
        deep: bool,
        /// The JSON, and the path if there is one.
        given: Vec<ExprId>,
    },
    /// The one row of another source that is being written: `OLD`, `NEW`,
    /// `excluded`, or the row that `RETURNING` shows.
    Row(SourceId),
    /// The same for a trigger, as `old` or `new`. SQLite gives its columns no affinity:
    /// `new.a = '1'` is false for the integer 1.
    Fired(SourceId),
}

/// `INSERT`, `UPDATE` or `DELETE`, in the statement or a trigger.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    /// The table, or a view with a trigger for this.
    pub target: SourceId,
    /// What `OR` says. In a trigger, that of the statement that sets it off goes first.
    pub conflict: Option<Conflict>,
    /// What it does.
    pub kind: WriteKind,
    /// What `RETURNING` shows of each row.
    pub returning: Option<Returning>,
    /// The triggers it can set off.
    pub triggers: Vec<FiredId>,
    /// Those set off by the rows that others replace.
    pub replaced: Vec<FiredId>,
}

/// The results of a statement that writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Returning {
    /// The source that stands for the row.
    pub row: SourceId,
    /// What is shown.
    pub columns: Vec<ExprId>,
    /// The sources from `row` up to this one are read only for the results.
    pub end: SourceId,
}

/// What a [`Write`] does.
#[derive(Debug, Clone, PartialEq)]
#[allow(missing_docs)]
pub enum WriteKind {
    Insert {
        /// Where each value of a row goes. `None` for one that goes nowhere, as
        /// its column stands twice.
        fields: Vec<Option<Field>>,
        /// `None` for one row of defaults.
        rows: Option<QueryId>,
        /// The row to insert: `excluded`.
        row: SourceId,
        upserts: Vec<Upsert>,
    },
    Update {
        set: Vec<Set>,
        /// What it is joined with.
        from: Vec<Join>,
        filter: Option<ExprId>,
    },
    Delete {
        filter: Option<ExprId>,
    },
}

/// A part of a row that is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    /// A column, by its place. Never the one that names the row number.
    Column(usize),
    /// The row number.
    Rowid,
}

/// `SET a = 1`, or `SET (a, b) = (1, 2)`.
#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    /// What the value goes to, or each value of a row. `None` where a later part of
    /// the statement sets it too.
    pub fields: Vec<Option<Field>>,
    /// As wide as `fields`.
    pub value: ExprId,
}

/// `ON CONFLICT …`
#[derive(Debug, Clone, PartialEq)]
pub struct Upsert {
    /// What must be in conflict. `None` for anything.
    pub on: Option<Unique>,
    /// The changes and their condition. `None` for `DO NOTHING`.
    pub update: Option<(Vec<Set>, Option<ExprId>)>,
    /// The triggers that the update can set off.
    pub triggers: Vec<FiredId>,
}

/// What no two rows of a table can share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unique {
    /// The row number.
    Rowid,
    /// The key of an index, by its place in the table.
    Index(usize),
}

/// A trigger that a statement can set off, directly or through others. It is there
/// once for each `OR` that can come from outside.
#[derive(Debug, Clone, PartialEq)]
pub struct Fired {
    /// Its definition.
    pub trigger: Arc<Trigger>,
    /// The row before the change, unless it is new.
    pub old: Option<SourceId>,
    /// The row after it, unless it is removed.
    pub new: Option<SourceId>,
    /// Its `WHEN`.
    pub when: Option<ExprId>,
    /// What it does.
    pub steps: Vec<Step>,
}

/// One statement of a trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A query, whose rows go nowhere.
    Query(QueryId),
    /// Any other.
    Write(WriteId),
}

/// The expressions in the definition of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableExprs {
    /// The table.
    pub table: Arc<Table>,
    /// Stands for the row they are about.
    pub row: SourceId,
    /// For each column, how it is calculated.
    pub generated: Vec<Option<ExprId>>,
    /// For each index, if the statement can write to the table.
    pub indexes: Option<Vec<IndexExprs>>,
    /// The same if it looks for rows of the table, without those that make no sense.
    /// Empty if no index has an expression.
    pub lookups: Vec<Option<IndexExprs>>,
    /// For its values, if the statement can insert or update.
    pub values: Option<ValueExprs>,
}

/// A foreign key that a statement can break or act through.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Link {
    /// The table that has it, and which of its keys it is.
    pub child: Arc<Table>,
    pub key: usize,
    pub parent: Arc<Table>,
    /// The key of the parent that it means.
    pub to: Unique,
    /// For each part of that, the column of the child and of the parent.
    pub columns: Vec<(usize, usize)>,
    /// To go through the child's rows, and a row of the parent.
    pub children: SourceId,
    pub row: SourceId,
    /// The table that this is a row of.
    pub of: SourceId,
    /// What is true of a row that refers to that one.
    pub same: Vec<ExprId>,
    /// Whether it is checked when the transaction ends.
    pub deferred: bool,
    /// Whether there is no parent any more. Then the child stands for it here.
    pub orphan: bool,
    /// Whether rows of the child are inserted or changed so that it has to be
    /// checked.
    pub checked: bool,
    /// Whether rows of the parent can go.
    pub deletes: bool,
    /// Whether their key can change.
    pub updates: bool,
    /// The triggers that rows of the child set off when the key deletes or changes
    /// them, by whether the parent's row goes or gets another key.
    pub on_delete: Vec<FiredId>,
    pub on_update: Vec<FiredId>,
}

/// The expressions of an index.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexExprs {
    /// The parts of its entries.
    pub parts: Vec<ExprId>,
    /// Which rows it holds.
    pub filter: Option<ExprId>,
}

/// The expressions that new values of a table need.
#[derive(Debug, Clone, PartialEq)]
pub struct ValueExprs {
    /// For each column, its default.
    pub defaults: Vec<Option<ExprId>>,
    /// Its checks, in order.
    pub checks: Vec<ExprId>,
}

/// How two values are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    /// What both are changed to first, if anything.
    pub affinity: Option<Affinity>,
    /// How texts compare.
    pub collation: Collation,
}

/// One value, or one of a row.
#[derive(Debug, Clone, Copy)]
struct Side {
    affinity: Option<Affinity>,
    collation: Option<Collation>,
    /// Whether the collation was written with `COLLATE`.
    explicit: bool,
}

pub(crate) fn collation(name: &str) -> Option<Collation> {
    [
        ("BINARY", Collation::Binary),
        ("NOCASE", Collation::NoCase),
        ("RTRIM", Collation::RTrim),
    ]
    .iter()
    .find(|(known, _)| same_name(known, name))
    .map(|(_, collation)| *collation)
}

impl Resolved {
    /// The query that is the statement.
    #[must_use]
    pub fn root(&self) -> Option<&Query> {
        self.root.map(|id| self.query(id))
    }

    /// The statement, if it is one that writes.
    #[must_use]
    pub fn root_write(&self) -> Option<&Write> {
        self.root_write.map(|id| self.write(id))
    }

    /// All that writes in it: itself, and the statements of triggers.
    #[must_use]
    pub fn writes(&self) -> &[Write] {
        &self.writes
    }

    /// The triggers it can set off, directly or through others.
    #[must_use]
    pub fn triggers(&self) -> &[Fired] {
        &self.fired
    }

    /// The expressions of the tables that it writes to, or whose generated columns
    /// it may read.
    #[must_use]
    pub fn tables(&self) -> &[TableExprs] {
        &self.tables
    }

    /// All expressions in it. They refer to each other by their place.
    #[must_use]
    pub fn exprs(&self) -> &[Expr] {
        &self.exprs
    }

    /// All queries in it: itself, subqueries, and those of views.
    #[must_use]
    pub fn queries(&self) -> &[Query] {
        &self.queries
    }

    /// The names of the columns of the result.
    #[must_use]
    pub fn names(&self) -> &[Box<str>] {
        &self.names
    }

    /// How many values an expression has. Only a row has more than one.
    #[must_use]
    pub fn width(&self, expr: ExprId) -> usize {
        match self.expr(expr) {
            Expr::Row(values) => values.len(),
            Expr::Subquery(query) => self.query(*query).columns.len(),
            _ => 1,
        }
    }

    /// What the rows of a source are. That of one row is that of its source.
    fn kind(&self, source: SourceId) -> &SourceKind {
        match &self.source(source).kind {
            SourceKind::Row(of) | SourceKind::Fired(of) => &self.source(*of).kind,
            kind => kind,
        }
    }

    /// The type a value prefers. Only columns and casts have one, and what passes
    /// them on.
    #[must_use]
    pub fn affinity(&self, mut expr: ExprId) -> Option<Affinity> {
        let mut coalesced = false;
        let found = loop {
            expr = match self.expr(expr) {
                Expr::Column(source, column) => match self.kind(*source) {
                    SourceKind::Table(table)
                        if matches!(self.source(*source).kind, SourceKind::Fired(_)) =>
                    {
                        let numbered = table.rowid_column == Some(*column);
                        break numbered.then_some(Affinity::Integer);
                    }
                    SourceKind::Table(table) => {
                        break table.columns.get(*column).map(|column| column.affinity);
                    }
                    SourceKind::Query(_)
                        if matches!(self.source(*source).kind, SourceKind::Fired(_)) =>
                    {
                        break None;
                    }
                    SourceKind::Query(query) | SourceKind::Recursive(query) => {
                        let column = self.query(*query).columns.get(*column);
                        break column.and_then(|column| column.affinity);
                    }
                    SourceKind::Listed(..) | SourceKind::Json { .. } => break Some(Affinity::Blob),
                    SourceKind::Row(_) | SourceKind::Fired(_) => break None,
                },
                Expr::Rowid(_) => break Some(Affinity::Integer),
                Expr::Cast(_, affinity) => break Some(*affinity),
                Expr::Collate(value, _) => *value,
                Expr::Row(values) => match values.first() {
                    Some(value) => *value,
                    None => break None,
                },
                Expr::Coalesce(values) => match values.first() {
                    Some(value) => {
                        coalesced = true;
                        *value
                    }
                    None => break None,
                },
                // Of a query with several parts, SQLite asks the last.
                Expr::Subquery(query) => match self.result(self.query(*query), 0) {
                    Some(value) => value,
                    None => break None,
                },
                _ => break None,
            };
        };
        match found {
            // The value may be one of another column, so need not be real.
            Some(Affinity::Real) if coalesced => Some(Affinity::Numeric),
            found => found,
        }
    }

    /// A column of the last part of a query.
    fn result(&self, query: &Query, column: usize) -> Option<ExprId> {
        query.parts.last()?.1.columns().get(column).copied()
    }

    /// How the texts of an expression compare, if it says.
    ///
    /// # Errors
    ///
    /// When a column has a collation that does not exist.
    pub fn collation(&self, mut expr: ExprId) -> Result<Option<Collation>> {
        loop {
            expr = match self.expr(expr) {
                Expr::Collate(_, collation) => return Ok(Some(*collation)),
                Expr::Column(source, column) => {
                    return match self.kind(*source) {
                        SourceKind::Table(table) => {
                            let column = table.columns.get(*column);
                            match column.and_then(|column| column.collation.as_deref()) {
                                // It has one all the same, before that of the other side.
                                None => Ok(Some(Collation::Binary)),
                                Some(name) => collation(name)
                                    .map(Some)
                                    .ok_or_else(|| unknown_collation(name).into()),
                            }
                        }
                        SourceKind::Query(query) | SourceKind::Recursive(query) => {
                            let column = self.query(*query).columns.get(*column);
                            let own = column.and_then(|column| column.collation);
                            Ok(Some(own.unwrap_or_default()))
                        }
                        SourceKind::Listed(..) | SourceKind::Json { .. } => {
                            Ok(Some(Collation::Binary))
                        }
                        SourceKind::Row(_) | SourceKind::Fired(_) => Ok(None),
                    };
                }
                Expr::Cast(value, _) | Expr::Plus(value) => *value,
                Expr::Row(values) | Expr::Coalesce(values) => match values.first() {
                    Some(value) => *value,
                    None => return Ok(None),
                },
                other => match self.collated_child(other) {
                    Some(child) => child,
                    None => return Ok(None),
                },
            }
        }
    }

    fn is_collated(&self, expr: ExprId) -> bool {
        self.collated.get(expr.0 as usize) == Some(&true)
    }

    /// The first value below that has a `COLLATE`.
    pub(crate) fn collated_child(&self, expr: &Expr) -> Option<ExprId> {
        let mut found = None;
        expr.values(&mut |value| {
            if found.is_none() && self.is_collated(value) {
                found = Some(value);
            }
        });
        found
    }

    fn side(&self, expr: ExprId) -> Result<Side> {
        Ok(Side {
            affinity: self.affinity(expr),
            collation: self.collation(expr)?,
            explicit: self.is_collated(expr),
        })
    }

    fn sides(&self, expr: ExprId) -> Result<Vec<Side>> {
        match self.expr(expr) {
            Expr::Row(values) => values.iter().map(|value| self.side(*value)).collect(),
            Expr::Subquery(query) if self.query(*query).columns.len() > 1 => {
                let query = self.query(*query);
                (0..query.columns.len())
                    .filter_map(|column| self.result(query, column))
                    .map(|value| self.side(value))
                    .collect()
            }
            _ => Ok(vec![self.side(expr)?]),
        }
    }

    /// How two values are compared, or each pair of two rows.
    ///
    /// # Errors
    ///
    /// When a column has a collation that does not exist, or the rows differ in
    /// size.
    pub fn comparisons(&self, left: ExprId, right: ExprId) -> Result<Vec<Comparison>> {
        let (left, right) = (self.sides(left)?, self.sides(right)?);
        if left.len() != right.len() {
            return Err(invalid("row value misused"));
        }
        Ok(left
            .iter()
            .zip(&right)
            .map(|(left, right)| left.against(right))
            .collect())
    }
}

/// What a walk has still to visit.
#[derive(Default)]
struct Left<'a> {
    exprs: Vec<ExprId>,
    queries: Vec<QueryId>,
    joins: Vec<&'a [Join]>,
}

impl Left<'_> {
    fn order(&mut self, order: &[Order]) {
        self.exprs
            .extend(order.iter().filter_map(|order| match order.key {
                Key::Expr(expr) => Some(expr),
                Key::Column(..) => None,
            }));
    }
}

/// What a walk came to.
pub(crate) struct Met {
    pub queries: BTreeSet<QueryId>,
    pub sources: Vec<SourceId>,
}

impl Resolved {
    /// Visits expressions and all in them, also in their queries, each once. What is
    /// in one for which `visit` returns `false` is left out.
    pub(crate) fn walk(
        &self,
        exprs: Vec<ExprId>,
        queries: Vec<QueryId>,
        visit: &mut dyn FnMut(ExprId, &Expr) -> bool,
    ) {
        let left = Left {
            exprs,
            queries,
            joins: Vec::new(),
        };
        self.walk_from(left, visit);
    }

    /// The queries in what a statement that writes says itself, and the sources of
    /// their rows. Without `shown`, not those of `RETURNING`.
    pub(crate) fn within_write(&self, id: WriteId, shown: bool) -> Met {
        let write = self.write(id);
        let mut left = Left {
            exprs: Vec::new(),
            queries: Vec::new(),
            joins: Vec::new(),
        };
        match &write.kind {
            WriteKind::Insert { rows, upserts, .. } => {
                left.queries.extend(rows);
                for (set, filter) in upserts.iter().filter_map(|own| own.update.as_ref()) {
                    left.exprs.extend(set.iter().map(|set| set.value));
                    left.exprs.extend(filter);
                }
            }
            WriteKind::Update { set, from, filter } => {
                left.exprs.extend(set.iter().map(|set| set.value));
                left.exprs.extend(filter);
                left.joins.push(from);
            }
            WriteKind::Delete { filter } => left.exprs.extend(filter),
        }
        if let (true, Some(returning)) = (shown, &write.returning) {
            left.exprs.extend(&returning.columns);
        }
        self.walk_from(left, &mut |_, _| true)
    }

    /// The same for a query, and for an expression.
    pub(crate) fn within(&self, exprs: Vec<ExprId>, queries: Vec<QueryId>) -> Met {
        let left = Left {
            exprs,
            queries,
            joins: Vec::new(),
        };
        self.walk_from(left, &mut |_, _| true)
    }

    fn walk_from<'r>(
        &'r self,
        mut left: Left<'r>,
        visit: &mut dyn FnMut(ExprId, &Expr) -> bool,
    ) -> Met {
        let mut seen = (BTreeSet::new(), BTreeSet::new());
        let mut sources = Vec::new();
        loop {
            if let Some(id) = left.exprs.pop() {
                let expr = self.expr(id);
                if !seen.0.insert(id) || !visit(id, expr) {
                    continue;
                }
                expr.values(&mut |value| left.exprs.push(value));
                match expr {
                    Expr::InQuery { query, .. } | Expr::Exists(query) | Expr::Subquery(query) => {
                        left.queries.push(*query);
                    }
                    Expr::Aggregate(call) | Expr::Window(call, _) => {
                        left.exprs.extend(call.filter);
                        left.order(&call.order_by);
                    }
                    _ => {}
                }
                if let Expr::Window(_, window) = expr {
                    left.exprs.extend(&window.partition_by);
                    left.order(&window.order_by);
                    for bound in [window.frame.start, window.frame.end] {
                        if let Bound::Preceding(expr) | Bound::Following(expr) = bound {
                            left.exprs.push(expr);
                        }
                    }
                }
            } else if let Some(joins) = left.joins.pop() {
                for join in joins {
                    left.exprs.extend(&join.on);
                    match &join.item {
                        Item::Nested(joins) => left.joins.push(joins),
                        Item::Source(source) => {
                            sources.push(*source);
                            match &self.source(*source).kind {
                                SourceKind::Query(query) => left.queries.push(*query),
                                SourceKind::Listed(_, name) => left.exprs.extend(name),
                                SourceKind::Json { given, .. } => left.exprs.extend(given),
                                _ => {}
                            }
                        }
                    }
                }
            } else if let Some(id) = left.queries.pop() {
                if !seen.1.insert(id) {
                    continue;
                }
                let query = self.query(id);
                left.exprs.extend(query.limit.iter().chain(&query.offset));
                left.order(&query.order_by);
                for (_, part) in &query.parts {
                    match part {
                        Part::Values(rows) => left.exprs.extend(rows.iter().flatten()),
                        Part::Select(select) => {
                            left.joins.push(&select.from);
                            let own = select.columns.iter().chain(&select.filter);
                            let own = own.chain(&select.group_by).chain(&select.having);
                            left.exprs.extend(own);
                        }
                    }
                }
            } else {
                return Met {
                    queries: seen.1,
                    sources,
                };
            }
        }
    }

    /// The sources whose rows expressions and queries use, their own included.
    pub(crate) fn uses(&self, exprs: Vec<ExprId>, queries: Vec<QueryId>) -> BTreeSet<SourceId> {
        let mut found = BTreeSet::new();
        self.walk(exprs, queries, &mut |_, expr| {
            if let Expr::Column(source, _) | Expr::Rowid(source) = expr {
                found.insert(*source);
            }
            true
        });
        found
    }

    /// How `IN` compares a value, or each of a row, with the columns of a query.
    pub(crate) fn members(&self, value: ExprId, query: QueryId) -> Result<Vec<Comparison>> {
        let query = self.query(query);
        let own = self.sides(value)?;
        if own.len() != query.columns.len() {
            return Err(invalid("row value misused"));
        }
        own.iter()
            .enumerate()
            .map(|(place, side)| {
                let other = self.result(query, place).map(|other| self.side(other));
                let other = other.ok_or_else(|| invalid("row value misused"))??;
                Ok(side.against(&other))
            })
            .collect()
    }
}

pub(crate) fn unknown_collation(name: &str) -> ErrorKind {
    ErrorKind::NoSuch {
        what: "collation",
        name: name.to_owned(),
    }
}

impl Side {
    /// SQLite's rules: a number beats a text, a `COLLATE` beats a column's own
    /// collation, and the left side beats the right.
    fn against(&self, other: &Self) -> Comparison {
        let number = |affinity| !matches!(affinity, Affinity::Blob | Affinity::Text);
        let affinity = match (self.affinity, other.affinity) {
            (Some(left), Some(right)) => {
                (number(left) || number(right)).then_some(Affinity::Numeric)
            }
            (Some(one), None) | (None, Some(one)) => Some(one),
            (None, None) => None,
        };
        let collation = if other.explicit && !self.explicit {
            other.collation
        } else {
            self.collation.or(other.collation)
        };
        Comparison {
            affinity: affinity.filter(|affinity| *affinity != Affinity::Blob),
            collation: collation.unwrap_or_default(),
        }
    }
}

impl Part {
    /// The columns of its result. Those of its last row, if it is `VALUES`.
    #[must_use]
    pub fn columns(&self) -> &[ExprId] {
        match self {
            Self::Values(rows) => rows.last().map(Vec::as_slice).unwrap_or_default(),
            Self::Select(select) => &select.columns,
        }
    }
}

impl Expr {
    /// Calls `visit` with each value it is made from, in SQLite's order. Not with
    /// what orders or filters the rows of an aggregate, nor with queries.
    pub fn values(&self, visit: &mut impl FnMut(ExprId)) {
        match self {
            Self::Literal(_)
            | Self::Now(_)
            | Self::Parameter(_)
            | Self::Column(..)
            | Self::Rowid(_)
            | Self::Exists(_)
            | Self::Subquery(_) => {}
            Self::Not(value)
            | Self::BitNot(value)
            | Self::Minus(value)
            | Self::Plus(value)
            | Self::Collate(value, _)
            | Self::IsNull { value, .. }
            | Self::IsTruth { value, .. }
            | Self::InQuery { value, .. }
            | Self::Cast(value, _) => visit(*value),
            Self::Binary(_, left, right) => {
                visit(*left);
                visit(*right);
            }
            Self::Between {
                value, low, high, ..
            } => [*value, *low, *high].into_iter().for_each(visit),
            Self::InList { value, list, .. } => {
                visit(*value);
                list.iter().copied().for_each(visit);
            }
            Self::Case {
                value,
                branches,
                otherwise,
            } => {
                value.iter().copied().for_each(&mut *visit);
                for (when, then) in branches {
                    visit(*when);
                    visit(*then);
                }
                otherwise.iter().copied().for_each(visit);
            }
            Self::Coalesce(values) | Self::Row(values) | Self::Call(_, values, _) => {
                values.iter().copied().for_each(visit);
            }
            Self::Raise(_, message) => message.iter().copied().for_each(visit),
            Self::Aggregate(call) | Self::Window(call, _) => {
                call.arguments.iter().copied().for_each(visit);
            }
        }
    }
}
