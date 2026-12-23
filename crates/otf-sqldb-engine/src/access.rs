//! Which rows of a table to look at: all of them, or only those that a condition
//! leaves, found by row number or in an index.
//!
//! The whole condition is still asked of each row that is found. So what is chosen
//! here must never leave out a row that belongs to the result, and may well find
//! some that do not.

use std::collections::BTreeSet;

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::Binary;

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::resolved::{Comparison, Expr, ExprId, QueryId, Resolved, SourceId, collation};
use crate::sort::SortOrder;
use crate::table::{Index, Indexed, Origin, Table};

/// What the planner may do. All of it changes only how fast a result is found, so
/// this is for tests.
#[derive(Debug, Clone, Copy)]
pub struct Planner {
    /// Look rows up by number or in an index, rather than read all of a table, and
    /// join tables in another order than the written one.
    pub lookups: bool,
}

impl Default for Planner {
    fn default() -> Self {
        Self { lookups: true }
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
    /// What it costs to find them, and how many they may be.
    pub cost: u64,
    pub rows: u64,
}

/// What is known where the rows of a source are looked for.
pub(crate) struct Known<'k> {
    /// The sources that have no row yet.
    pub unbound: &'k BTreeSet<SourceId>,
    /// Which sources a query uses.
    pub uses: &'k dyn Fn(QueryId) -> std::rc::Rc<BTreeSet<SourceId>>,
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
/// What it costs to go to a place in a tree, in rows read one after the other.
const SEEK: u64 = 8;
/// What a row found through an index costs, with the way to it in the table.
const THROUGH: u64 = 3;

/// How many rows a query after `IN` is taken to find.
const MEMBERS: u64 = 25;
/// What sorting a row costs.
const SORT: u64 = 4;

/// The order that rows should come in, by columns of one table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted {
    target: Target,
    order: SortOrder,
}

/// What of an `ORDER BY` an index can do, or `None` if it holds more than columns of
/// this table.
pub(crate) fn wanted(
    resolved: &Resolved,
    source: SourceId,
    table: &Table,
    order_by: &[(ExprId, SortOrder)],
    known: &Known<'_>,
) -> Option<Vec<Wanted>> {
    let mut wanted = Vec::new();
    for (expr, order) in order_by {
        if constant(resolved, *expr, known) {
            continue;
        }
        let target = target(resolved, source, table, *expr)?;
        wanted.push(Wanted {
            target,
            order: *order,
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
    terms: &'c [Term<'a>],
    table: &'c Table,
    wanted: Option<&'c [Wanted]>,
}

/// Chooses how to find the rows of a source for which all `conditions` are true. If
/// `wanted` says so, they should come in that order.
pub(crate) fn choose<'a>(
    resolved: &'a Resolved,
    id: SourceId,
    table: &Table,
    conditions: &[ExprId],
    wanted: Option<&[Wanted]>,
    planner: Planner,
    known: &Known<'_>,
) -> Result<Access<'a>> {
    let source = resolved.source(id);
    let forced = source.indexed.flatten();
    if let Some(index) = forced.and_then(|place| table.indexes.get(place))
        && index.filter.is_some()
    {
        return Err(ErrorKind::Unsupported("INDEXED BY a partial index, for now".into()).into());
    }
    let terms = if planner.lookups {
        terms(resolved, id, table, conditions, known)?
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
                each: 1,
                whole: true,
                terms: &terms,
                table,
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
        if !allowed || index.filter.is_some() {
            continue;
        }
        // What follows the key of a table are its other columns, and a row from before
        // one was added ends without it.
        let most = if own { index.key } else { index.parts.len() };
        let parts: Vec<_> = index
            .parts
            .iter()
            .take(most)
            .map_while(|part| {
                let target = match part.value {
                    Indexed::Column(column) if table.rowid_column == Some(column) => Target::Rowid,
                    Indexed::Column(column) => Target::Column(column),
                    Indexed::Rowid => Target::Rowid,
                    Indexed::Expr(_) => return None,
                };
                let name = part.collation.as_deref();
                Some(Part {
                    target,
                    collation: name.map_or(Some(Collation::Binary), collation),
                    descending: part.descending,
                })
            })
            .collect();
        consider(
            &mut best,
            &Candidate {
                index: Some(place),
                parts: &parts,
                unique: index.unique.then_some(index.key),
                each: if own { 1 } else { THROUGH },
                whole: own || forced.is_some(),
                terms: &terms,
                table,
                wanted,
            },
        );
    }
    best.map(|(_, access)| access)
        .ok_or_else(|| ErrorKind::Internal("a table without a way to it".into()).into())
}

/// Whether an index is the table itself: the key of one `WITHOUT ROWID`.
pub(crate) fn is_table(table: &Table, index: &Index) -> bool {
    table.without_rowid() && index.origin == Origin::PrimaryKey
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
                .filter(move |term| part.is_some_and(|part| term.fits(part, from.table)))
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
                cost,
                rows: rows.max(1).saturating_mul(seeks),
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
                return (self.each == 1 && all).then_some(back.unwrap_or(false));
            };
            let order = wanted.order;
            // An index has `NULL` before all else.
            if !same(part, wanted) || order.nulls_first == order.descending {
                return None;
            }
            let turned = part.descending != order.descending;
            if *back.get_or_insert(turned) != turned {
                return None;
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
    fn fits(&self, part: Part, table: &Table) -> bool {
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
            Target::Column(column) => match table.columns.get(column) {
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

/// The column of a table that an expression is.
fn target(
    resolved: &Resolved,
    source: SourceId,
    table: &Table,
    mut expr: ExprId,
) -> Option<Target> {
    loop {
        expr = match resolved.expr(expr) {
            Expr::Collate(inner, _) => *inner,
            Expr::Rowid(of) if *of == source => return Some(Target::Rowid),
            Expr::Column(of, column) if *of == source => {
                return Some(if table.rowid_column == Some(*column) {
                    Target::Rowid
                } else {
                    Target::Column(*column)
                });
            }
            _ => return None,
        }
    }
}

/// The tests of single columns that all `conditions` cannot be true without.
fn terms<'a>(
    resolved: &'a Resolved,
    source: SourceId,
    table: &Table,
    conditions: &[ExprId],
    known: &Known<'_>,
) -> Result<Vec<Term<'a>>> {
    let target = |expr| target(resolved, source, table, expr);
    let comparison = |left, right| -> Result<Option<Comparison>> {
        if resolved.width(left) != 1 || resolved.width(right) != 1 {
            return Ok(None);
        }
        Ok(resolved.comparisons(left, right)?.first().copied())
    };
    let mut found = Vec::new();
    let constant = |expr| constant(resolved, expr, known);
    let mut left: Vec<_> = conditions.iter().rev().copied().collect();
    while let Some(expr) = left.pop() {
        match resolved.expr(expr) {
            Expr::Binary(Binary::And, one, two) => left.extend([*two, *one]),
            Expr::Call(function, arguments, _)
                if matches!(function.name, "likely" | "unlikely" | "likelihood") =>
            {
                left.extend(arguments.first());
            }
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

/// How SQLite's `EXPLAIN QUERY PLAN` would put it.
pub(crate) fn describe(table: &Table, access: &Access<'_>) -> String {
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
        Some(index) => text += &format!(" USING INDEX {}", index.name),
        None if tests.is_empty() => {}
        None => text += " USING INTEGER PRIMARY KEY",
    }
    if !tests.is_empty() {
        text += &format!(" ({})", tests.join(" AND "));
    }
    text
}
