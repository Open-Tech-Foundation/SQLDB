//! Queries with window functions: their rows are collected with all that the functions
//! need, and then given one by one with the results.

use std::rc::Rc;

use otf_sqldb_syntax::{Exclude, FrameUnit};

use super::*;
use crate::aggregate::{Aggregate, Function};
use crate::error::invalid;
use crate::resolve::query::same;
use crate::resolved::{Bound, Frame, Key, Select, Window};
use crate::window::{Call, Edge, Kind, Pane, Windowing};

/// What is collected of a row, in this order, and then a place for each result.
#[derive(Debug)]
pub(super) struct Collected {
    windowing: u32,
    first: Register,
    /// Columns that are used outside the functions. Without a place, the row number.
    columns: Vec<(SourceId, Option<usize>)>,
    /// The aggregates used there, then what the functions need.
    values: Vec<ExprId>,
    results: usize,
}

impl Collected {
    /// Notes a value, and returns its place.
    fn add(&mut self, expr: ExprId) -> Result<u32> {
        let place = self.columns.len().saturating_add(self.values.len());
        self.values.push(expr);
        count(place)
    }
}

impl<'a> Compiler<'a> {
    /// The rows of a query with window functions.
    pub(super) fn windowed(&mut self, select: &'a Select, out: &mut Output) -> Result<()> {
        let (columns, aggregates) = self.outside_windows(select, out);
        let mut collected = Collected {
            windowing: count(self.program.windowings.len())?,
            first: 0,
            columns,
            values: aggregates.clone(),
            results: select.windows.len(),
        };
        let mut panes = self.panes(select, &mut collected)?;
        let inputs = (collected.columns.len()).saturating_add(collected.values.len());
        let width = inputs.saturating_add(collected.results);
        for pane in &mut panes {
            pane.sorting.width = count(width)?;
            for call in &mut pane.calls {
                call.to = call.to.saturating_add(count(inputs)?);
            }
            if !pane.sorting.by.is_empty() {
                self.program
                    .plan
                    .push("USE TEMP B-TREE FOR WINDOW".to_owned());
            }
        }
        // The first window is calculated last, and the rows stay in its order.
        panes.reverse();
        self.program.windowings.push(Windowing {
            panes,
            width: count(width)?,
        });
        let first = self.take(width)?;
        collected.first = first;
        let windowing = collected.windowing;
        let collected = Rc::new(collected);
        self.emit(Instruction::ForgetWindows { windowing })?;
        if select.grouped {
            out.windows = Some(Rc::clone(&collected));
            let done = self.grouped(select, out);
            out.windows = None;
            done?;
        } else {
            let done = self.label()?;
            let mut none = Output::none(done);
            let opened = self.open(select, &[], &mut none, done)?;
            self.collect(&collected)?;
            self.end(opened)?;
            self.here(done)?;
        }
        self.emit(Instruction::WindowEnd { windowing })?;
        self.plan_distinct(select);

        self.nest();
        let env = self.env_mut()?;
        env.columns
            .extend(collected.columns.iter().copied().zip(first..));
        let after = first.saturating_add(count(collected.columns.len())?);
        env.ready.extend(aggregates.into_iter().zip(after..));
        let results = first.saturating_add(count(inputs)?);
        env.ready
            .extend(select.windows.iter().copied().zip(results..));
        let (top, row, end) = (self.label()?, self.label()?, self.label()?);
        self.here(top)?;
        self.emit(Instruction::WindowNext {
            windowing,
            first,
            at: row,
        })?;
        self.emit(Instruction::Jump { at: end })?;
        self.here(row)?;
        self.row(&select.columns, out, top)?;
        self.emit(Instruction::Jump { at: top })?;
        self.here(end)
    }

    /// Puts the current row among those collected.
    pub(super) fn collect(&mut self, of: &Collected) -> Result<()> {
        let mut to = of.first;
        for (source, column) in &of.columns {
            match column {
                Some(column) => self.column((*source, *column), None, to)?,
                None => self.rowid(*source, None, to)?,
            }
            to = to.saturating_add(1);
        }
        for value in &of.values {
            self.narrow(*value)?;
            self.value(*value, to)?;
            to = to.saturating_add(1);
        }
        let constant = self.constant(OwnedValue::Null)?;
        for to in (to..).take(of.results) {
            self.emit(Instruction::Constant { constant, to })?;
        }
        self.emit(Instruction::WindowAdd {
            windowing: of.windowing,
            first: of.first,
        })
    }

    /// The columns and the aggregates that the results use outside window functions.
    fn outside_windows(
        &self,
        select: &'a Select,
        out: &Output,
    ) -> (Vec<(SourceId, Option<usize>)>, Vec<ExprId>) {
        let sources = self.joined(&select.from);
        let mut exprs = select.columns.clone();
        exprs.extend(out.order_by.iter().filter_map(|(key, _)| match key {
            SortKey::Expr(expr) => Some(*expr),
            SortKey::Column(_) => None,
        }));
        let own: BTreeSet<_> = select.aggregates.iter().collect();
        let windows: BTreeSet<_> = select.windows.iter().collect();
        let (mut columns, mut aggregates) = (BTreeSet::new(), BTreeSet::new());
        self.resolved.walk(exprs, Vec::new(), &mut |id, expr| {
            if own.contains(&id) {
                aggregates.insert(id);
                return false;
            }
            match expr {
                Expr::Column(source, column) if sources.contains(source) => {
                    columns.insert((*source, Some(*column)));
                }
                Expr::Rowid(source) if sources.contains(source) => {
                    columns.insert((*source, None));
                }
                _ => {}
            }
            !windows.contains(&id)
        });
        (
            columns.into_iter().collect(),
            aggregates.into_iter().collect(),
        )
    }

    /// The windows, those that are the same only once, and what they need of a row.
    fn panes(&self, select: &'a Select, collected: &mut Collected) -> Result<Vec<Pane>> {
        let mut panes: Vec<(&Window, Framed, Pane)> = Vec::new();
        for (expr, to) in select.windows.iter().zip(0..) {
            let Expr::Window(call, window) = self.resolved.expr(*expr) else {
                return Err(internal("a window function"));
            };
            let name = call.function.name;
            let kind = match (Kind::named(name), Function::named(name)) {
                (Some(kind), _) => kind,
                (None, Some(function)) => {
                    let own = match call.arguments.first() {
                        Some(argument) => self.own_collation(*argument)?,
                        None => PLAIN.collation,
                    };
                    Kind::Aggregate(Aggregate {
                        function,
                        arguments: count(call.arguments.len())?,
                        distinct: false,
                        own: [SortOrder::plain(own)].into(),
                        sorting: Sorting::default(),
                    })
                }
                _ => return Err(unsupported(format!("the function {name}(), for now"))),
            };
            let framed = framed(&kind, window);
            let mut first = 0;
            for (argument, place) in call.arguments.iter().zip(0..) {
                let own = collected.add(*argument)?;
                if place == 0 {
                    first = own;
                }
            }
            let call = Call {
                kind,
                first,
                arguments: count(call.arguments.len())?,
                filter: match call.filter {
                    Some(filter) => Some(collected.add(filter)?),
                    None => None,
                },
                to,
            };
            let known = panes.iter_mut().find(|(other, own, _)| {
                self.same_keys(other, window) && self.same_frame(*own, framed)
            });
            if let Some((_, _, pane)) = known {
                pane.calls.push(call);
                continue;
            }
            let mut pane = self.pane(window, framed.frame, collected)?;
            pane.calls.push(call);
            panes.push((window, framed, pane));
        }
        Ok(panes.into_iter().map(|(_, _, pane)| pane).collect())
    }

    fn pane(&self, window: &Window, frame: Frame, collected: &mut Collected) -> Result<Pane> {
        let mut by = Vec::new();
        for expr in &window.partition_by {
            let order = SortOrder::plain(self.own_collation(*expr)?);
            by.push((collected.add(*expr)?, order));
        }
        for order in &window.order_by {
            let Key::Expr(expr) = order.key else {
                return Err(internal("the order of a window"));
            };
            let own = SortOrder {
                collation: self.own_collation(expr)?,
                descending: order.descending,
                nulls_first: order.nulls_first,
            };
            by.push((collected.add(expr)?, own));
        }
        for bound in [frame.start, frame.end] {
            if let Bound::Preceding(expr) | Bound::Following(expr) = bound
                && !self.is_fixed(expr)
            {
                return Err(invalid("the distance of a frame must be constant"));
            }
        }
        let mut edge = |bound| -> Result<Edge> {
            Ok(match bound {
                Bound::Unbounded => Edge::Unbounded,
                Bound::CurrentRow => Edge::Current,
                Bound::Preceding(expr) => Edge::Preceding(collected.add(expr)?),
                Bound::Following(expr) => Edge::Following(collected.add(expr)?),
            })
        };
        Ok(Pane {
            sorting: Sorting { by, width: 0 },
            partition: window.partition_by.len(),
            unit: frame.unit,
            start: edge(frame.start)?,
            end: edge(frame.end)?,
            exclude: frame.exclude,
            calls: Vec::new(),
        })
    }

    /// Whether an expression has one value for all rows, going by how it is written.
    fn is_fixed(&self, expr: ExprId) -> bool {
        let mut fixed = true;
        self.resolved.walk(vec![expr], Vec::new(), &mut |_, expr| {
            fixed &= matches!(
                expr,
                Expr::Literal(_)
                    | Expr::Parameter(_)
                    | Expr::Not(_)
                    | Expr::BitNot(_)
                    | Expr::Minus(_)
                    | Expr::Plus(_)
                    | Expr::Binary(..)
                    | Expr::Collate(..)
                    | Expr::IsNull { .. }
                    | Expr::IsTruth { .. }
                    | Expr::Between { .. }
                    | Expr::InList { .. }
                    | Expr::Case { .. }
                    | Expr::Cast(..)
            );
            fixed
        });
        fixed
    }

    /// Whether two expressions are the same, also in how they are compared.
    fn same_term(&self, one: ExprId, two: ExprId) -> bool {
        let collations = (self.own_collation(one), self.own_collation(two));
        same(self.resolved, one, two) && matches!(collations, (Ok(one), Ok(two)) if one == two)
    }

    /// Whether two windows have the same partitions in the same order.
    fn same_keys(&self, one: &Window, two: &Window) -> bool {
        let mut partition = one.partition_by.iter().zip(&two.partition_by);
        let mut order = one.order_by.iter().zip(&two.order_by);
        one.partition_by.len() == two.partition_by.len()
            && one.order_by.len() == two.order_by.len()
            && partition.all(|(one, two)| self.same_term(*one, *two))
            && order.all(|(one, two)| {
                let keys = match (one.key, two.key) {
                    (Key::Expr(one), Key::Expr(two)) => self.same_term(one, two),
                    _ => false,
                };
                keys && (one.descending, one.nulls_first) == (two.descending, two.nulls_first)
            })
    }

    fn same_frame(&self, one: Framed, two: Framed) -> bool {
        let bound = |one, two| match (one, two) {
            (Bound::Preceding(one), Bound::Preceding(two))
            | (Bound::Following(one), Bound::Following(two)) => same(self.resolved, one, two),
            (one, two) => one == two,
        };
        let (one, two) = match (one.own, two.own) {
            (false, false) => (one.frame, two.frame),
            (one, two) => return one == two,
        };
        one.unit == two.unit
            && one.exclude == two.exclude
            && bound(one.start, two.start)
            && bound(one.end, two.end)
    }
}

/// The frame of a function.
#[derive(Clone, Copy)]
struct Framed {
    frame: Frame,
    /// Whether it is one that nothing else has.
    own: bool,
}

/// Functions that do not look at the frame have a fixed one, whatever is written. It
/// says only which are calculated together. That shows in the order of equal rows, so
/// it is as in SQLite.
fn framed(kind: &Kind, window: &Window) -> Framed {
    let fixed = |unit, start, end| Frame {
        unit,
        start,
        end,
        exclude: Exclude::NoOthers,
    };
    let (open, row) = (Bound::Unbounded, Bound::CurrentRow);
    let frame = match kind {
        Kind::Aggregate(_) | Kind::First | Kind::Last | Kind::Nth => window.frame,
        Kind::RowNumber | Kind::Lag => fixed(FrameUnit::Rows, open, row),
        Kind::Rank | Kind::DenseRank => fixed(FrameUnit::Range, open, row),
        Kind::PercentRank | Kind::CumeDist => fixed(FrameUnit::Groups, row, open),
        Kind::Ntile => fixed(FrameUnit::Rows, row, open),
        Kind::Lead => fixed(FrameUnit::Rows, open, open),
    };
    Framed {
        frame,
        own: matches!(kind, Kind::CumeDist),
    }
}
