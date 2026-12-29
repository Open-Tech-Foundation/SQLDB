//! Functions over windows: each row gets values that are about the rows around it.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::ops::Range;

use otf_sqldb_syntax::{Binary, Exclude, FrameUnit};

use crate::affinity::Affinity;
use crate::aggregate::{Aggregate, Function, State, real_of};
use crate::error::{Result, invalid};
use crate::machine::internal;
use crate::sort::{Row, SortOrder, Sorter, Sorting, is_json, mark, size};
use crate::value::{OwnedValue, arithmetic};

/// One end of a frame, with the place of its distance in a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Unbounded,
    Preceding(u32),
    Current,
    Following(u32),
}

/// What is calculated.
#[derive(Debug, Clone)]
pub(crate) enum Kind {
    /// Over the frame.
    Aggregate(Aggregate),
    First,
    Last,
    Nth,
    /// Over the partition.
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    Lead,
    Lag,
}

impl Kind {
    /// The functions that are only for windows.
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "first_value" => Self::First,
            "last_value" => Self::Last,
            "nth_value" => Self::Nth,
            "row_number" => Self::RowNumber,
            "rank" => Self::Rank,
            "dense_rank" => Self::DenseRank,
            "percent_rank" => Self::PercentRank,
            "cume_dist" => Self::CumeDist,
            "ntile" => Self::Ntile,
            "lead" => Self::Lead,
            "lag" => Self::Lag,
            _ => return None,
        })
    }

    /// Whether the frame matters to it.
    pub(crate) fn has_frame(&self) -> bool {
        matches!(
            self,
            Self::Aggregate(_) | Self::First | Self::Last | Self::Nth
        )
    }
}

/// One call. All places are those of a row.
#[derive(Debug, Clone)]
pub(crate) struct Call {
    pub kind: Kind,
    pub first: u32,
    pub arguments: u32,
    pub filter: Option<u32>,
    pub to: u32,
}

/// The calls over one window.
#[derive(Debug, Clone)]
pub(crate) struct Pane {
    /// By the partition, then by the order in it.
    pub sorting: Sorting,
    /// How many values are the partition.
    pub partition: usize,
    pub unit: FrameUnit,
    pub start: Edge,
    pub end: Edge,
    pub exclude: Exclude,
    pub calls: Vec<Call>,
}

/// The windows of a query, in the order they are calculated in. The rows come in the
/// order of the last one.
#[derive(Debug, Clone, Default)]
pub(crate) struct Windowing {
    pub panes: Vec<Pane>,
    /// How many values a row has, with the results.
    pub width: u32,
}

type Spend<'s> = &'s mut dyn FnMut(usize) -> Result<()>;

/// Whether two rows have the same values there.
fn alike(by: &[(u32, SortOrder)], one: &Row, two: &Row) -> bool {
    by.iter().all(|(place, order)| {
        let values = (one.get(*place as usize), two.get(*place as usize));
        matches!(values, (Some(one), Some(two)) if order.compare(one, two).is_eq())
    })
}

/// Where a value is in the order, after it was moved forward, beside another.
fn moved(one: &OwnedValue, by: &OwnedValue, two: &OwnedValue, order: &SortOrder) -> Ordering {
    let shifted = |value: &OwnedValue| match value {
        OwnedValue::Integer(_) | OwnedValue::Real(_) => arithmetic(Binary::Add, value, by),
        // Only numbers have a distance.
        other => other.clone(),
    };
    // Downwards the other one is moved, which is the same and cannot overflow.
    if order.descending {
        order.compare(one, &shifted(two))
    } else {
        order.compare(&shifted(one), two)
    }
}

/// The distance of an edge.
fn distance(value: &OwnedValue, unit: FrameUnit, which: &str) -> Result<OwnedValue> {
    let value = value.clone().adapted(Affinity::Numeric);
    if unit == FrameUnit::Range {
        let good = match value {
            OwnedValue::Integer(value) => value >= 0,
            OwnedValue::Real(value) => value >= 0.0,
            _ => false,
        };
        if good {
            return Ok(value);
        }
        let why = format!("frame {which} offset must be a non-negative number");
        return Err(invalid(why));
    }
    match value.whole() {
        Some(whole) if whole >= 0 => Ok(OwnedValue::Integer(whole)),
        _ => {
            let why = format!("frame {which} offset must be a non-negative integer");
            Err(invalid(why))
        }
    }
}

fn integer(value: usize) -> OwnedValue {
    OwnedValue::Integer(i64::try_from(value).unwrap_or(i64::MAX))
}

fn part(one: usize, whole: usize) -> OwnedValue {
    let real = |value| real_of(i64::try_from(value).unwrap_or(i64::MAX));
    OwnedValue::real(real(one) / real(whole))
}

/// What an aggregate knows of the rows of a frame.
#[derive(Debug, Default)]
struct Running {
    state: State,
    /// The rows that are in it.
    low: usize,
    high: usize,
    /// Of a frame that leaves rows behind, those that are or will be the best.
    best: VecDeque<usize>,
}

/// The rows that a window is about, while they are gone through.
#[derive(Debug, Default)]
struct Partition {
    start: usize,
    end: usize,
    /// Where each group of peers starts, then the end.
    groups: Vec<usize>,
    /// The one of the current row.
    group: usize,
    from: OwnedValue,
    to: OwnedValue,
    /// How far the edges are that are at a distance in values.
    low: usize,
    high: usize,
    runs: Vec<Running>,
}

impl Partition {
    fn new(pane: &Pane, rows: &[Row], start: usize, spend: Spend<'_>) -> Result<Self> {
        let by = pane.sorting.by.split_at_checked(pane.partition);
        let (partition, order) = by.ok_or_else(|| internal("a partition"))?;
        let mut groups = vec![start];
        let mut end = start;
        let first = rows.get(start).ok_or_else(|| internal("a row"))?;
        let mut before = first;
        for row in rows.get(start..).unwrap_or_default() {
            spend(16)?;
            if !alike(partition, first, row) {
                break;
            }
            if !alike(order, before, row) {
                groups.push(end);
            }
            before = row;
            end = end.saturating_add(1);
        }
        groups.push(end);
        let edge = |edge, which| match edge {
            Edge::Preceding(place) | Edge::Following(place) => {
                let value = first.get(place as usize);
                distance(value.unwrap_or(&OwnedValue::Null), pane.unit, which)
            }
            Edge::Unbounded | Edge::Current => Ok(OwnedValue::Null),
        };
        Ok(Self {
            start,
            end,
            groups,
            group: 0,
            from: edge(pane.start, "starting")?,
            to: edge(pane.end, "ending")?,
            low: start,
            high: start,
            runs: (pane.calls.iter())
                .map(|_| Running {
                    low: start,
                    high: start,
                    ..Running::default()
                })
                .collect(),
        })
    }

    fn held(&self) -> usize {
        let runs = self.runs.iter().map(|run| {
            let own = size_of::<Running>().saturating_add(run.state.size());
            own.saturating_add(run.best.len().saturating_mul(size_of::<usize>()))
        });
        let groups = self.groups.len().saturating_mul(size_of::<usize>());
        runs.fold(groups, usize::saturating_add)
    }

    /// The rows that are the same in the order as the current one.
    fn peers(&self) -> Range<usize> {
        let edge = |group: usize| self.groups.get(group).copied().unwrap_or(self.end);
        edge(self.group)..edge(self.group.saturating_add(1))
    }

    /// The rows from the start of the frame to its end. The end may be before.
    fn frame(
        &mut self,
        pane: &Pane,
        rows: &[Row],
        row: usize,
        spend: Spend<'_>,
    ) -> Result<Range<usize>> {
        if pane.unit == FrameUnit::Range {
            return self.range(pane, rows, row, spend);
        }
        let (unit, count) = if pane.unit == FrameUnit::Rows {
            (
                row.saturating_sub(self.start),
                self.end.saturating_sub(self.start),
            )
        } else {
            (self.group, self.groups.len().saturating_sub(1))
        };
        let at = |unit: usize| {
            if unit >= count {
                self.end
            } else if pane.unit == FrameUnit::Rows {
                self.start.saturating_add(unit)
            } else {
                self.groups.get(unit).copied().unwrap_or(self.end)
            }
        };
        let far = |value: &OwnedValue| usize::try_from(value.integer()).unwrap_or(usize::MAX);
        let after = unit.saturating_add(1);
        let start = match pane.start {
            Edge::Unbounded => self.start,
            Edge::Preceding(_) => at(unit.saturating_sub(far(&self.from))),
            Edge::Current => at(unit),
            Edge::Following(_) => at(unit.saturating_add(far(&self.from))),
        };
        let end = match pane.end {
            Edge::Unbounded => self.end,
            Edge::Preceding(_) => at(after.saturating_sub(far(&self.to))),
            Edge::Current => at(after),
            Edge::Following(_) => at(after.saturating_add(far(&self.to))),
        };
        Ok(start..end)
    }

    /// The same if the distance is one in values.
    fn range(
        &mut self,
        pane: &Pane,
        rows: &[Row],
        row: usize,
        spend: Spend<'_>,
    ) -> Result<Range<usize>> {
        let peers = self.peers();
        let key = |row: usize| {
            let (place, _) = pane.sorting.by.get(pane.partition)?;
            rows.get(row)?.get(*place as usize)
        };
        let null = OwnedValue::Null;
        let order = pane.sorting.by.get(pane.partition).map(|(_, order)| *order);
        let order = order.unwrap_or(SortOrder::plain(otf_sqldb_format::Collation::default()));
        let current = key(row).unwrap_or(&null);
        // Rounding must not move a value backwards.
        let ahead = |one: &OwnedValue, by, two: &OwnedValue| {
            order.compare(one, two).max(moved(one, by, two, &order))
        };
        let end = match pane.end {
            Edge::Unbounded => self.end,
            Edge::Current => peers.end,
            Edge::Preceding(_) | Edge::Following(_) => {
                while self.high < self.end {
                    let value = key(self.high).unwrap_or(&null);
                    let inside = if matches!(pane.end, Edge::Preceding(_)) {
                        ahead(value, &self.to, current).is_le()
                    } else {
                        ahead(current, &self.to, value).is_ge()
                    };
                    if !inside {
                        break;
                    }
                    spend(value.size())?;
                    self.high = self.high.saturating_add(1);
                }
                self.high
            }
        };
        let start = match pane.start {
            Edge::Unbounded => self.start,
            Edge::Current => peers.start,
            Edge::Preceding(_) | Edge::Following(_) => {
                while self.low < end {
                    let value = key(self.low).unwrap_or(&null);
                    let inside = if matches!(pane.start, Edge::Preceding(_)) {
                        ahead(value, &self.from, current).is_ge()
                    } else {
                        moved(current, &self.from, value, &order).is_le()
                    };
                    if inside {
                        break;
                    }
                    spend(value.size())?;
                    self.low = self.low.saturating_add(1);
                }
                self.low
            }
        };
        Ok(start..end)
    }

    /// The parts of a frame that are left when some rows are excluded.
    fn parts(&self, pane: &Pane, frame: &Range<usize>, row: usize) -> [Range<usize>; 3] {
        let next = row.saturating_add(1);
        let out = match pane.exclude {
            Exclude::NoOthers => return [frame.clone(), 0..0, 0..0],
            Exclude::CurrentRow => row..next,
            Exclude::Group | Exclude::Ties => self.peers(),
        };
        let own = if pane.exclude == Exclude::Ties && frame.contains(&row) {
            row..next
        } else {
            0..0
        };
        [
            frame.start..frame.end.min(out.start),
            own,
            frame.start.max(out.end)..frame.end,
        ]
    }
}

/// The rows of a query with windows.
#[derive(Debug, Default)]
pub(crate) struct Windows {
    sorter: Sorter,
    rows: Vec<Row>,
    next: usize,
    partition: Partition,
    /// The memory of the rows.
    taken: usize,
}

/// One value of a row, if it is there.
fn value(row: &Row, place: usize) -> OwnedValue {
    row.get(place).cloned().unwrap_or_default()
}

/// The arguments of a call for a row, and which of them are JSON.
fn arguments(call: &Call, row: &Row, width: usize) -> Vec<OwnedValue> {
    let places = (call.first as usize..).take(call.arguments as usize);
    let mut values: Vec<_> = places.clone().map(|place| value(row, place)).collect();
    mark(&mut values, places.map(|place| is_json(row, width, place)));
    values
}

/// Whether an aggregate wants a row.
fn wanted(call: &Call, row: &Row) -> bool {
    call.filter
        .is_none_or(|place| value(row, place as usize).truth() == Some(true))
}

/// What of a query stays the same while its rows are gone through.
struct Over<'a> {
    pane: &'a Pane,
    rows: &'a [Row],
    width: usize,
    longest: usize,
}

impl Over<'_> {
    /// Lets an aggregate see a row.
    fn add(
        &self,
        call: &Call,
        of: &Aggregate,
        run: &mut Running,
        place: usize,
        spend: Spend<'_>,
    ) -> Result<()> {
        let row = self.rows.get(place).ok_or_else(|| internal("a row"))?;
        spend(16)?;
        if !wanted(call, row) {
            return Ok(());
        }
        let values = arguments(call, row, self.width);
        spend(size(&values))?;
        if !(of.chooses() && self.slides()) {
            return run.state.see(of, &values, self.longest);
        }
        let new = value(row, call.first as usize);
        if new == OwnedValue::Null {
            return Ok(());
        }
        // Those that are no better will never be the best again. Of equal ones the
        // last is, as in SQLite.
        let own = of.own.first().ok_or_else(|| internal("an order"))?;
        while let Some(last) = run.best.back() {
            let order = self
                .rows
                .get(*last)
                .map(|row| own.compare(&new, &value(row, call.first as usize)));
            let worse = if of.function == Function::Least {
                order.is_some_and(Ordering::is_gt)
            } else {
                order.is_some_and(Ordering::is_lt)
            };
            if worse {
                break;
            }
            run.best.pop_back();
        }
        run.best.push_back(place);
        Ok(())
    }

    /// Whether the frame leaves rows behind.
    fn slides(&self) -> bool {
        self.pane.start != Edge::Unbounded && self.pane.exclude == Exclude::NoOthers
    }

    /// The result of an aggregate for the frame of a row.
    fn aggregate(
        &self,
        call: &Call,
        of: &Aggregate,
        run: &mut Running,
        partition: &Partition,
        (frame, parts): (&Range<usize>, &[Range<usize>; 3]),
        spend: Spend<'_>,
    ) -> Result<OwnedValue> {
        let pane = self.pane;
        if pane.exclude != Exclude::NoOthers {
            run.state = State::default();
            for place in parts.iter().cloned().flatten() {
                self.add(call, of, run, place, spend)?;
            }
            return run.state.peek(of, self.longest);
        }
        // The order in which rows come and go shows in the last digits of a sum. It is
        // that of SQLite.
        let preceding = |edge| matches!(edge, Edge::Preceding(_));
        let following = |edge| matches!(edge, Edge::Following(_));
        if pane.unit == FrameUnit::Groups && following(pane.start) && following(pane.end) {
            // As many groups as the frame has are in it, also before the first frame.
            let far = |value: &OwnedValue| usize::try_from(value.integer()).unwrap_or(usize::MAX);
            let apart = far(&partition.to).saturating_sub(far(&partition.from));
            let groups = &partition.groups;
            while run.high < frame.end {
                let next = groups.partition_point(|start| *start <= run.high);
                let old = next.checked_sub(apart.saturating_add(1));
                let old = old.and_then(|old| groups.get(old));
                let gone = old.map_or(partition.start, |old| *old);
                self.leave(call, of, run, gone.min(frame.start), spend)?;
                let end = groups.get(next).copied().unwrap_or(frame.end);
                self.grow(call, of, run, end.min(frame.end), spend)?;
            }
        }
        let first = match pane.start {
            Edge::Following(_) => pane.unit != FrameUnit::Rows,
            _ => pane.unit == FrameUnit::Range && preceding(pane.start) && preceding(pane.end),
        };
        if first {
            self.grow(call, of, run, frame.end, spend)?;
        }
        self.leave(call, of, run, frame.start, spend)?;
        if !first {
            // Rows that are in no frame are not seen at all.
            if frame.start > run.high {
                (run.low, run.high) = (frame.start, frame.start);
            }
            self.grow(call, of, run, frame.end, spend)?;
        }
        if of.chooses() && self.slides() {
            let best = run.best.front().and_then(|place| self.rows.get(*place));
            return Ok(best.map_or(OwnedValue::Null, |row| value(row, call.first as usize)));
        }
        spend(run.state.size())?;
        run.state.peek(of, self.longest)
    }

    /// Takes the rows before that one out again.
    fn leave(
        &self,
        call: &Call,
        of: &Aggregate,
        run: &mut Running,
        start: usize,
        spend: Spend<'_>,
    ) -> Result<()> {
        let gone = start.min(run.high);
        let mut anew = false;
        for place in run.low..gone {
            spend(16)?;
            let row = self.rows.get(place).ok_or_else(|| internal("a row"))?;
            if of.chooses() {
                if run.best.front() == Some(&place) {
                    run.best.pop_front();
                }
            } else if !anew && wanted(call, row) {
                let value = (call.arguments > 0).then(|| value(row, call.first as usize));
                anew = !run.state.forget(of, value.as_ref());
            }
        }
        run.low = run.low.max(gone);
        if anew {
            run.state = State::default();
            for place in run.low..run.high {
                self.add(call, of, run, place, spend)?;
            }
        }
        Ok(())
    }

    fn grow(
        &self,
        call: &Call,
        of: &Aggregate,
        run: &mut Running,
        end: usize,
        spend: Spend<'_>,
    ) -> Result<()> {
        while run.high < end {
            self.add(call, of, run, run.high, spend)?;
            run.high = run.high.saturating_add(1);
        }
        Ok(())
    }

    /// The results for a row, and which are JSON. Rows are asked for one by one.
    fn results(
        &self,
        partition: &mut Partition,
        row: usize,
        spend: Spend<'_>,
    ) -> Result<Vec<(OwnedValue, bool)>> {
        if row == 0 || row >= partition.end {
            *partition = Partition::new(self.pane, self.rows, row, spend)?;
        }
        while partition.peers().end <= row {
            partition.group = partition.group.saturating_add(1);
        }
        let framed = self.pane.calls.iter().any(|call| call.kind.has_frame());
        let frame = if framed {
            partition.frame(self.pane, self.rows, row, spend)?
        } else {
            0..0
        };
        let parts = partition.parts(self.pane, &frame, row);
        let mut runs = std::mem::take(&mut partition.runs);
        let mut results = Vec::with_capacity(runs.len());
        for (call, run) in self.pane.calls.iter().zip(&mut runs) {
            let mut json = false;
            let result = if let Kind::Aggregate(of) = &call.kind {
                json = matches!(
                    of.function,
                    Function::JsonArray { binary: false } | Function::JsonObject { binary: false }
                );
                self.aggregate(call, of, run, partition, (&frame, &parts), spend)?
            } else {
                self.single(call, partition, &parts, row)?
            };
            spend(result.size())?;
            results.push((result, json));
        }
        partition.runs = runs;
        Ok(results)
    }

    /// The result of a function that is only for windows.
    fn single(
        &self,
        call: &Call,
        partition: &Partition,
        parts: &[Range<usize>; 3],
        row: usize,
    ) -> Result<OwnedValue> {
        let first = call.first as usize;
        let peers = partition.peers();
        let count = partition.end.saturating_sub(partition.start);
        let number = row.saturating_sub(partition.start);
        let before = peers.start.saturating_sub(partition.start);
        let of = |place: usize| self.rows.get(place).map(|row| value(row, first));
        let own = |argument: usize| {
            let row = self.rows.get(row);
            row.map(|row| value(row, first.saturating_add(argument)))
                .unwrap_or_default()
        };
        let full = |part: &&Range<usize>| !part.is_empty();
        Ok(match call.kind {
            Kind::RowNumber => integer(number.saturating_add(1)),
            Kind::Rank => integer(before.saturating_add(1)),
            Kind::DenseRank => integer(partition.group.saturating_add(1)),
            Kind::PercentRank if count <= 1 => OwnedValue::real(0.0),
            Kind::PercentRank => part(before, count.saturating_sub(1)),
            Kind::CumeDist => part(peers.end.saturating_sub(partition.start), count),
            Kind::Ntile => {
                let tiles = of(partition.start).map_or(0, |value| value.integer());
                let tiles = usize::try_from(tiles).ok().filter(|tiles| *tiles > 0);
                let Some(tiles) = tiles else {
                    return Err(invalid("argument of ntile must be a positive integer"));
                };
                // The first ones have a row more.
                let small = count.checked_div(tiles).unwrap_or(0);
                let larger = count.checked_rem(tiles).unwrap_or(0);
                let large = small.saturating_add(1);
                let rows = larger.saturating_mul(large);
                let tile = if number < rows {
                    number.checked_div(large).unwrap_or(0)
                } else {
                    let left = number.saturating_sub(rows);
                    larger.saturating_add(left.checked_div(small).unwrap_or(0))
                };
                integer(tile.saturating_add(1))
            }
            Kind::First => {
                let first = parts.iter().find(full).map(|part| part.start);
                first.and_then(of).unwrap_or_default()
            }
            Kind::Last => {
                let last = parts.iter().rev().find(full);
                let last = last.map(|part| part.end.saturating_sub(1));
                last.and_then(of).unwrap_or_default()
            }
            Kind::Nth => {
                let wanted = own(1).adapted(Affinity::Numeric).whole();
                let Some(wanted) = wanted.filter(|wanted| *wanted > 0) else {
                    let why = "second argument to nth_value must be a positive integer";
                    return Err(invalid(why));
                };
                let wanted = usize::try_from(wanted).unwrap_or(usize::MAX);
                let mut left = wanted.saturating_sub(1);
                let mut found = None;
                for part in parts {
                    if left < part.len() {
                        found = Some(part.start.saturating_add(left));
                        break;
                    }
                    left = left.saturating_sub(part.len());
                }
                found.and_then(of).unwrap_or_default()
            }
            Kind::Lead | Kind::Lag => {
                let by = if call.arguments > 1 {
                    own(1)
                } else {
                    OwnedValue::Integer(1)
                };
                let operator = if matches!(call.kind, Kind::Lead) {
                    Binary::Add
                } else {
                    Binary::Subtract
                };
                let place = arithmetic(operator, &integer(number), &by).whole();
                let place = place.and_then(|place| usize::try_from(place).ok());
                let place = place.filter(|place| *place < count);
                match place.and_then(|place| of(partition.start.saturating_add(place))) {
                    Some(value) => value,
                    None if call.arguments > 2 => own(2),
                    None => OwnedValue::Null,
                }
            }
            Kind::Aggregate(_) => return Err(internal("a function of windows")),
        })
    }
}

/// A row with the results in it.
fn filled(pane: &Pane, row: &Row, width: usize, results: Vec<(OwnedValue, bool)>) -> Row {
    let mut marks: Vec<_> = (0..width).map(|place| is_json(row, width, place)).collect();
    let mut values: Vec<_> = row.iter().take(width).cloned().collect();
    for (call, (result, json)) in pane.calls.iter().zip(results) {
        let to = call.to as usize;
        if let (Some(value), Some(mark)) = (values.get_mut(to), marks.get_mut(to)) {
            (*value, *mark) = (result, json);
        }
    }
    mark(&mut values, marks.into_iter());
    values.into()
}

impl Windows {
    pub(crate) fn held(&self) -> usize {
        let held = self.taken.saturating_add(self.sorter.held());
        held.saturating_add(self.partition.held())
    }

    pub(crate) fn add(&mut self, of: &Windowing, row: Row, spend: Spend<'_>) -> Result<()> {
        let pane = of.panes.first().ok_or_else(|| internal("a window"))?;
        self.sorter.add(row, &pane.sorting, spend)
    }

    /// Sorts the rows, and calculates all windows but the last. `hold` is told what it
    /// takes meanwhile.
    pub(crate) fn finish(
        &mut self,
        of: &Windowing,
        longest: usize,
        spend: Spend<'_>,
        hold: &mut dyn FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let width = of.width as usize;
        let mut panes = of.panes.iter().peekable();
        while let Some(pane) = panes.next() {
            self.sorter.finish(&pane.sorting, &mut *spend)?;
            let mut rows = Vec::new();
            while let Some(row) = self.sorter.next() {
                rows.push(row);
            }
            self.taken = rows.iter().map(|row| size(row)).sum();
            let Some(next) = panes.peek() else {
                self.rows = rows;
                break;
            };
            self.sorter = Sorter::default();
            let over = Over {
                pane,
                rows: &rows,
                width,
                longest,
            };
            for (place, row) in rows.iter().enumerate() {
                let results = over.results(&mut self.partition, place, spend)?;
                let row = filled(pane, row, width, results);
                self.sorter.add(row, &next.sorting, &mut *spend)?;
                hold(self.held())?;
            }
        }
        (self.next, self.partition) = (0, Partition::default());
        Ok(())
    }

    /// The next row, with all results.
    pub(crate) fn next(
        &mut self,
        of: &Windowing,
        longest: usize,
        spend: Spend<'_>,
    ) -> Result<Option<Row>> {
        let pane = of.panes.last().ok_or_else(|| internal("a window"))?;
        let Some(row) = self.rows.get(self.next) else {
            return Ok(None);
        };
        let width = of.width as usize;
        let over = Over {
            pane,
            rows: &self.rows,
            width,
            longest,
        };
        let results = over.results(&mut self.partition, self.next, spend)?;
        self.next = self.next.saturating_add(1);
        Ok(Some(filled(pane, row, width, results)))
    }
}
