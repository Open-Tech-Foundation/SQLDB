//! Values as statements calculate with them, by SQLite's rules.

use std::cmp::Ordering;
use std::sync::Arc;

use otf_sqldb_format::{Collation, Value};
use otf_sqldb_syntax::{Binary, Scanned, scaled};

use crate::affinity::Affinity;
use crate::resolved::Comparison;

/// A value of its own, not part of a page.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum OwnedValue {
    /// `NULL`.
    #[default]
    Null,
    /// An integer.
    Integer(i64),
    /// A real, never NaN.
    Real(f64),
    /// Text. A file may hold bytes that are not UTF-8.
    Text(Arc<[u8]>),
    /// A blob.
    Blob(Arc<[u8]>),
}

/// A number: what arithmetic is done with.
#[derive(Debug, Clone, Copy)]
enum Number {
    Integer(i64),
    Real(f64),
}

/// How much of a text an integer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// There is none at its start.
    Nothing,
    Whole,
    /// Something follows.
    Start,
    /// It has more than 64 bits. The nearest is given.
    TooLarge,
}

/// The integer a text starts with.
fn scan_integer(text: &[u8]) -> (i64, Fit) {
    let space = |byte: &u8| matches!(byte, b' ' | b'\t'..=b'\r');
    let start = text.iter().take_while(|byte| space(byte)).count();
    let text = text.get(start..).unwrap_or_default();
    let (negative, text) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let (digits, rest) = text.split_at_checked(digits).unwrap_or_default();
    let mut value = Some(0_i64);
    for digit in digits {
        let digit = i64::from(digit.wrapping_sub(b'0'));
        value = value
            .and_then(|value| value.checked_mul(10))
            .and_then(|value| {
                if negative {
                    value.checked_sub(digit)
                } else {
                    value.checked_add(digit)
                }
            });
    }
    match value {
        None => (if negative { i64::MIN } else { i64::MAX }, Fit::TooLarge),
        Some(_) if digits.is_empty() => (0, Fit::Nothing),
        Some(value) if rest.iter().all(space) => (value, Fit::Whole),
        Some(value) => (value, Fit::Start),
    }
}

/// The integer nearest to a real, toward zero.
fn truncated(real: f64) -> i64 {
    /// From here on SQLite takes the last integer.
    const LAST: f64 = 9_223_372_036_854_774_784.0;
    if real < -LAST {
        i64::MIN
    } else if real > LAST {
        i64::MAX
    } else {
        // In range, so this only drops the fraction.
        #[allow(clippy::cast_possible_truncation)]
        let whole = real as i64;
        whole
    }
}

/// The real nearest to an integer.
#[allow(clippy::cast_precision_loss)]
fn real_of(integer: i64) -> f64 {
    integer as f64
}

/// Whether a real is exactly an integer that is small enough to print alike.
fn same_number(real: f64, integer: i64) -> bool {
    const LIMIT: i64 = 1 << 51;
    real == 0.0 || (real_of(integer) == real && (-LIMIT..LIMIT).contains(&integer))
}

/// A real that is an integer, as one. `from_text` is stricter at the lower end.
fn whole(real: f64, from_text: bool) -> Option<i64> {
    let integer = truncated(real);
    let same = real_of(integer) == real
        && integer < i64::MAX
        && !(from_text && integer == i64::MIN)
        && (integer != 0 || real.is_sign_positive());
    same.then_some(integer)
}

/// The text of a real: at most 17 digits, fewer if they say the same.
pub(crate) fn write_real(real: f64) -> String {
    if real.is_infinite() {
        return if real > 0.0 { "Inf" } else { "-Inf" }.to_owned();
    }
    if real == 0.0 {
        return "0.0".to_owned();
    }
    let size = real.abs();
    let (number, power) = otf_sqldb_syntax::digits(size);
    let mut digits: Vec<u8> = number.to_string().into_bytes();
    for digit in &mut digits {
        *digit = digit.wrapping_sub(b'0');
    }
    // Where the point stands, counted from the first digit.
    let count = i64::try_from(digits.len()).unwrap_or(0);
    let mut point = count.saturating_add(power);

    let keep = |digits: &[u8], count: usize, more: u64| {
        let digits = digits.iter().take(count);
        let number = digits.fold(0_u64, |number, digit| {
            number.saturating_mul(10).saturating_add(u64::from(*digit))
        });
        let below = point.saturating_sub(i64::try_from(count).unwrap_or(0));
        scaled(number.saturating_add(more), below) == size
    };
    let is = |from: usize, to: usize, digit: u8| {
        let part = digits.get(from..to).unwrap_or_default();
        part.iter().all(|own| *own == digit)
    };
    let before = |end: usize, digit: u8| {
        let part = digits.get(..end).unwrap_or_default();
        part.iter()
            .rposition(|own| *own != digit)
            .map_or(0, |last| last.saturating_add(1))
    };
    let mut precision = 17;
    if is(14, 16, 9) {
        let count = before(14, 9);
        if keep(&digits, count, 1) {
            precision = count.saturating_add(1);
        }
    } else if point >= count || is(13, 16, 0) {
        let count = before(13, 0);
        if keep(&digits, count, 0) {
            precision = count.saturating_add(1);
        }
    }
    round(&mut digits, precision, &mut point);
    while digits.len() > 1 && digits.last() == Some(&0) {
        digits.pop();
    }
    let mut digits = digits
        .iter()
        .map(|digit| char::from(b'0'.wrapping_add(*digit)));
    let mut text = String::new();
    if real < 0.0 {
        text.push('-');
    }
    let exponent = point.saturating_sub(1);
    if !(-4..=16).contains(&exponent) {
        text.push(digits.next().unwrap_or('0'));
        text.push('.');
        let rest: String = digits.collect();
        text.push_str(if rest.is_empty() { "0" } else { &rest });
        let sign = if exponent < 0 { '-' } else { '+' };
        let exponent = exponent.unsigned_abs();
        text.push_str(&format!("e{sign}{exponent:02}"));
        return text;
    }
    if point <= 0 {
        text.push_str("0.");
        for _ in point..0 {
            text.push('0');
        }
        text.extend(digits);
        return text;
    }
    for _ in 0..point {
        text.push(digits.next().unwrap_or('0'));
    }
    text.push('.');
    let rest: String = digits.collect();
    text.push_str(if rest.is_empty() { "0" } else { &rest });
    text
}

/// Rounds to so many digits. Half goes up. A digit more in front moves the point.
fn round(digits: &mut Vec<u8>, count: usize, point: &mut i64) {
    let up = digits.get(count).is_some_and(|digit| *digit >= 5);
    digits.truncate(count);
    if !up {
        return;
    }
    for digit in digits.iter_mut().rev() {
        if *digit < 9 {
            *digit = digit.saturating_add(1);
            return;
        }
        *digit = 0;
    }
    digits.insert(0, 1);
    digits.truncate(count);
    *point = point.saturating_add(1);
}

impl From<Value<'_>> for OwnedValue {
    fn from(value: Value<'_>) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(value) => Self::Integer(value),
            Value::Real(value) => Self::real(value),
            Value::Text(bytes) => Self::Text(bytes.into()),
            Value::Blob(bytes) => Self::Blob(bytes.into()),
        }
    }
}

impl From<Option<bool>> for OwnedValue {
    fn from(truth: Option<bool>) -> Self {
        truth.map_or(Self::Null, |truth| Self::Integer(i64::from(truth)))
    }
}

impl From<bool> for OwnedValue {
    fn from(truth: bool) -> Self {
        Self::Integer(i64::from(truth))
    }
}

impl From<f64> for OwnedValue {
    /// Not a number is `NULL`, as in SQLite.
    fn from(value: f64) -> Self {
        Self::real(value)
    }
}

/// Values of these types, and the same or `NULL`.
macro_rules! from {
    ($($type:ty: $value:ident => $made:expr;)*) => {$(
        impl From<$type> for OwnedValue {
            fn from($value: $type) -> Self {
                $made
            }
        }

        impl From<Option<$type>> for OwnedValue {
            fn from(value: Option<$type>) -> Self {
                value.map_or(Self::Null, Self::from)
            }
        }
    )*};
}

from! {
    i64: value => Self::Integer(value);
    i32: value => Self::Integer(value.into());
    u32: value => Self::Integer(value.into());
    &str: text => Self::text(text);
    String: text => Self::Text(text.into_bytes().into());
    &[u8]: bytes => Self::Blob(bytes.into());
    Vec<u8>: bytes => Self::Blob(bytes.into());
}

impl From<Option<f64>> for OwnedValue {
    fn from(value: Option<f64>) -> Self {
        value.map_or(Self::Null, Self::from)
    }
}

impl From<Number> for OwnedValue {
    fn from(number: Number) -> Self {
        match number {
            Number::Integer(value) => Self::Integer(value),
            Number::Real(value) => Self::real(value),
        }
    }
}

impl OwnedValue {
    /// A text.
    #[must_use]
    pub fn text(text: &str) -> Self {
        Self::Text(text.as_bytes().into())
    }

    /// The same value, borrowed.
    #[must_use]
    pub fn borrowed(&self) -> Value<'_> {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(*value),
            Self::Real(value) => Value::Real(*value),
            Self::Text(bytes) => Value::Text(bytes),
            Self::Blob(bytes) => Value::Blob(bytes),
        }
    }

    pub(crate) fn real(value: f64) -> Self {
        if value.is_nan() {
            Self::Null
        } else {
            Self::Real(value)
        }
    }

    /// The bytes of a text or blob, 0 for any other.
    #[must_use]
    pub(crate) fn size(&self) -> usize {
        match self {
            Self::Text(bytes) | Self::Blob(bytes) => bytes.len(),
            _ => 0,
        }
    }

    /// Whether it counts as true. `None` for `NULL`.
    pub(crate) fn truth(&self) -> Option<bool> {
        match self {
            Self::Null => None,
            Self::Integer(value) => Some(*value != 0),
            Self::Real(value) => Some(*value != 0.0),
            Self::Text(bytes) | Self::Blob(bytes) => Some(Scanned::of(bytes).value != 0.0),
        }
    }

    /// As an integer, whatever it is.
    fn integer(&self) -> i64 {
        match self {
            Self::Null => 0,
            Self::Integer(value) => *value,
            Self::Real(value) => truncated(*value),
            Self::Text(bytes) | Self::Blob(bytes) => scan_integer(bytes).0,
        }
    }

    /// The real it starts with.
    pub(crate) fn as_real(&self) -> f64 {
        match self {
            Self::Null => 0.0,
            Self::Integer(value) => real_of(*value),
            Self::Real(value) => *value,
            Self::Text(bytes) | Self::Blob(bytes) => Scanned::of(bytes).value,
        }
    }

    /// As a number, whatever it is.
    fn number(&self) -> Number {
        match self {
            Self::Null => Number::Integer(0),
            Self::Integer(value) => Number::Integer(*value),
            Self::Real(value) => Number::Real(*value),
            Self::Text(bytes) | Self::Blob(bytes) => {
                let scanned = Scanned::of(bytes);
                let (integer, fit) = scan_integer(bytes);
                let fits = fit != Fit::TooLarge
                    && (fit == Fit::Whole || !(scanned.number && scanned.whole));
                if scanned.integer && fits {
                    Number::Integer(integer)
                } else {
                    Number::Real(scanned.value)
                }
            }
        }
    }

    /// A text that is a number, as one. With `integers`, `1.0` is 1.
    fn from_text(bytes: &[u8], integers: bool) -> Option<Number> {
        let scanned = Scanned::of(bytes);
        if !scanned.number || !scanned.whole || scanned.word {
            return None;
        }
        let real = scanned.value;
        if scanned.integer {
            let near = truncated(real);
            if same_number(real, near) {
                return Some(Number::Integer(near));
            }
            if let (integer, Fit::Whole) = scan_integer(bytes) {
                return Some(Number::Integer(integer));
            }
        }
        let integer = if integers { whole(real, true) } else { None };
        Some(integer.map_or(Number::Real(real), Number::Integer))
    }

    /// The bytes of it as text. Those of a blob are its own.
    pub(crate) fn into_bytes(self) -> Arc<[u8]> {
        match self {
            Self::Null => Arc::default(),
            Self::Integer(value) => value.to_string().into_bytes().into(),
            Self::Real(value) => write_real(value).into_bytes().into(),
            Self::Text(bytes) | Self::Blob(bytes) => bytes,
        }
    }

    /// As a column of this affinity takes it.
    #[must_use]
    pub fn converted(self, affinity: Affinity) -> Self {
        let value = match (affinity, self) {
            (Affinity::Blob, value) => return value,
            (Affinity::Text, value @ (Self::Integer(_) | Self::Real(_))) => {
                return Self::Text(value.into_bytes());
            }
            (Affinity::Text, value) => return value,
            (_, Self::Text(bytes)) => match Self::from_text(&bytes, true) {
                Some(number) => number.into(),
                None => return Self::Text(bytes),
            },
            (_, Self::Real(real)) => whole(real, false).map_or(Self::Real(real), Self::Integer),
            (_, value) => value,
        };
        if affinity == Affinity::Real {
            value.into_real()
        } else {
            value
        }
    }

    /// The same, but an integer becomes a real.
    pub(crate) fn into_real(self) -> Self {
        match self {
            Self::Integer(value) => Self::Real(real_of(value)),
            value => value,
        }
    }

    /// `CAST(… AS …)`
    pub(crate) fn cast(self, affinity: Affinity) -> Self {
        match (affinity, self) {
            (_, Self::Null) => Self::Null,
            (Affinity::Blob, value) => Self::Blob(value.into_bytes()),
            (Affinity::Text, value) => Self::Text(value.into_bytes()),
            (Affinity::Integer, value) => Self::Integer(value.integer()),
            (Affinity::Real, Self::Text(bytes) | Self::Blob(bytes)) => {
                Self::Real(Scanned::of(&bytes).value)
            }
            (Affinity::Real, value) => value.into_real(),
            (Affinity::Numeric, Self::Text(bytes) | Self::Blob(bytes)) => {
                let scanned = Scanned::of(&bytes);
                let (integer, fit) = scan_integer(&bytes);
                if scanned.integer && fit != Fit::TooLarge {
                    return Self::Integer(integer);
                }
                let near = truncated(scanned.value);
                if same_number(scanned.value, near) {
                    Self::Integer(near)
                } else {
                    Self::Real(scanned.value)
                }
            }
            (Affinity::Numeric, value) => value,
        }
    }

    /// As a whole number, if it is one.
    pub(crate) fn whole(&self) -> Option<i64> {
        match self {
            Self::Real(real) => {
                // 2⁶³, the first real above every integer.
                let limit = 9_223_372_036_854_775_808.0;
                let integer = truncated(*real);
                let within = (-limit..limit).contains(real);
                (within && real_of(integer) == *real).then_some(integer)
            }
            value => match value.clone().converted(Affinity::Numeric) {
                Self::Integer(integer) => Some(integer),
                _ => None,
            },
        }
    }

    /// `-a`
    pub(crate) fn negated(&self) -> Self {
        match self {
            Self::Null => Self::Null,
            _ => arithmetic(Binary::Subtract, &Self::Integer(0), self),
        }
    }

    /// `~a`
    pub(crate) fn inverted(&self) -> Self {
        match self {
            Self::Null => Self::Null,
            _ => Self::Integer(!self.integer()),
        }
    }

    /// What a comparison with a column of this kind makes of it.
    pub(crate) fn adapted(self, affinity: Affinity) -> Self {
        match (affinity, &self) {
            (Affinity::Text, Self::Integer(_) | Self::Real(_)) => Self::Text(self.into_bytes()),
            (Affinity::Numeric | Affinity::Integer | Affinity::Real, Self::Text(bytes)) => {
                Self::from_text(bytes, false).map_or(self, Self::from)
            }
            _ => self,
        }
    }

    /// The last row number in a range that ends at this value: the least, or with
    /// `high` the greatest. `None` if there is none.
    pub(crate) fn row_edge(&self, high: bool, exclusive: bool) -> Option<i64> {
        match self {
            Self::Null => None,
            Self::Integer(value) => match (exclusive, high) {
                (false, _) => Some(*value),
                (true, false) => value.checked_add(1),
                (true, true) => value.checked_sub(1),
            },
            Self::Real(value) => {
                // 2⁶³, the first real above every integer.
                let limit = 9_223_372_036_854_775_808.0;
                let within = if high { value.floor() } else { value.ceil() };
                if within >= limit {
                    return high.then_some(i64::MAX);
                }
                if within < -limit {
                    return (!high).then_some(i64::MIN);
                }
                #[allow(clippy::cast_possible_truncation)]
                let whole = within as i64;
                let exclusive = exclusive && within == *value;
                Self::Integer(whole).row_edge(high, exclusive)
            }
            // They are above every number.
            Self::Text(_) | Self::Blob(_) => high.then_some(i64::MAX),
        }
    }

    /// Its order beside another, after what the comparison changes both to.
    pub(crate) fn compared(&self, other: &Self, how: Comparison) -> Ordering {
        let changed = |value: &Self| match (how.affinity, value) {
            (Some(Affinity::Text), Self::Integer(_) | Self::Real(_)) => {
                Some(Self::Text(value.clone().into_bytes()))
            }
            (Some(Affinity::Numeric | Affinity::Integer | Affinity::Real), Self::Text(bytes)) => {
                Self::from_text(bytes, false).map(Self::from)
            }
            _ => None,
        };
        // Two numbers stay so.
        let texts = matches!(self, Self::Text(_)) || matches!(other, Self::Text(_));
        let (one, two) = if texts {
            (changed(self), changed(other))
        } else {
            (None, None)
        };
        let one = one.as_ref().unwrap_or(self).borrowed();
        one.compare(&two.as_ref().unwrap_or(other).borrowed(), how.collation)
    }
}

/// A calculation with two numbers or their bits. `NULL` if one of them is.
pub(crate) fn arithmetic(operator: Binary, left: &OwnedValue, right: &OwnedValue) -> OwnedValue {
    if matches!(left, OwnedValue::Null) || matches!(right, OwnedValue::Null) {
        return OwnedValue::Null;
    }
    match operator {
        Binary::BitAnd => return OwnedValue::Integer(left.integer() & right.integer()),
        Binary::BitOr => return OwnedValue::Integer(left.integer() | right.integer()),
        Binary::ShiftLeft => return OwnedValue::Integer(shift(left.integer(), right.integer())),
        Binary::ShiftRight => {
            let by = right.integer().saturating_neg();
            return OwnedValue::Integer(shift(left.integer(), by));
        }
        _ => {}
    }
    let (one, two) = (left.number(), right.number());
    if let (Number::Integer(one), Number::Integer(two)) = (one, two) {
        let exact = match operator {
            Binary::Add => one.checked_add(two),
            Binary::Subtract => one.checked_sub(two),
            Binary::Multiply => one.checked_mul(two),
            _ if two == 0 => return OwnedValue::Null,
            Binary::Divide => one.checked_div(two),
            _ => Some(one.checked_rem(two).unwrap_or(0)),
        };
        if let Some(exact) = exact {
            return OwnedValue::Integer(exact);
        }
    }
    // A text is read again: `-0` keeps its sign.
    let (a, b) = (left.as_real(), right.as_real());
    OwnedValue::real(match operator {
        Binary::Add => a + b,
        Binary::Subtract => a - b,
        Binary::Multiply => a * b,
        Binary::Divide if b == 0.0 => return OwnedValue::Null,
        Binary::Divide => a / b,
        _ => match (left.integer(), right.integer()) {
            (_, 0) => return OwnedValue::Null,
            (one, two) => real_of(one.checked_rem(two).unwrap_or(0)),
        },
    })
}

/// To the left, or for a negative number to the right, where the sign stays.
fn shift(value: i64, by: i64) -> i64 {
    let count = u32::try_from(by.unsigned_abs()).unwrap_or(64);
    if by >= 0 {
        value.checked_shl(count).unwrap_or(0)
    } else {
        value.checked_shr(count).unwrap_or(value >> 63)
    }
}

/// `a || b`, unless it has more bytes than `most`.
pub(crate) fn joined(left: &OwnedValue, right: &OwnedValue, most: usize) -> Option<OwnedValue> {
    if matches!(left, OwnedValue::Null) || matches!(right, OwnedValue::Null) {
        return Some(OwnedValue::Null);
    }
    let (left, right) = (left.clone().into_bytes(), right.clone().into_bytes());
    if left.len().saturating_add(right.len()) > most {
        return None;
    }
    Some(OwnedValue::Text([&*left, &*right].concat().into()))
}

/// How equal values of no particular type compare.
pub(crate) const PLAIN: Comparison = Comparison {
    affinity: None,
    collation: Collation::Binary,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reals_are_written_as_sqlite_does() {
        for (real, text) in [
            (0.0, "0.0"),
            (-0.0, "0.0"),
            (1.0, "1.0"),
            (-1.5, "-1.5"),
            (0.1, "0.1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (49.47, "49.47"),
            (123_456_789.125, "123456789.125"),
            (130_658_835_204.567_8, "130658835204.56779"),
            (1e15, "1000000000000000.0"),
            (1e16, "10000000000000000.0"),
            (1e17, "1.0e+17"),
            (1e-4, "0.0001"),
            (1e-5, "1.0e-05"),
            (1.25e100, "1.25e+100"),
            (5e-324, "4.9406564584124654e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (9_007_199_254_740_993.0, "9007199254740992.0"),
            (f64::INFINITY, "Inf"),
            (f64::NEG_INFINITY, "-Inf"),
        ] {
            assert_eq!(write_real(real), text, "{real:e}");
        }
    }

    #[test]
    fn integers_are_read_from_the_start_of_a_text() {
        for (text, value, fit) in [
            ("", 0, Fit::Nothing),
            ("x", 0, Fit::Nothing),
            ("-", 0, Fit::Nothing),
            (" 12 ", 12, Fit::Whole),
            ("+12x", 12, Fit::Start),
            ("1 2", 1, Fit::Start),
            ("00000000000000000000012", 12, Fit::Whole),
            ("9223372036854775807", i64::MAX, Fit::Whole),
            ("9223372036854775808", i64::MAX, Fit::TooLarge),
            ("-9223372036854775808", i64::MIN, Fit::Whole),
            ("-9223372036854775809", i64::MIN, Fit::TooLarge),
        ] {
            assert_eq!(scan_integer(text.as_bytes()), (value, fit), "{text:?}");
        }
    }

    #[test]
    fn ranges_of_row_numbers_end_inside() {
        let real = OwnedValue::Real;
        let whole = OwnedValue::Integer;
        let (least, most) = (Some(i64::MIN), Some(i64::MAX));
        // Above, from, below and up to a value.
        for (value, edges) in [
            (OwnedValue::Null, [None; 4]),
            (whole(5), [Some(6), Some(5), Some(4), Some(5)]),
            (whole(i64::MAX), [None, most, Some(i64::MAX - 1), most]),
            (whole(i64::MIN), [Some(i64::MIN + 1), least, None, least]),
            (real(5.0), [Some(6), Some(5), Some(4), Some(5)]),
            (real(1.5), [Some(2), Some(2), Some(1), Some(1)]),
            (real(-1.5), [Some(-1), Some(-1), Some(-2), Some(-2)]),
            (real(-0.0), [Some(1), Some(0), Some(-1), Some(0)]),
            (real(9_223_372_036_854_775_808.0), [None, None, most, most]),
            (
                real(-9_223_372_036_854_775_808.0),
                [Some(i64::MIN + 1), least, None, least],
            ),
            (real(f64::INFINITY), [None, None, most, most]),
            (real(f64::NEG_INFINITY), [least, least, None, None]),
            (OwnedValue::text("5"), [None, None, most, most]),
            (OwnedValue::Blob([].into()), [None, None, most, most]),
        ] {
            let found = [(false, true), (false, false), (true, true), (true, false)];
            let found = found.map(|(high, exclusive)| value.row_edge(high, exclusive));
            assert_eq!(found, edges, "{value:?}");
        }
    }

    #[test]
    fn what_overflows_becomes_real_and_never_fails() {
        let (one, zero) = (OwnedValue::Integer(1), OwnedValue::Integer(0));
        let (least, most) = (OwnedValue::Integer(i64::MIN), OwnedValue::Integer(i64::MAX));
        let minus = OwnedValue::Integer(-1);
        let large = OwnedValue::Real(9_223_372_036_854_775_808.0);
        use Binary as B;
        assert_eq!(arithmetic(B::Add, &most, &one), large);
        assert_eq!(arithmetic(B::Divide, &least, &minus), large);
        assert_eq!(arithmetic(B::Remainder, &least, &minus), zero);
        assert_eq!(least.negated(), large);
        for operator in [B::Divide, B::Remainder] {
            assert_eq!(arithmetic(operator, &one, &zero), OwnedValue::Null);
            let zero = OwnedValue::Real(0.0);
            assert_eq!(arithmetic(operator, &one, &zero), OwnedValue::Null);
        }
        let infinite = OwnedValue::Real(f64::INFINITY);
        assert_eq!(
            arithmetic(B::Subtract, &infinite, &infinite),
            OwnedValue::Null
        );
        for (by, left, right) in [
            (0, -5, -5),
            (1, -10, -3),
            (63, i64::MIN, -1),
            (64, 0, -1),
            (i64::MAX, 0, -1),
            (-1, -3, -10),
            (i64::MIN, -1, 0),
        ] {
            let (value, by) = (OwnedValue::Integer(-5), OwnedValue::Integer(by));
            let left = OwnedValue::Integer(left);
            assert_eq!(arithmetic(B::ShiftLeft, &value, &by), left, "{by:?}");
            let right = OwnedValue::Integer(right);
            assert_eq!(arithmetic(B::ShiftRight, &value, &by), right, "{by:?}");
        }
    }
}
