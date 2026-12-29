//! Rows held in memory: in order, or to know whether one was there before.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::Arc;

use otf_sqldb_format::Collation;

use crate::error::Result;
use crate::value::OwnedValue;

/// How one value of a row is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SortOrder {
    pub collation: Collation,
    pub descending: bool,
    pub nulls_first: bool,
}

impl SortOrder {
    /// Upwards, `NULL` first.
    pub(crate) fn plain(collation: Collation) -> Self {
        Self {
            collation,
            descending: false,
            nulls_first: true,
        }
    }

    pub(crate) fn compare(&self, one: &OwnedValue, two: &OwnedValue) -> Ordering {
        let nulls = (*one == OwnedValue::Null, *two == OwnedValue::Null);
        let first = if self.nulls_first {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        match nulls {
            (true, true) => Ordering::Equal,
            (true, false) => first,
            (false, true) => first.reverse(),
            (false, false) => {
                let order = one.borrowed().compare(&two.borrowed(), self.collation);
                if self.descending {
                    order.reverse()
                } else {
                    order
                }
            }
        }
    }
}

/// The values of a row.
pub(crate) type Row = Box<[OwnedValue]>;

/// The memory a row takes.
pub(crate) fn size(row: &[OwnedValue]) -> usize {
    row.iter()
        .map(|value| value.size().saturating_add(size_of::<OwnedValue>()))
        .fold(size_of::<Row>(), usize::saturating_add)
}

/// Says which values of a row are JSON that a function made, in one more value after
/// them. If none is, there is no such value.
pub(crate) fn mark(row: &mut Vec<OwnedValue>, json: impl Iterator<Item = bool>) {
    let marks: Vec<u8> = json.map(u8::from).collect();
    if marks.contains(&1) {
        row.push(OwnedValue::Blob(marks.into()));
    }
}

/// Whether a value of a row of so many is JSON that a function made.
pub(crate) fn is_json(row: &[OwnedValue], width: usize, place: usize) -> bool {
    match row.get(width) {
        Some(OwnedValue::Blob(marks)) => marks.get(place) == Some(&1),
        _ => false,
    }
}

/// Rows as keys, in their order.
#[derive(Debug, Clone)]
pub(crate) struct RowKey {
    pub row: Row,
    pub orders: Arc<[SortOrder]>,
}

impl Ord for RowKey {
    fn cmp(&self, other: &Self) -> Ordering {
        let values = self.row.iter().zip(&other.row);
        values
            .zip(self.orders.iter())
            .map(|((one, two), order)| order.compare(one, two))
            .find(|order| order.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

impl PartialOrd for RowKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RowKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for RowKey {}

impl RowKey {
    /// Whether the row starts with these values.
    pub(crate) fn is<'v>(&self, values: impl Iterator<Item = &'v OwnedValue>) -> bool {
        let mut pairs = self.row.iter().zip(values).zip(&*self.orders);
        pairs.all(|((own, value), order)| order.compare(own, value).is_eq())
    }
}

/// How much work it is to find a key among so many.
pub(crate) fn search(key: &[OwnedValue], among: usize) -> usize {
    let rounds = (among.max(1).ilog2() as usize).saturating_add(1);
    let bytes = key
        .iter()
        .map(OwnedValue::size)
        .fold(0, usize::saturating_add);
    bytes.saturating_add(16).saturating_mul(rounds)
}

/// The rows that were there before.
pub(crate) type Seen = BTreeSet<RowKey>;

/// How a sorter orders its rows: the places of the values that count.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sorting {
    pub by: Vec<(u32, SortOrder)>,
    /// How many values a row has.
    pub width: u32,
}

impl Sorting {
    fn compare(&self, one: &[OwnedValue], two: &[OwnedValue]) -> Ordering {
        for (place, order) in &self.by {
            let place = *place as usize;
            if let (Some(one), Some(two)) = (one.get(place), two.get(place)) {
                let order = order.compare(one, two);
                if order.is_ne() {
                    return order;
                }
            }
        }
        Ordering::Equal
    }
}

/// So many rows are sorted at once. More are merged step by step, so that the host
/// can stop it.
const RUN: usize = 256;

/// Sorts rows, equal ones in the order they came.
#[derive(Debug, Default)]
pub(crate) struct Sorter {
    /// Sorted, each longer than the one after it.
    runs: Vec<Vec<Row>>,
    /// Not sorted yet.
    new: Vec<Row>,
    /// How many of the first rows are wanted.
    most: Option<usize>,
    /// The memory it takes.
    held: usize,
    /// The rows still to be given, the next one last.
    left: Vec<Row>,
}

impl Sorter {
    pub(crate) fn new(most: Option<usize>) -> Self {
        Self {
            most,
            ..Self::default()
        }
    }

    pub(crate) fn held(&self) -> usize {
        self.held
    }

    pub(crate) fn add(
        &mut self,
        row: Row,
        sorting: &Sorting,
        spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        self.held = self.held.saturating_add(size(&row));
        self.new.push(row);
        if self.new.len() >= RUN {
            self.settle(sorting, false, spend)?;
        }
        Ok(())
    }

    /// Makes a run of the new rows, and merges those of like length, or all.
    fn settle(
        &mut self,
        sorting: &Sorting,
        all: bool,
        mut spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let mut run = std::mem::take(&mut self.new);
        // Each is compared about eight times.
        let bytes: usize = run.iter().map(|row| size(row)).sum();
        spend(bytes.saturating_mul(8))?;
        run.sort_by(|one, two| sorting.compare(one, two));
        self.cut(&mut run);
        while let Some(before) = self
            .runs
            .pop_if(|before| all || before.len() / 2 <= run.len())
        {
            run = self.merge(before, run, sorting, &mut spend)?;
        }
        self.runs.push(run);
        Ok(())
    }

    /// Drops what is behind the rows that are wanted.
    fn cut(&mut self, run: &mut Vec<Row>) {
        if let Some(most) = self.most {
            for row in run.drain(most.min(run.len())..) {
                self.held = self.held.saturating_sub(size(&row));
            }
        }
    }

    fn merge(
        &mut self,
        one: Vec<Row>,
        two: Vec<Row>,
        sorting: &Sorting,
        spend: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<Vec<Row>> {
        let mut merged = Vec::with_capacity(one.len().saturating_add(two.len()));
        let (mut one, mut two) = (one.into_iter().peekable(), two.into_iter().peekable());
        loop {
            let first = match (one.peek(), two.peek()) {
                (Some(first), Some(second)) => {
                    spend(size(first).min(size(second)))?;
                    // Of equal rows the older.
                    sorting.compare(first, second).is_le()
                }
                (first, _) => first.is_some(),
            };
            let next = if first { one.next() } else { two.next() };
            match next {
                Some(row) => merged.push(row),
                None => break,
            }
        }
        self.cut(&mut merged);
        Ok(merged)
    }

    /// Ends the adding.
    pub(crate) fn finish(
        &mut self,
        sorting: &Sorting,
        spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        self.settle(sorting, true, spend)?;
        self.left = self.runs.pop().unwrap_or_default();
        self.left.reverse();
        Ok(())
    }

    /// Gives the next row away.
    pub(crate) fn next(&mut self) -> Option<Row> {
        let row = self.left.pop()?;
        self.held = self.held.saturating_sub(size(&row));
        Some(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(count: i64, most: Option<usize>, order: SortOrder) -> (Vec<(i64, i64)>, usize) {
        let sorting = Sorting {
            by: vec![(0, order)],
            width: 2,
        };
        let mut sorter = Sorter::new(most);
        let mut held = 0;
        let mut state = 5_i64;
        for number in 0..count {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let row = [state.rem_euclid(97), number].map(OwnedValue::Integer);
            sorter.add(row.into(), &sorting, |_| Ok(())).unwrap();
            held = held.max(sorter.held());
        }
        sorter.finish(&sorting, |_| Ok(())).unwrap();
        let mut rows = Vec::new();
        while let Some(row) = sorter.next() {
            let [OwnedValue::Integer(key), OwnedValue::Integer(number)] = row[..] else {
                panic!("{row:?}");
            };
            rows.push((key, number));
        }
        assert_eq!(sorter.held(), 0);
        (rows, held)
    }

    #[test]
    fn rows_are_sorted_and_equal_ones_stay_in_order() {
        let up = SortOrder::plain(Collation::Binary);
        for count in [0, 1, 255, 256, 257, 5000] {
            let (rows, all) = sorted(count, None, up);
            assert_eq!(rows.len(), usize::try_from(count).unwrap());
            assert!(rows.is_sorted(), "{count}");
            for most in [1, 10, 300] {
                let (first, held) = sorted(count, Some(most), up);
                assert_eq!(first, rows[..most.min(rows.len())], "{count}, {most}");
                assert!(count < 5000 || held < all / 4, "{held} of {all}");
            }
        }
        let down = SortOrder {
            descending: true,
            ..up
        };
        let (rows, _) = sorted(5000, None, down);
        assert!(rows.is_sorted_by_key(|(key, number)| (-key, *number)));
    }

    #[test]
    fn a_long_sort_can_be_stopped() {
        let sorting = Sorting {
            by: vec![(0, SortOrder::plain(Collation::Binary))],
            width: 1,
        };
        let mut sorter = Sorter::default();
        for number in 0..2000 {
            let row = [OwnedValue::Integer(-number)].into();
            sorter.add(row, &sorting, |_| Ok(())).unwrap();
        }
        let mut left = 100;
        let stopped = sorter.finish(&sorting, |_| {
            left -= 1;
            if left == 0 {
                return Err(crate::error::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
        stopped.unwrap_err();
    }

    #[test]
    fn null_goes_where_it_is_told() {
        let (null, one) = (OwnedValue::Null, OwnedValue::Integer(1));
        for (descending, nulls_first) in
            [(false, true), (false, false), (true, true), (true, false)]
        {
            let order = SortOrder {
                collation: Collation::Binary,
                descending,
                nulls_first,
            };
            assert_eq!(order.compare(&null, &one).is_lt(), nulls_first);
            assert_eq!(order.compare(&one, &null).is_gt(), nulls_first);
            assert_eq!(order.compare(&null, &null), Ordering::Equal);
            assert_eq!(
                order.compare(&one, &OwnedValue::Integer(2)).is_gt(),
                descending
            );
        }
    }
}
