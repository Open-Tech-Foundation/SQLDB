//! Functions of many rows, and the groups of rows they are about.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::affinity::Affinity;
use crate::error::{ErrorKind, Result, invalid};
use crate::json::{self, Given};
use crate::sort::{Row, RowKey, Seen, SortOrder, Sorter, Sorting, is_json, mark, search, size};
use crate::value::OwnedValue;

/// The functions there are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Function {
    /// Of rows, or without an argument of all rows.
    Count,
    Sum,
    Total,
    Average,
    Least,
    Greatest,
    /// Texts, with a second one between them.
    Concat,
    /// JSON, perhaps as JSONB.
    JsonArray {
        binary: bool,
    },
    /// Of labels and values.
    JsonObject {
        binary: bool,
    },
}

impl Function {
    pub(crate) fn named(name: &str) -> Option<Self> {
        Some(match name {
            "count" => Self::Count,
            "sum" => Self::Sum,
            "total" => Self::Total,
            "avg" => Self::Average,
            "min" => Self::Least,
            "max" => Self::Greatest,
            "group_concat" | "string_agg" => Self::Concat,
            "json_group_array" => Self::JsonArray { binary: false },
            "jsonb_group_array" => Self::JsonArray { binary: true },
            "json_group_object" => Self::JsonObject { binary: false },
            "jsonb_group_object" => Self::JsonObject { binary: true },
            _ => return None,
        })
    }
}

/// One call in a query.
#[derive(Debug, Clone)]
pub(crate) struct Aggregate {
    pub function: Function,
    pub arguments: u32,
    pub distinct: bool,
    /// How its first argument is compared.
    pub own: Arc<[SortOrder]>,
    /// The values after the arguments that say in which order it sees the rows, if
    /// any.
    pub sorting: Sorting,
}

impl Aggregate {
    /// Whether the columns of the group are those of the row it chooses. Of several
    /// such the last one says so, as in SQLite.
    pub(crate) fn chooses(&self) -> bool {
        matches!(self.function, Function::Least | Function::Greatest)
    }

    /// Whether it needs one value of a row, or none, and nothing else about it.
    fn is_plain(&self) -> bool {
        let simple = matches!(
            self.function,
            Function::Count | Function::Sum | Function::Total | Function::Average
        );
        self.arguments <= 1
            && self.sorting.by.is_empty()
            && (self.chooses() || (simple && !self.distinct))
    }

    /// How many values it takes of a row.
    pub(crate) fn width(&self) -> usize {
        (self.arguments as usize).saturating_add(self.sorting.by.len())
    }
}

/// What the groups of a query are.
#[derive(Debug, Clone)]
pub(crate) struct Grouping {
    pub keys: Arc<[SortOrder]>,
    pub aggregates: Vec<Aggregate>,
    /// How many columns of one of its rows a group keeps.
    pub kept: u32,
}

/// A sum with an error term, step by step as SQLite does it (Kahan, Babuška,
/// Neumaier).
#[derive(Debug, Clone, Copy, Default)]
struct Sum {
    real: f64,
    error: f64,
    /// Exact, as long as all are integers and it fits.
    integer: i64,
    count: i64,
    approximate: bool,
    overflow: bool,
}

/// From here on an integer may not be a real.
const LARGE: i64 = 1 << 52;

#[allow(clippy::cast_precision_loss)]
pub(crate) fn real_of(integer: i64) -> f64 {
    integer as f64
}

/// Two integers that are reals, and together this one.
fn halves(integer: i64) -> (f64, f64) {
    if integer <= -LARGE || integer >= LARGE {
        let small = integer.wrapping_rem(16_384);
        (real_of(integer.wrapping_sub(small)), real_of(small))
    } else {
        (real_of(integer), 0.0)
    }
}

impl Sum {
    fn add_real(&mut self, value: f64) {
        let before = self.real;
        let sum = before + value;
        self.error += if before.abs() > value.abs() {
            (before - sum) + value
        } else {
            (value - sum) + before
        };
        self.real = sum;
    }

    fn add_integer(&mut self, value: i64) {
        let (large, small) = halves(value);
        self.add_real(large);
        if value <= -LARGE || value >= LARGE {
            self.add_real(small);
        }
    }

    fn approximate(&mut self) {
        if !self.approximate {
            self.approximate = true;
            (self.real, self.error) = halves(self.integer);
        }
    }

    /// A text that is a number counts as one.
    fn number(value: &OwnedValue) -> OwnedValue {
        match value {
            OwnedValue::Integer(value) => OwnedValue::Integer(*value),
            OwnedValue::Real(value) => OwnedValue::Real(*value),
            other => other.clone().adapted(Affinity::Numeric),
        }
    }

    /// Takes a value back out. Returns false if only a new sum can do that.
    fn back(&mut self, value: &OwnedValue) -> bool {
        let value = Self::number(value);
        if !self.real.is_finite() || !value.as_real().is_finite() {
            return false;
        }
        self.count = self.count.saturating_sub(1);
        if let OwnedValue::Integer(value) = value {
            if !self.approximate {
                if let Some(sum) = self.integer.checked_sub(value) {
                    self.integer = sum;
                    return true;
                }
                self.overflow = true;
                self.approximate();
            }
            if let Some(negated) = value.checked_neg() {
                self.add_integer(negated);
            } else {
                self.add_integer(i64::MAX);
                self.add_integer(1);
            }
            if self.overflow {
                self.integer = self.integer.wrapping_sub(value);
                // It fits again if the integer, which has lost all but its last bits,
                // is near.
                let off = self.real + self.error - real_of(self.integer);
                if (off / 18_446_744_073_709_551_616.0).abs() < 0.5 {
                    self.approximate = false;
                    self.overflow = false;
                }
            }
        } else {
            self.approximate();
            self.add_real(-value.as_real());
        }
        true
    }

    fn step(&mut self, value: &OwnedValue) {
        let value = Self::number(value);
        self.count = self.count.saturating_add(1);
        if let OwnedValue::Integer(value) = value {
            if !self.approximate {
                if let Some(sum) = self.integer.checked_add(value) {
                    self.integer = sum;
                    return;
                }
                self.overflow = true;
                self.approximate();
            }
            self.add_integer(value);
            if self.overflow {
                self.integer = self.integer.wrapping_add(value);
            }
        } else {
            self.approximate();
            self.overflow = false;
            self.add_real(value.as_real());
        }
    }

    fn total(&self) -> f64 {
        if !self.approximate {
            real_of(self.integer)
        } else if self.error.is_finite() {
            self.real + self.error
        } else {
            self.real
        }
    }

    fn result(&self) -> Result<OwnedValue> {
        if self.count == 0 {
            Ok(OwnedValue::Null)
        } else if !self.approximate {
            Ok(OwnedValue::Integer(self.integer))
        } else if self.overflow {
            Err(invalid("integer overflow"))
        } else {
            Ok(OwnedValue::real(self.total()))
        }
    }
}

/// What a function knows of the rows so far.
#[derive(Debug, Default)]
pub(crate) struct State {
    /// Also the count.
    sum: Sum,
    /// The least or the greatest.
    best: OwnedValue,
    /// Whether that is JSON that a function made.
    json: bool,
    text: Option<Vec<u8>>,
    /// The values there were, for `DISTINCT`.
    seen: Seen,
    /// What waits to be sorted: the arguments, then what orders them.
    waiting: Sorter,
    /// The memory it takes, without what waits.
    held: usize,
}

/// What a function of JSON adds to its text for a row, if anything.
fn piece(function: Function, row: &[OwnedValue], width: usize) -> Result<Option<Vec<u8>>> {
    let given = |place: usize| Given {
        value: row.get(place).cloned().unwrap_or_default(),
        json: is_json(row, width, place),
    };
    match function {
        Function::JsonArray { .. } => json::written_value(&given(0)).map(Some),
        Function::JsonObject { .. } => json::member(&given(0).value, &given(1)),
        _ => Ok(None),
    }
}

impl State {
    /// Takes the arguments of a row in, and which of them are JSON.
    pub(crate) fn see(
        &mut self,
        of: &Aggregate,
        values: &[OwnedValue],
        longest: usize,
    ) -> Result<()> {
        let width = of.arguments as usize;
        if matches!(
            of.function,
            Function::JsonArray { .. } | Function::JsonObject { .. }
        ) {
            if let Some(piece) = piece(of.function, values, width)? {
                self.step(of, &[OwnedValue::Text(piece.into())], longest)?;
            }
            return Ok(());
        }
        self.step(of, values.get(..width).unwrap_or_default(), longest)?;
        Ok(())
    }

    /// Takes a row back out. Returns false if it cannot, and must start anew.
    pub(crate) fn forget(&mut self, of: &Aggregate, value: Option<&OwnedValue>) -> bool {
        match (of.function, value) {
            (
                Function::Count | Function::Sum | Function::Total | Function::Average,
                Some(value),
            ) if *value == OwnedValue::Null => true,
            (Function::Count, _) => {
                self.sum.count = self.sum.count.saturating_sub(1);
                true
            }
            (Function::Sum | Function::Total | Function::Average, Some(value)) => {
                self.sum.back(value)
            }
            _ => false,
        }
    }

    /// The result for the rows so far.
    pub(crate) fn peek(&self, of: &Aggregate, longest: usize) -> Result<OwnedValue> {
        let state = Self {
            sum: self.sum,
            best: self.best.clone(),
            text: self.text.clone(),
            ..Self::default()
        };
        state.finish(of, longest, &mut |_| Ok(()))
    }

    /// Appends to its text, with something between it and what is there.
    fn append(&mut self, value: &[u8], between: &[u8], longest: usize) -> Result<()> {
        let too_long = || ErrorKind::Limit("the bytes of a value").into();
        let first = self.text.is_none();
        let text = self.text.get_or_insert_default();
        let before = text.len();
        let more = value.len().saturating_add(between.len());
        if before.saturating_add(more) > longest.saturating_add(between.len()) {
            return Err(too_long());
        }
        if !first {
            text.extend_from_slice(between);
        }
        text.extend_from_slice(value);
        if text.len() > longest {
            return Err(too_long());
        }
        let more = text.len().saturating_sub(before);
        self.held = self.held.saturating_add(more);
        Ok(())
    }

    /// The text of JSON, between its marks.
    fn json(self, [start, end]: [u8; 2], binary: bool, longest: usize) -> Result<OwnedValue> {
        let mut text = vec![start];
        text.extend(self.text.unwrap_or_default());
        text.push(end);
        if text.len() > longest {
            return Err(ErrorKind::Limit("the bytes of a value").into());
        }
        if !binary {
            return Ok(OwnedValue::Text(text.into()));
        }
        json::binary(&text)
    }

    /// Takes a row in. Returns whether it is the best so far.
    fn step(&mut self, of: &Aggregate, arguments: &[OwnedValue], longest: usize) -> Result<bool> {
        let Some(value) = arguments.first() else {
            self.sum.count = self.sum.count.saturating_add(1);
            return Ok(false);
        };
        if *value == OwnedValue::Null {
            // Any row is good while there is no value.
            return Ok(self.best == OwnedValue::Null);
        }
        match of.function {
            Function::Count => self.sum.count = self.sum.count.saturating_add(1),
            Function::Sum | Function::Total | Function::Average => self.sum.step(value),
            Function::Least | Function::Greatest => {
                let order = of.own.first().map(|own| own.compare(value, &self.best));
                let order = order.unwrap_or(Ordering::Equal);
                let better = if of.function == Function::Least {
                    order.is_lt()
                } else {
                    order.is_gt()
                };
                if self.best != OwnedValue::Null && !better {
                    return Ok(false);
                }
                let held = self.held.saturating_sub(self.best.size());
                self.held = held.saturating_add(value.size());
                self.best = value.clone();
                return Ok(true);
            }
            Function::JsonArray { .. } | Function::JsonObject { .. } => {
                // It is a piece of the text by now.
                let value = value.clone().into_bytes();
                self.append(&value, b",", longest)?;
            }
            Function::Concat => {
                let between: Arc<[u8]> = match arguments.get(1) {
                    None => b",".as_slice().into(),
                    Some(OwnedValue::Null) => [].into(),
                    Some(value) => value.clone().into_bytes(),
                };
                self.append(&value.clone().into_bytes(), &between, longest)?;
            }
        }
        Ok(false)
    }

    pub(crate) fn size(&self) -> usize {
        self.held.saturating_add(self.waiting.held())
    }

    fn finish(
        mut self,
        of: &Aggregate,
        longest: usize,
        spend: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<OwnedValue> {
        if !of.sorting.by.is_empty() {
            self.waiting.finish(&of.sorting, &mut *spend)?;
            while let Some(row) = self.waiting.next() {
                spend(size(&row))?;
                let arguments = row.get(..of.arguments as usize).unwrap_or_default();
                self.step(of, arguments, longest)?;
            }
        }
        match of.function {
            Function::JsonArray { binary } => return self.json(*b"[]", binary, longest),
            Function::JsonObject { binary } => return self.json(*b"{}", binary, longest),
            _ => {}
        }
        let sum = &self.sum;
        Ok(match of.function {
            Function::Count => OwnedValue::Integer(sum.count),
            Function::Sum => return sum.result(),
            Function::Total => OwnedValue::real(sum.total()),
            Function::Average if sum.count == 0 => OwnedValue::Null,
            Function::Average => OwnedValue::real(sum.total() / real_of(sum.count)),
            Function::Least | Function::Greatest => self.best,
            Function::Concat => self
                .text
                .map_or(OwnedValue::Null, |text| OwnedValue::Text(text.into())),
            // Done above.
            Function::JsonArray { .. } | Function::JsonObject { .. } => OwnedValue::Null,
        })
    }
}

#[derive(Debug)]
struct Group {
    states: Vec<State>,
    kept: Row,
}

/// The groups of a query, while its rows are read and after.
#[derive(Debug, Default)]
pub(crate) struct Groups {
    places: BTreeMap<RowKey, usize>,
    groups: Vec<Group>,
    /// The one the current row belongs to.
    current: usize,
    /// Whether the group should keep the columns of the current row.
    keep: bool,
    held: usize,
}

impl Groups {
    pub(crate) fn held(&self) -> usize {
        self.held
    }

    /// Goes to the group of a row if there is only one group, and the row is of that.
    /// Without keys any is.
    pub(crate) fn stays<'v>(&mut self, key: impl Iterator<Item = &'v OwnedValue>) -> bool {
        let mut places = self.places.iter();
        let (Some((own, place)), None) = (places.next(), places.next()) else {
            return false;
        };
        let same = own.is(key);
        if same {
            self.current = *place;
            self.keep = false;
        }
        same
    }

    /// Whether there is any.
    pub(crate) fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    /// The same as [`step`](Self::step) for a function that needs no more than this
    /// value, which is not JSON. Returns whether it is such a function.
    pub(crate) fn step_plain(
        &mut self,
        of: &Grouping,
        place: usize,
        value: Option<&OwnedValue>,
        longest: usize,
    ) -> Result<bool> {
        let state = self.groups.get_mut(self.current);
        let state = state.and_then(|group| group.states.get_mut(place));
        let (Some(aggregate), Some(state)) = (of.aggregates.get(place), state) else {
            return Ok(false);
        };
        if !aggregate.is_plain() {
            return Ok(false);
        }
        let before = state.size();
        let best = state.step(aggregate, value.map_or(&[], std::slice::from_ref), longest)?;
        if aggregate.chooses() {
            self.keep = best;
            if best {
                state.json = false;
            }
        }
        let held = self.held.saturating_sub(before);
        self.held = held.saturating_add(state.size());
        Ok(true)
    }

    /// Finds or makes the group of a row.
    pub(crate) fn enter(
        &mut self,
        of: &Grouping,
        row: Row,
        mut spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        spend(search(&row, self.groups.len()))?;
        let taken = size(&row);
        let key = RowKey {
            row,
            orders: Arc::clone(&of.keys),
        };
        let next = self.groups.len();
        self.current = *self.places.entry(key).or_insert(next);
        self.keep = self.current == next;
        if self.keep {
            let own = of.aggregates.len().saturating_mul(size_of::<State>());
            self.held = self.held.saturating_add(taken).saturating_add(own);
            self.groups.push(Group {
                states: of.aggregates.iter().map(|_| State::default()).collect(),
                kept: vec![OwnedValue::Null; of.kept as usize].into(),
            });
        }
        Ok(())
    }

    /// Lets a function see the current row: its arguments, then what orders them.
    /// Returns whether there is such a function.
    pub(crate) fn step(
        &mut self,
        of: &Grouping,
        place: usize,
        values: &[OwnedValue],
        longest: usize,
        mut spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<bool> {
        let state = self.groups.get_mut(self.current);
        let state = state.and_then(|group| group.states.get_mut(place));
        let (Some(aggregate), Some(state)) = (of.aggregates.get(place), state) else {
            return Ok(false);
        };
        let (row, width) = (values, aggregate.width());
        let values = values.get(..width).unwrap_or_default();
        let Some(arguments) = values.get(..aggregate.arguments as usize) else {
            return Ok(false);
        };
        let before = state.size();
        spend(size(arguments))?;
        // Equal values do not change which is the least, so none need be remembered.
        let new = !aggregate.distinct || aggregate.chooses() || {
            let row: Row = arguments.iter().take(1).cloned().collect();
            spend(search(&row, state.seen.len()))?;
            let taken = size(&row);
            let new = state.seen.insert(RowKey {
                row,
                orders: Arc::clone(&aggregate.own),
            });
            if new {
                state.held = state.held.saturating_add(taken);
            }
            new
        };
        let mut values = std::borrow::Cow::Borrowed(values);
        let mut wanted = new;
        if new
            && matches!(
                aggregate.function,
                Function::JsonArray { .. } | Function::JsonObject { .. }
            )
        {
            let piece = piece(aggregate.function, row, width)?;
            wanted = piece.is_some();
            if let (Some(piece), Some(first)) = (piece, values.to_mut().first_mut()) {
                spend(piece.len())?;
                *first = OwnedValue::Text(piece.into());
            }
        }
        if wanted && aggregate.sorting.by.is_empty() {
            let arguments = values.get(..aggregate.arguments as usize);
            let best = state.step(aggregate, arguments.unwrap_or_default(), longest)?;
            if aggregate.chooses() {
                self.keep = best;
                if best {
                    state.json = is_json(row, width, 0);
                }
            }
        } else if wanted {
            let values = values.into_owned().into();
            state.waiting.add(values, &aggregate.sorting, spend)?;
        }
        self.held = self
            .held
            .saturating_sub(before)
            .saturating_add(state.size());
        Ok(true)
    }

    /// Whether the columns of the current row are wanted.
    pub(crate) fn keeps(&self) -> bool {
        self.keep
    }

    pub(crate) fn keep(&mut self, row: Row) {
        if let Some(group) = self.groups.get_mut(self.current) {
            let before = size(&group.kept);
            self.held = self.held.saturating_sub(before).saturating_add(size(&row));
            group.kept = row;
        }
    }

    /// Gives the next group away: the results of its functions, then its columns.
    pub(crate) fn next(
        &mut self,
        of: &Grouping,
        longest: usize,
        mut spend: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<Vec<OwnedValue>>> {
        let Some((_, place)) = self.places.pop_first() else {
            return Ok(None);
        };
        let empty = Group {
            states: Vec::new(),
            kept: Row::default(),
        };
        let Some(group) = self.groups.get_mut(place) else {
            return Ok(None);
        };
        let group = std::mem::replace(group, empty);
        let last = self.places.is_empty();
        let width = of.kept as usize;
        let marks: Vec<bool> = (group.states.iter().zip(&of.aggregates))
            .map(|(state, aggregate)| match aggregate.function {
                Function::JsonArray { binary } | Function::JsonObject { binary } => !binary,
                _ => state.json,
            })
            .chain((0..width).map(|place| is_json(&group.kept, width, place)))
            .collect();
        let mut values = Vec::with_capacity(group.states.len().saturating_add(group.kept.len()));
        for (state, aggregate) in group.states.into_iter().zip(&of.aggregates) {
            self.held = self.held.saturating_sub(state.size());
            values.push(state.finish(aggregate, longest, &mut spend)?);
        }
        self.held = self.held.saturating_sub(size(&group.kept));
        values.extend(group.kept.into_iter().take(width));
        mark(&mut values, marks.into_iter());
        if last {
            // Others may come, if the rows are in the order of the groups.
            self.groups.clear();
            self.held = 0;
        }
        Ok(Some(values))
    }
}
