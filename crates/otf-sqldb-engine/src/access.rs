//! Which rows of a table to look at: all of them, or only those that a condition
//! leaves, found by row number or in an index.
//!
//! The whole condition is still asked of each row that is found. So what is chosen
//! here must never leave out a row that belongs to the result, and may well find
//! some that do not.

use std::collections::{BTreeMap, BTreeSet};

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::{Binary, Literal};

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result, invalid};
use crate::resolved::{
    Comparison, Expr, ExprId, IndexExprs, QueryId, Resolved, SourceId, collation,
};
use crate::sort::SortOrder;
use crate::table::{Index, Indexed, Origin, Table};

/// What the planner may do. All of it changes only how fast a result is found, so
/// this is for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Planner {
    /// Look rows up by number or in an index, rather than read all of a table, and
    /// join tables in another order than the written one. The others need this.
    pub lookups: bool,
    /// Read an index alone if it has all that is needed.
    pub covering: bool,
    /// Find groups, and rows that repeat, by the order the rows come in.
    pub grouping: bool,
    /// Count the rows of a table by its pages.
    pub counting: bool,
    /// Use indexes of expressions, and those of only some rows.
    pub expressions: bool,
    /// Use an index for each side of an `OR`.
    pub either: bool,
    /// Make an index for a table that a join asks for rows again and again.
    pub automatic: bool,
}

impl Planner {
    /// Goes through whole tables as they are written, and does nothing else.
    pub const PLAIN: Self = Self {
        lookups: false,
        covering: false,
        grouping: false,
        counting: false,
        expressions: false,
        either: false,
        automatic: false,
    };
    /// Does all it can.
    pub const FULL: Self = Self {
        lookups: true,
        covering: true,
        grouping: true,
        counting: true,
        expressions: true,
        either: true,
        automatic: true,
    };
}

impl Default for Planner {
    fn default() -> Self {
        Self::FULL
    }
}

/// How to go through a table: in the order of an index, or without one by row
/// number.
#[derive(Debug, Default)]
pub(crate) struct Access<'a> {
    /// Its place in the table.
    pub index: Option<usize>,
    /// What the first parts of its key must equal.
    pub equal: Vec<Equal<'a>>,
    /// The least and the greatest value of the part after them.
    pub low: Option<Edge>,
    pub high: Option<Edge>,
    /// Whether the rows come in the order that was wanted, and for that from the last
    /// to the first.
    pub sorted: bool,
    pub back: bool,
    /// Whether the index has all that is used of the table.
    pub covering: bool,
    /// Instead of all this, several ways that together find all rows.
    pub either: Vec<Self>,
    /// Instead of all this, the columns that an index made for the statement has, and
    /// what they must equal.
    pub made: Vec<(usize, Collation, Equal<'a>)>,
    /// What it costs to find them, what that costs once, and how many they may be.
    pub cost: u64,
    pub once: u64,
    pub rows: u64,
}

impl Access<'_> {
    /// Whether it leaves out rows.
    fn narrows(&self) -> bool {
        !self.equal.is_empty() || self.low.is_some() || self.high.is_some()
    }
}

/// The columns that a statement uses of each source, and `None` for the row number. The
/// tables it writes to are not here.
pub(crate) type Used = BTreeMap<SourceId, BTreeSet<Option<usize>>>;

/// Which columns are used, wherever that is.
pub(crate) fn used(resolved: &Resolved) -> Used {
    let mut used = Used::new();
    for source in (0..).map(SourceId).take(resolved.sources.len()) {
        used.insert(source, BTreeSet::new());
    }
    for expr in &resolved.exprs {
        let (source, column) = match expr {
            Expr::Column(source, column) => (source, Some(*column)),
            Expr::Rowid(source) => (source, None),
            _ => continue,
        };
        if let Some(own) = used.get_mut(source) {
            own.insert(column);
        }
    }
    for write in &resolved.writes {
        used.remove(&write.target);
    }
    used
}

/// What is known where the rows of a source are looked for.
pub(crate) struct Known<'k> {
    /// The sources that have no row yet.
    pub unbound: &'k BTreeSet<SourceId>,
    /// Which sources a query uses.
    pub uses: &'k dyn Fn(QueryId) -> std::rc::Rc<BTreeSet<SourceId>>,
    pub used: &'k Used,
}

impl Known<'_> {
    fn has(&self, query: QueryId) -> bool {
        (self.uses)(query).is_disjoint(self.unbound)
    }
}

/// What a part of a key must equal.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Equal<'a> {
    /// `NULL`, for `IS NULL`.
    Null,
    /// A value. Only for `IS` can it be `NULL`.
    One {
        value: ExprId,
        affinity: Option<Affinity>,
        nulls: bool,
    },
    /// One of these.
    Any {
        values: &'a [ExprId],
        affinity: Option<Affinity>,
    },
    /// One that a query finds, asked for with this value before `IN`.
    Query(QueryId, ExprId),
}

/// One end of a range.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Edge {
    pub value: ExprId,
    /// What a text or a number is changed to before it is compared.
    pub affinity: Option<Affinity>,
    /// Whether the value itself is outside.
    pub exclusive: bool,
}

/// What an index can be asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Column(usize),
    Rowid,
    /// The first of the indexed expressions that are the same.
    Expr(ExprId),
}

/// A table of which rows are looked for, and what its indexes are about.
#[derive(Clone, Copy)]
pub(crate) struct Place<'a> {
    pub resolved: &'a Resolved,
    pub source: SourceId,
    pub table: &'a Table,
    /// What stands for a row in the definition of the table.
    row: Option<SourceId>,
    indexes: &'a [Option<IndexExprs>],
}

impl<'a> Place<'a> {
    pub(crate) fn new(
        resolved: &'a Resolved,
        source: SourceId,
        table: &'a Table,
        planner: Planner,
    ) -> Self {
        let mut tables = resolved.tables().iter();
        let own = tables.find(|own| own.table.name == table.name);
        let own = own.filter(|_| planner.expressions);
        Self {
            resolved,
            source,
            table,
            row: own.map(|own| own.row),
            indexes: own.map_or(&[], |own| &own.lookups),
        }
    }

    fn index(&self, place: usize) -> Option<&'a IndexExprs> {
        self.indexes.get(place)?.as_ref()
    }

    /// The column that an expression is, or what an index has of it.
    fn target(&self, mut expr: ExprId) -> Option<Target> {
        loop {
            expr = match self.resolved.expr(expr) {
                Expr::Collate(inner, _) => *inner,
                Expr::Rowid(of) if *of == self.source => return Some(Target::Rowid),
                Expr::Column(of, column) if *of == self.source => {
                    return Some(if self.table.rowid_column == Some(*column) {
                        Target::Rowid
                    } else {
                        Target::Column(*column)
                    });
                }
                Expr::Literal(_) | Expr::Parameter(_) | Expr::Column(..) | Expr::Rowid(_) => {
                    return None;
                }
                _ => return self.indexed(expr),
            }
        }
    }

    /// The first part of an index that is this expression.
    fn indexed(&self, expr: ExprId) -> Option<Target> {
        for (place, index) in self.table.indexes.iter().enumerate() {
            let Some(own) = self.index(place) else {
                continue;
            };
            for (part, own) in index.parts.iter().zip(&own.parts) {
                let own = plain(self.resolved, *own);
                if matches!(part.value, Indexed::Expr(_)) && self.alike(own, expr) {
                    return Some(Target::Expr(own));
                }
            }
        }
        None
    }

    /// Whether an expression in the definition of the table is the same as one in the
    /// statement, written in the same way. Either can also be another one of the
    /// definition.
    fn alike(&self, own: ExprId, other: ExprId) -> bool {
        let is_row = |source: &SourceId| *source == self.source || Some(*source) == self.row;
        let mut left = vec![(own, other)];
        while let Some((own, other)) = left.pop() {
            if own == other {
                continue;
            }
            let (one, two) = (self.resolved.expr(own), self.resolved.expr(other));
            let same = match (one, two) {
                (Expr::Literal(one), Expr::Literal(two)) => one == two,
                (Expr::Column(row, one), Expr::Column(of, two)) => {
                    one == two && is_row(row) && is_row(of)
                }
                (Expr::Rowid(row), Expr::Rowid(of)) => is_row(row) && is_row(of),
                (Expr::Binary(one, ..), Expr::Binary(two, ..)) => one == two,
                (Expr::Collate(_, one), Expr::Collate(_, two)) => one == two,
                (Expr::Cast(_, one), Expr::Cast(_, two)) => one == two,
                (Expr::IsNull { negated: one, .. }, Expr::IsNull { negated: two, .. })
                | (Expr::Between { negated: one, .. }, Expr::Between { negated: two, .. }) => {
                    one == two
                }
                (
                    Expr::InList {
                        negated: one,
                        list: first,
                        ..
                    },
                    Expr::InList {
                        negated: two,
                        list: second,
                        ..
                    },
                ) => one == two && first.len() == second.len(),
                (
                    Expr::IsTruth {
                        truth: one,
                        negated: first,
                        ..
                    },
                    Expr::IsTruth {
                        truth: two,
                        negated: second,
                        ..
                    },
                ) => (one, first) == (two, second),
                (
                    Expr::Case {
                        value: one,
                        branches: first,
                        otherwise: rest,
                    },
                    Expr::Case {
                        value: two,
                        branches: second,
                        otherwise: other,
                    },
                ) => {
                    one.is_some() == two.is_some()
                        && first.len() == second.len()
                        && rest.is_some() == other.is_some()
                }
                (Expr::Call(one, first, _), Expr::Call(two, second, _)) => {
                    one.name == two.name && first.len() == second.len()
                }
                (Expr::Not(_), Expr::Not(_))
                | (Expr::BitNot(_), Expr::BitNot(_))
                | (Expr::Minus(_), Expr::Minus(_))
                | (Expr::Plus(_), Expr::Plus(_)) => true,
                _ => false,
            };
            if !same {
                return false;
            }
            let (mut ones, mut twos) = (Vec::new(), Vec::new());
            one.values(&mut |value| ones.push(value));
            two.values(&mut |value| twos.push(value));
            if ones.len() != twos.len() {
                return false;
            }
            left.extend(ones.into_iter().zip(twos));
        }
        true
    }

    /// Whether every row for which all `conditions` are true is in an index with this
    /// filter.
    fn implies(&self, conditions: &[ExprId], filter: ExprId) -> bool {
        let conditions = conjuncts(self.resolved, conditions);
        let holds = |own: ExprId| {
            conditions.iter().any(|condition| {
                let value = self.wants_a_value(own);
                self.alike(own, *condition)
                    || value.is_some_and(|value| self.not_null(*condition, value))
            })
        };
        let parts = conjuncts(self.resolved, &[filter]);
        parts.into_iter().all(|own| match self.resolved.expr(own) {
            Expr::Binary(Binary::Or, one, two) => holds(own) || holds(*one) || holds(*two),
            _ => holds(own),
        })
    }

    /// What must not be `NULL` for this to be true, which demands nothing else.
    fn wants_a_value(&self, expr: ExprId) -> Option<ExprId> {
        let resolved = self.resolved;
        let null = |expr: &ExprId| *resolved.expr(*expr) == Expr::Literal(Literal::Null);
        match resolved.expr(expr) {
            Expr::IsNull {
                value,
                negated: true,
            } => Some(*value),
            Expr::Binary(Binary::IsNot, value, other) if null(other) => Some(*value),
            _ => None,
        }
    }

    /// Whether a condition cannot be true if this value of a row is `NULL`.
    fn not_null(&self, condition: ExprId, own: ExprId) -> bool {
        let is = |value: &ExprId| self.alike(own, plain(self.resolved, *value));
        if self
            .wants_a_value(condition)
            .is_some_and(|value| is(&value))
        {
            return true;
        }
        match self.resolved.expr(condition) {
            Expr::Binary(
                Binary::Equal
                | Binary::NotEqual
                | Binary::Less
                | Binary::LessEqual
                | Binary::Greater
                | Binary::GreaterEqual,
                one,
                two,
            ) => is(one) || is(two),
            Expr::Between {
                negated: false,
                value,
                ..
            }
            | Expr::InList {
                negated: false,
                value,
                ..
            }
            | Expr::InQuery {
                negated: false,
                value,
                ..
            } => is(value),
            _ => false,
        }
    }
}

/// An expression without the collations around it.
fn plain(resolved: &Resolved, mut expr: ExprId) -> ExprId {
    while let Expr::Collate(inner, _) = resolved.expr(expr) {
        expr = *inner;
    }
    expr
}

/// What must all be true for these to be true.
fn conjuncts(resolved: &Resolved, conditions: &[ExprId]) -> Vec<ExprId> {
    let mut left: Vec<_> = conditions.iter().rev().copied().collect();
    let mut found = Vec::new();
    while let Some(expr) = left.pop() {
        match resolved.expr(expr) {
            Expr::Binary(Binary::And, one, two) => left.extend([*two, *one]),
            Expr::Call(function, arguments, _)
                if matches!(function.name, "likely" | "unlikely" | "likelihood") =>
            {
                left.extend(arguments.first());
            }
            _ => found.push(expr),
        }
    }
    found
}

/// A condition on one column that must hold for every row of the result.
struct Term<'a> {
    target: Target,
    /// How it compares, unless it asks for `NULL`.
    how: Option<Comparison>,
    test: Test<'a>,
}

#[derive(Clone, Copy)]
enum Test<'a> {
    Equal(Equal<'a>),
    Low(Edge),
    High(Edge),
}

/// How many rows a table is taken to have.
pub(crate) const ROWS: u64 = 1 << 20;
/// What it costs to read a row of a table after the one before it, and an entry of an
/// index, which is shorter.
pub(crate) const ROW: u64 = 4;
const ENTRY: u64 = 3;
/// What it costs to go to a place in a tree.
const SEEK: u64 = 10 * ROW;
/// What a row found through an index costs, with the way to it in the table.
const THROUGH: u64 = 3 * ROW;

/// How many rows a query after `IN` is taken to find.
const MEMBERS: u64 = 25;
/// What sorting a row costs.
const SORT: u64 = 4 * ROW;

/// The order that rows should come in, by columns of one table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted {
    target: Target,
    order: SortOrder,
    /// Whether it is enough that equal values follow each other.
    together: bool,
}

/// What of an `ORDER BY` an index can do, or `None` if it holds more than columns of
/// this table. If `together`, equal rows only have to follow each other.
pub(crate) fn wanted(
    place: &Place<'_>,
    order_by: &[(ExprId, SortOrder)],
    together: bool,
    known: &Known<'_>,
) -> Option<Vec<Wanted>> {
    let mut wanted = Vec::new();
    for (expr, order) in order_by {
        if constant(place.resolved, *expr, known) {
            continue;
        }
        let target = place.target(*expr)?;
        wanted.push(Wanted {
            target,
            order: *order,
            together,
        });
    }
    Some(wanted)
}

/// A part of a key.
#[derive(Clone, Copy)]
struct Part {
    target: Target,
    /// `None` for one that is not known.
    collation: Option<Collation>,
    descending: bool,
}

/// An index, or the table itself, and what is asked of it.
struct Candidate<'c, 'a> {
    index: Option<usize>,
    parts: &'c [Part],
    /// How many of the parts are there only once.
    unique: Option<usize>,
    /// What a row costs.
    each: u64,
    /// Whether to use it even if it finds no fewer rows.
    whole: bool,
    covering: bool,
    /// Whether it has only some rows.
    partial: bool,
    of: &'c Place<'a>,
    terms: &'c [Term<'a>],
    wanted: Option<&'c [Wanted]>,
}

/// Chooses how to find the rows of a source for which all `conditions` are true. If
/// `wanted` says so, they should come in that order. That will be done so many `times`.
pub(crate) fn choose<'a>(
    of: &Place<'a>,
    conditions: &[ExprId],
    wanted: Option<&[Wanted]>,
    planner: Planner,
    known: &Known<'_>,
    times: u64,
) -> Result<Access<'a>> {
    let best = single(of, conditions, conditions, wanted, planner, known)?;
    let source = of.resolved.source(of.source);
    if !planner.lookups || source.indexed.is_some() || of.table.without_rowid() {
        return Ok(best);
    }
    let mut best = best;
    if planner.either {
        for condition in conjuncts(of.resolved, conditions) {
            if let Some(access) = either(of, condition, conditions, wanted, planner, known)?
                && access.cost < best.cost
            {
                best = access;
            }
        }
    }
    // More make no difference, and must not be too many to count with.
    let times = times.min(1 << 20);
    if planner.automatic && times > 1 && !best.narrows() && best.either.is_empty() {
        let made = made(of, conditions, known)?;
        let once = ROWS.saturating_mul(SORT);
        let cost = SEEK.saturating_add(MATCHES.saturating_mul(THROUGH));
        if !made.is_empty()
            && once.saturating_add(cost.saturating_mul(times)) < best.cost.saturating_mul(times)
        {
            return Ok(Access {
                made,
                cost,
                once,
                rows: MATCHES,
                sorted: wanted.is_some_and(<[_]>::is_empty),
                ..Access::default()
            });
        }
    }
    Ok(best)
}

/// How many rows are taken to have a value.
const MATCHES: u64 = 10;
/// More sides of an `OR` than this are not looked up one by one.
const SIDES: usize = 64;

/// The ways to find rows for each side of an `OR`, if there is one for all.
fn either<'a>(
    of: &Place<'a>,
    condition: ExprId,
    conditions: &[ExprId],
    wanted: Option<&[Wanted]>,
    planner: Planner,
    known: &Known<'_>,
) -> Result<Option<Access<'a>>> {
    let (mut left, mut sides) = (vec![condition], Vec::new());
    while let Some(expr) = left.pop() {
        match of.resolved.expr(expr) {
            Expr::Binary(Binary::Or, one, two) => left.extend([*two, *one]),
            _ => sides.push(expr),
        }
        if left.len().saturating_add(sides.len()) > SIDES {
            return Ok(None);
        }
    }
    if sides.len() < 2 {
        return Ok(None);
    }
    let mut all = Access {
        sorted: wanted.is_some_and(<[_]>::is_empty),
        ..Access::default()
    };
    for side in sides {
        let true_here: Vec<_> = conditions.iter().copied().chain([side]).collect();
        let access = single(of, &[side], &true_here, None, planner, known)?;
        if !access.narrows() {
            return Ok(None);
        }
        all.cost = all.cost.saturating_add(access.cost);
        all.rows = all.rows.saturating_add(access.rows);
        all.either.push(access);
    }
    let sort = match wanted {
        Some([_, ..]) => SORT,
        _ => 0,
    };
    all.cost = all.cost.saturating_add(all.rows.saturating_mul(sort));
    Ok(Some(all))
}

/// The columns that must equal something, for an index to be made.
fn made<'a>(
    of: &Place<'a>,
    conditions: &[ExprId],
    known: &Known<'_>,
) -> Result<Vec<(usize, Collation, Equal<'a>)>> {
    let mut made: Vec<(usize, Collation, Equal<'a>)> = Vec::new();
    for term in terms(of, conditions, known)? {
        let (Target::Column(column), Test::Equal(equal)) = (term.target, term.test) else {
            continue;
        };
        let own = of.table.columns.get(column);
        let stored = own.is_some_and(|own| own.generated.is_none());
        let single = matches!(equal, Equal::Null | Equal::One { .. });
        let collation = term.how.map_or(Collation::Binary, |how| how.collation);
        let part = Part {
            target: term.target,
            collation: Some(collation),
            descending: false,
        };
        if stored
            && single
            && term.fits(part, of)
            && made.iter().all(|(other, ..)| *other != column)
        {
            made.push((column, collation, equal));
        }
    }
    Ok(made)
}

/// Chooses one way to find the rows for which all `conditions` are true, of those for
/// which all that is `given` is true.
fn single<'a>(
    of: &Place<'a>,
    conditions: &[ExprId],
    given: &[ExprId],
    wanted: Option<&[Wanted]>,
    planner: Planner,
    known: &Known<'_>,
) -> Result<Access<'a>> {
    let Place {
        resolved,
        source: id,
        table,
        ..
    } = *of;
    let source = resolved.source(id);
    let forced = source.indexed.flatten();
    let terms = if planner.lookups {
        terms(of, conditions, known)?
    } else {
        Vec::new()
    };
    let wanted = wanted.filter(|_| planner.lookups);
    let mut best = None;
    if forced.is_none() && !table.without_rowid() {
        consider(
            &mut best,
            &Candidate {
                index: None,
                parts: &[Part {
                    target: Target::Rowid,
                    collation: Some(Collation::Binary),
                    descending: false,
                }],
                unique: Some(1),
                each: ROW,
                whole: true,
                covering: false,
                partial: false,
                of,
                terms: &terms,
                wanted,
            },
        );
    }
    for (place, index) in table.indexes.iter().enumerate() {
        let own = is_table(table, index);
        let allowed = match source.indexed {
            None => true,
            Some(None) => own,
            Some(Some(forced)) => forced == place,
        };
        let exprs = of.index(place);
        let filter = exprs.and_then(|own| own.filter);
        let partial = index.filter.is_some();
        // What it has not may belong to the result.
        let whole = !partial || filter.is_some_and(|filter| of.implies(given, filter));
        if !allowed || !whole {
            continue;
        }
        // What follows the key of a table are its other columns, and a row from before
        // one was added ends without it.
        let most = if own { index.key } else { index.parts.len() };
        let parts: Vec<_> = index
            .parts
            .iter()
            .take(most)
            .enumerate()
            .map_while(|(at, part)| {
                let target = match part.value {
                    Indexed::Column(column) if table.rowid_column == Some(column) => Target::Rowid,
                    Indexed::Column(column) => Target::Column(column),
                    Indexed::Rowid => Target::Rowid,
                    Indexed::Expr(_) => {
                        let own = exprs.and_then(|own| own.parts.get(at))?;
                        of.indexed(plain(resolved, *own))?
                    }
                };
                let name = part.collation.as_deref();
                Some(Part {
                    target,
                    collation: name.map_or(Some(Collation::Binary), collation),
                    descending: part.descending,
                })
            })
            .collect();
        let covering = planner.lookups
            && planner.covering
            && !own
            && covers(table, index, known.used.get(&id));
        // All of a wide index is no less to read than the table.
        let shorter = covering && index.parts.len() <= table.columns.len();
        consider(
            &mut best,
            &Candidate {
                index: Some(place),
                parts: &parts,
                unique: index.unique.then_some(index.key),
                each: match (own, covering) {
                    (true, _) => ROW,
                    (_, true) => ENTRY,
                    _ => THROUGH,
                },
                whole: own || forced.is_some() || shorter || partial,
                covering,
                partial,
                of,
                terms: &terms,
                wanted,
            },
        );
    }
    let best = best.map(|(_, access)| access);
    best.ok_or_else(|| match forced {
        Some(_) => invalid("no query solution"),
        None => ErrorKind::Internal("a table without a way to it".into()).into(),
    })
}

/// Whether an index is the table itself: the key of one `WITHOUT ROWID`.
pub(crate) fn is_table(table: &Table, index: &Index) -> bool {
    table.without_rowid() && index.origin == Origin::PrimaryKey
}

/// The index with the least to read of those with an entry for each row.
pub(crate) fn smallest(table: &Table) -> Option<usize> {
    let all = table.indexes.iter().enumerate();
    let whole = all.filter(|(_, index)| {
        index.filter.is_none() && index.root.is_some() && !is_table(table, index)
    });
    let shorter = whole.filter(|(_, index)| index.parts.len() <= table.columns.len());
    let least = shorter.min_by_key(|(_, index)| index.parts.len());
    least.map(|(place, _)| place)
}

/// Whether an index has all the columns that are used of its table.
fn covers(table: &Table, index: &Index, used: Option<&BTreeSet<Option<usize>>>) -> bool {
    let has = |what| index.parts.iter().any(|part| part.value == what);
    used.is_some_and(|used| {
        used.iter().all(|column| match column {
            Some(column) if table.rowid_column != Some(*column) => has(Indexed::Column(*column)),
            _ => has(Indexed::Rowid),
        })
    })
}

/// Tries each way to use an index, and keeps the cheapest.
fn consider<'a>(best: &mut Option<(u64, Access<'a>)>, from: &Candidate<'_, 'a>) {
    let mut equal: Vec<Equal<'a>> = Vec::new();
    // How often it goes to another place, and whether a `NULL` may be looked for.
    let (mut seeks, mut nulls) = (1_u64, false);
    for depth in 0..=from.parts.len() {
        let part = from.parts.get(depth).copied();
        let fitting = || {
            from.terms
                .iter()
                .filter(move |term| part.is_some_and(|part| term.fits(part, from.of)))
                .map(|term| term.test)
        };
        let low = fitting().find_map(|test| match test {
            Test::Low(edge) => Some(edge),
            _ => None,
        });
        let high = fitting().find_map(|test| match test {
            Test::High(edge) => Some(edge),
            _ => None,
        });
        // For each place, without knowing the data.
        let rows = if from.unique.is_some_and(|key| depth >= key) && !nulls {
            1
        } else if depth == 0 {
            ROWS
        } else {
            11_u64.saturating_sub(depth as u64).max(5)
        };
        let rows = match (low, high) {
            (None, None) => rows,
            (Some(_), Some(_)) => rows / 16,
            _ => rows / 4,
        };
        let rows = if from.partial { rows / 8 } else { rows };
        let back = from.wanted.and_then(|wanted| from.sorted(&equal, wanted));
        let each = if from.wanted.is_none() || back.is_some() {
            from.each
        } else {
            from.each.saturating_add(SORT)
        };
        let cost = rows.max(1).saturating_mul(each).saturating_add(SEEK);
        let cost = cost.saturating_mul(seeks);
        let narrows = depth > 0 || low.is_some() || high.is_some();
        let serves = from.wanted.is_some_and(|wanted| !wanted.is_empty()) && back.is_some();
        let better = best.as_ref().is_none_or(|(least, _)| cost < *least);
        if (narrows || serves || from.whole) && better {
            let access = Access {
                index: from.index,
                equal: equal.clone(),
                low,
                high,
                sorted: back.is_some(),
                back: back == Some(true),
                covering: from.covering,
                cost,
                rows: rows.max(1).saturating_mul(seeks),
                ..Access::default()
            };
            *best = Some((cost, access));
        }
        let mut choices: Vec<_> = fitting()
            .filter_map(|test| match test {
                Test::Equal(equal) => Some(equal),
                _ => None,
            })
            .collect();
        // One value before several.
        choices.sort_by_key(Equal::count);
        let Some(next) = choices.first() else {
            return;
        };
        seeks = seeks.saturating_mul(next.count());
        nulls |= matches!(next, Equal::Null | Equal::One { nulls: true, .. });
        equal.push(*next);
    }
}

impl Candidate<'_, '_> {
    /// Whether the entries whose first parts equal these come in the order that is
    /// wanted, and if so, whether backwards.
    fn sorted(&self, equal: &[Equal<'_>], wanted: &[Wanted]) -> Option<bool> {
        if wanted.is_empty() {
            return Some(false);
        }
        if equal
            .iter()
            .any(|equal| matches!(equal, Equal::Any { .. } | Equal::Query(..)))
        {
            // These are found one after the other.
            return None;
        }
        let nulls =
            |equal: &Equal<'_>| matches!(equal, Equal::Null | Equal::One { nulls: true, .. });
        if self.unique.is_some_and(|key| equal.len() >= key) && !equal.iter().any(nulls) {
            // At most one row.
            return Some(false);
        }
        let same = |part: &Part, wanted: &Wanted| {
            part.target == wanted.target
                && (part.target == Target::Rowid || part.collation == Some(wanted.order.collation))
        };
        let (known, rest) = self.parts.split_at_checked(equal.len())?;
        let mut rest = rest.iter();
        let mut back = None;
        for wanted in wanted {
            if known.iter().any(|part| same(part, wanted)) {
                continue;
            }
            let Some(part) = rest.next() else {
                // No two rows have the same whole key of a table.
                let all = self.unique.is_some_and(|key| self.parts.len() >= key);
                return (self.each == ROW && all).then_some(back.unwrap_or(false));
            };
            let order = wanted.order;
            // An index has `NULL` before all else.
            if !same(part, wanted) {
                return None;
            }
            if !wanted.together {
                if order.nulls_first == order.descending {
                    return None;
                }
                let turned = part.descending != order.descending;
                if *back.get_or_insert(turned) != turned {
                    return None;
                }
            }
            if part.target == Target::Rowid {
                break;
            }
        }
        Some(back.unwrap_or(false))
    }
}

impl Equal<'_> {
    fn count(&self) -> u64 {
        match self {
            Self::Any { values, .. } => values.len() as u64,
            Self::Query(..) => MEMBERS,
            _ => 1,
        }
    }
}

impl Term<'_> {
    /// Whether the order of a part of an index is that of the comparison.
    fn fits(&self, part: Part, of: &Place<'_>) -> bool {
        let target = part.target;
        if self.target != target {
            return false;
        }
        let Some(how) = self.how else {
            // `NULL` is in its place whatever the order.
            return true;
        };
        let own = match target {
            Target::Rowid => Affinity::Integer,
            Target::Expr(expr) => of.resolved.affinity(expr).unwrap_or(Affinity::Blob),
            Target::Column(column) => match of.table.columns.get(column) {
                Some(column) => column.affinity,
                None => return false,
            },
        };
        // The stored values must be ones that the comparison leaves as they are.
        let kept = match how.affinity {
            None => true,
            Some(Affinity::Text) => own == Affinity::Text,
            Some(_) => !matches!(own, Affinity::Text | Affinity::Blob),
        };
        kept && (target == Target::Rowid || part.collation == Some(how.collation))
    }
}

/// The tests of single columns that all `conditions` cannot be true without.
fn terms<'a>(of: &Place<'a>, conditions: &[ExprId], known: &Known<'_>) -> Result<Vec<Term<'a>>> {
    let resolved = of.resolved;
    let target = |expr| of.target(expr);
    let comparison = |left, right| -> Result<Option<Comparison>> {
        if resolved.width(left) != 1 || resolved.width(right) != 1 {
            return Ok(None);
        }
        Ok(resolved.comparisons(left, right)?.first().copied())
    };
    let mut found = Vec::new();
    let constant = |expr| constant(resolved, expr, known);
    for expr in conjuncts(resolved, conditions) {
        match resolved.expr(expr) {
            Expr::Binary(operator, one, two) => {
                let (target, value, operator) = if let Some(target) = target(*one)
                    && constant(*two)
                {
                    (target, *two, *operator)
                } else if let Some(target) = target(*two)
                    && constant(*one)
                {
                    let turned = match operator {
                        Binary::Less => Binary::Greater,
                        Binary::LessEqual => Binary::GreaterEqual,
                        Binary::Greater => Binary::Less,
                        Binary::GreaterEqual => Binary::LessEqual,
                        other => *other,
                    };
                    (target, *one, turned)
                } else {
                    continue;
                };
                let edge = |exclusive, affinity| Edge {
                    value,
                    affinity,
                    exclusive,
                };
                let equal = |nulls, affinity| {
                    Test::Equal(Equal::One {
                        value,
                        affinity,
                        nulls,
                    })
                };
                let Some(how) = comparison(*one, *two)? else {
                    continue;
                };
                let test = match operator {
                    Binary::Equal => equal(false, how.affinity),
                    Binary::Is => equal(true, how.affinity),
                    Binary::Greater => Test::Low(edge(true, how.affinity)),
                    Binary::GreaterEqual => Test::Low(edge(false, how.affinity)),
                    Binary::Less => Test::High(edge(true, how.affinity)),
                    Binary::LessEqual => Test::High(edge(false, how.affinity)),
                    _ => continue,
                };
                found.push(Term {
                    target,
                    how: Some(how),
                    test,
                });
            }
            Expr::Between {
                negated: false,
                value,
                low,
                high,
            } => {
                let Some(target) = target(*value) else {
                    continue;
                };
                for (end, side) in [(*low, Test::Low as fn(Edge) -> _), (*high, Test::High)] {
                    if constant(end)
                        && let Some(how) = comparison(*value, end)?
                    {
                        let edge = Edge {
                            value: end,
                            affinity: how.affinity,
                            exclusive: false,
                        };
                        found.push(Term {
                            target,
                            how: Some(how),
                            test: side(edge),
                        });
                    }
                }
            }
            Expr::InList {
                negated: false,
                value,
                list,
            } => {
                let single = |item: &ExprId| resolved.width(*item) == 1 && constant(*item);
                if let Some(target) = target(*value)
                    && list.iter().all(single)
                {
                    let how = membership(resolved, *value)?;
                    let affinity = how.affinity;
                    let test = match &list[..] {
                        [] => continue,
                        [value] => Equal::One {
                            value: *value,
                            affinity,
                            nulls: false,
                        },
                        values => Equal::Any { values, affinity },
                    };
                    found.push(Term {
                        target,
                        how: Some(how),
                        test: Test::Equal(test),
                    });
                }
            }
            Expr::InQuery {
                negated: false,
                value,
                query,
            } => {
                if let Some(target) = target(*value)
                    && known.has(*query)
                    && let [how] = resolved.members(*value, *query)?[..]
                {
                    found.push(Term {
                        target,
                        how: Some(how),
                        test: Test::Equal(Equal::Query(*query, *value)),
                    });
                }
            }
            Expr::IsNull {
                value,
                negated: false,
            } => found.extend(target(*value).map(|target| Term {
                target,
                how: None,
                test: Test::Equal(Equal::Null),
            })),
            _ => {}
        }
    }
    Ok(found)
}

/// How `IN` compares: only its left side counts.
pub(crate) fn membership(resolved: &Resolved, value: ExprId) -> Result<Comparison> {
    let affinity = resolved.affinity(value);
    Ok(Comparison {
        affinity: affinity.filter(|affinity| *affinity != Affinity::Blob),
        collation: resolved.collation(value)?.unwrap_or_default(),
    })
}

/// Whether an expression is the same for every row, and can be calculated before
/// the first: it must not fail where no row would have asked for it.
fn constant(resolved: &Resolved, expr: ExprId, known: &Known<'_>) -> bool {
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        match resolved.expr(expr) {
            Expr::Literal(_) | Expr::Parameter(_) => {}
            Expr::Column(source, _) | Expr::Rowid(source) if !known.unbound.contains(source) => {}
            Expr::Subquery(query)
                if known.has(*query) && resolved.query(*query).columns.len() == 1 => {}
            Expr::Coalesce(values) => left.extend(values),
            Expr::Not(inner)
            | Expr::BitNot(inner)
            | Expr::Minus(inner)
            | Expr::Plus(inner)
            | Expr::Collate(inner, _)
            | Expr::Cast(inner, _)
            | Expr::IsNull { value: inner, .. }
            | Expr::IsTruth { value: inner, .. } => left.push(*inner),
            Expr::Binary(_, one, two) => left.extend([*one, *two]),
            Expr::Between {
                value, low, high, ..
            } => left.extend([*value, *low, *high]),
            Expr::InList { value, list, .. } => {
                left.push(*value);
                left.extend(list);
            }
            Expr::Case {
                value,
                branches,
                otherwise,
            } => {
                left.extend(value.iter().chain(otherwise));
                left.extend(branches.iter().flat_map(|(when, then)| [*when, *then]));
            }
            Expr::Call(function, arguments, _) if never_fails(function.name) => {
                left.extend(arguments);
            }
            _ => return false,
        }
    }
    true
}

fn never_fails(function: &str) -> bool {
    matches!(
        function,
        "coalesce"
            | "ifnull"
            | "nullif"
            | "if"
            | "iif"
            | "likely"
            | "unlikely"
            | "likelihood"
            | "typeof"
    )
}

/// How SQLite's `EXPLAIN QUERY PLAN` would put it, in one line or several.
pub(crate) fn describe(table: &Table, access: &Access<'_>) -> Vec<String> {
    if !access.either.is_empty() {
        let mut lines = vec!["MULTI-INDEX OR".to_owned()];
        for (number, side) in (1..).zip(&access.either) {
            lines.push(format!("INDEX {number}"));
            lines.push(line(table, side));
        }
        return lines;
    }
    if !access.made.is_empty() {
        let name = |(column, ..): &(usize, _, _)| {
            let column = table.columns.get(*column);
            format!("{}=?", column.map_or("?", |column| &column.name))
        };
        let tests: Vec<_> = access.made.iter().map(name).collect();
        let tests = tests.join(" AND ");
        return vec![format!(
            "SEARCH {} USING AUTOMATIC INDEX ({tests})",
            table.name
        )];
    }
    vec![line(table, access)]
}

fn line(table: &Table, access: &Access<'_>) -> String {
    let index = access.index.and_then(|place| table.indexes.get(place));
    let name = |place: usize| match index.map(|index| index.parts.get(place)) {
        Some(Some(part)) => match part.value {
            Indexed::Column(column) => table
                .columns
                .get(column)
                .map_or("?", |column| &column.name)
                .to_owned(),
            Indexed::Rowid => "rowid".to_owned(),
            Indexed::Expr(_) => "<expr>".to_owned(),
        },
        _ => "rowid".to_owned(),
    };
    let mut tests: Vec<_> = (0..access.equal.len())
        .map(|place| format!("{}=?", name(place)))
        .collect();
    let next = access.equal.len();
    tests.extend(access.low.map(|_| format!("{}>?", name(next))));
    tests.extend(access.high.map(|_| format!("{}<?", name(next))));
    let verb = if tests.is_empty() { "SCAN" } else { "SEARCH" };
    let mut text = format!("{verb} {}", table.name);
    match index {
        Some(index) if is_table(table, index) => {
            if !tests.is_empty() {
                text += " USING PRIMARY KEY";
            }
        }
        Some(index) if access.covering => {
            text += &format!(" USING COVERING INDEX {}", index.name);
        }
        Some(index) => text += &format!(" USING INDEX {}", index.name),
        None if tests.is_empty() => {}
        None => text += " USING INTEGER PRIMARY KEY",
    }
    if !tests.is_empty() {
        text += &format!(" ({})", tests.join(" AND "));
    }
    text
}
