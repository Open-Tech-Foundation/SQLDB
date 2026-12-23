//! A query whose names are settled: what the planner works on.
//!
//! Like the syntax tree, nodes are in arrays and name each other by number. An
//! expression can have several users: `x` in `SELECT a + b AS x … ORDER BY x` is
//! the node of `a + b`. So walk it by numbers, and visit none twice.

use std::sync::Arc;

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::{Binary, Compound, Exclude, FrameUnit, Literal, Now};

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result, invalid};
use crate::functions::Function;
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
}

/// A statement whose names are settled.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resolved {
    pub(crate) exprs: Vec<Expr>,
    /// Whether a `COLLATE` in an expression counts for all of it.
    pub(crate) collated: Vec<bool>,
    pub(crate) queries: Vec<Query>,
    pub(crate) sources: Vec<Source>,
    pub(crate) root: Option<QueryId>,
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
    Call(&'static Function, Vec<ExprId>),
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

/// Which rows around the current one the function sees.
#[derive(Debug, Clone, PartialEq, Eq)]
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

    /// The type a value prefers. Only columns and casts have one, and what passes
    /// them on.
    #[must_use]
    pub fn affinity(&self, mut expr: ExprId) -> Option<Affinity> {
        let mut coalesced = false;
        let found = loop {
            expr = match self.expr(expr) {
                Expr::Column(source, column) => match &self.source(*source).kind {
                    SourceKind::Table(table) => {
                        break table.columns.get(*column).map(|column| column.affinity);
                    }
                    SourceKind::Query(query) | SourceKind::Recursive(query) => {
                        let column = self.query(*query).columns.get(*column);
                        break column.and_then(|column| column.affinity);
                    }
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
                    return match &self.source(*source).kind {
                        SourceKind::Table(table) => {
                            let column = table.columns.get(*column);
                            match column.and_then(|column| column.collation.as_deref()) {
                                None => Ok(None),
                                Some(name) => collation(name)
                                    .map(Some)
                                    .ok_or_else(|| unknown_collation(name).into()),
                            }
                        }
                        SourceKind::Query(query) | SourceKind::Recursive(query) => {
                            let column = self.query(*query).columns.get(*column);
                            Ok(column.and_then(|column| column.collation))
                        }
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
            Self::Coalesce(values) | Self::Row(values) | Self::Call(_, values) => {
                values.iter().copied().for_each(visit);
            }
            Self::Aggregate(call) | Self::Window(call, _) => {
                call.arguments.iter().copied().for_each(visit);
            }
        }
    }
}
