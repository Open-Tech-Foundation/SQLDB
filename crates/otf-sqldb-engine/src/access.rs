//! Which rows of a table to look at: all of them, or only those that a condition
//! leaves, found by row number or in an index.
//!
//! The whole condition is still asked of each row that is found. So what is chosen
//! here must never leave out a row that belongs to the result, and may well find
//! some that do not.

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::Binary;

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result};
use crate::resolved::{Comparison, Expr, ExprId, Resolved, Source, SourceId, collation};
use crate::table::{Index, Indexed, Origin, Table};

/// What the planner may do. All of it changes only how fast a result is found, so
/// this is for tests.
#[derive(Debug, Clone, Copy)]
pub struct Planner {
    /// Look rows up by number or in an index, rather than read all of a table.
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
const ROWS: u64 = 1 << 20;
/// What it costs to go to a place in a tree, in rows read one after the other.
const SEEK: u64 = 8;
/// What a row found through an index costs, with the way to it in the table.
const THROUGH: u64 = 3;

/// Chooses how to find the rows of a source for which `filter` is true.
pub(crate) fn choose<'a>(
    resolved: &'a Resolved,
    id: SourceId,
    source: &Source,
    table: &Table,
    filter: Option<ExprId>,
    planner: Planner,
) -> Result<Access<'a>> {
    let forced = source.indexed.flatten();
    if let Some(index) = forced.and_then(|place| table.indexes.get(place))
        && index.filter.is_some()
    {
        return Err(ErrorKind::Unsupported("INDEXED BY a partial index, for now".into()).into());
    }
    let terms = match filter {
        Some(filter) if planner.lookups => terms(resolved, id, table, filter)?,
        _ => Vec::new(),
    };
    let mut best = (
        ROWS,
        Access {
            index: forced,
            ..Access::default()
        },
    );
    if forced.is_some() {
        best.0 = u64::MAX;
    } else if !table.without_rowid() {
        let parts = [(Target::Rowid, Some(Collation::Binary))];
        consider(&mut best, &terms, table, None, &parts, (Some(1), 1));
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
                Some((target, name.map_or(Some(Collation::Binary), collation)))
            })
            .collect();
        let unique = index.unique.then_some(index.key);
        let each = if own { 1 } else { THROUGH };
        consider(
            &mut best,
            &terms,
            table,
            Some(place),
            &parts,
            (unique, each),
        );
    }
    Ok(best.1)
}

/// Whether an index is the table itself: the key of one `WITHOUT ROWID`.
pub(crate) fn is_table(table: &Table, index: &Index) -> bool {
    table.without_rowid() && index.origin == Origin::PrimaryKey
}

/// Tries each way to use an index, and keeps the cheapest.
fn consider<'a>(
    best: &mut (u64, Access<'a>),
    terms: &[Term<'a>],
    table: &Table,
    index: Option<usize>,
    parts: &[(Target, Option<Collation>)],
    (unique, each): (Option<usize>, u64),
) {
    let mut equal: Vec<Equal<'a>> = Vec::new();
    // How often it goes to another place, and whether a `NULL` may be looked for.
    let (mut seeks, mut nulls) = (1_u64, false);
    for depth in 0..=parts.len() {
        let part = parts.get(depth).copied();
        let fitting = || {
            terms
                .iter()
                .filter(move |term| part.is_some_and(|part| term.fits(part, table)))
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
        let rows = if unique.is_some_and(|key| depth >= key) && !nulls {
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
        let cost = rows.max(1).saturating_mul(each).saturating_add(SEEK);
        let cost = cost.saturating_mul(seeks);
        if (depth > 0 || low.is_some() || high.is_some()) && cost < best.0 {
            let access = Access {
                index,
                equal: equal.clone(),
                low,
                high,
            };
            *best = (cost, access);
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

impl Equal<'_> {
    fn count(&self) -> u64 {
        match self {
            Self::Any { values, .. } => values.len() as u64,
            _ => 1,
        }
    }
}

impl Term<'_> {
    /// Whether the order of a part of an index is that of the comparison.
    fn fits(&self, (target, order): (Target, Option<Collation>), table: &Table) -> bool {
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
        kept && (target == Target::Rowid || order == Some(how.collation))
    }
}

/// The conditions on single columns that `filter` cannot be true without.
fn terms<'a>(
    resolved: &'a Resolved,
    source: SourceId,
    table: &Table,
    filter: ExprId,
) -> Result<Vec<Term<'a>>> {
    let target = |mut expr: ExprId| loop {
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
    };
    let comparison = |left, right| -> Result<Option<Comparison>> {
        if resolved.width(left) != 1 || resolved.width(right) != 1 {
            return Ok(None);
        }
        Ok(resolved.comparisons(left, right)?.first().copied())
    };
    let mut found = Vec::new();
    let mut left = vec![filter];
    while let Some(expr) = left.pop() {
        match resolved.expr(expr) {
            Expr::Binary(Binary::And, one, two) => left.extend([*two, *one]),
            Expr::Call(function, arguments)
                if matches!(function.name, "likely" | "unlikely" | "likelihood") =>
            {
                left.extend(arguments.first());
            }
            Expr::Binary(operator, one, two) => {
                let (target, value, operator) = if let Some(target) = target(*one)
                    && constant(resolved, *two)
                {
                    (target, *two, *operator)
                } else if let Some(target) = target(*two)
                    && constant(resolved, *one)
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
                    if constant(resolved, end)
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
                let single =
                    |item: &ExprId| resolved.width(*item) == 1 && constant(resolved, *item);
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
fn constant(resolved: &Resolved, expr: ExprId) -> bool {
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        match resolved.expr(expr) {
            Expr::Literal(_) | Expr::Parameter(_) => {}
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
            Expr::Call(function, arguments) if never_fails(function.name) => {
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
