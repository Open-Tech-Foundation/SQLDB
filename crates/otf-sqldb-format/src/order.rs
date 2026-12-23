use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::record::{Record, Value};

/// How two texts compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Collation {
    /// Byte by byte.
    #[default]
    Binary,
    /// As `Binary`, with `A` to `Z` equal to `a` to `z`. Of texts that are alike up to
    /// a zero byte the shorter is less, whatever follows it, as in SQLite.
    NoCase,
    /// As `Binary`, without spaces at the end.
    RTrim,
}

impl Collation {
    /// Compares two texts.
    #[must_use]
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        match self {
            Self::Binary => left.cmp(right),
            Self::NoCase => {
                for (left, right) in left.iter().zip(right) {
                    let order = left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase());
                    if order.is_ne() {
                        return order;
                    }
                    if *left == 0 {
                        break;
                    }
                }
                left.len().cmp(&right.len())
            }
            Self::RTrim => trimmed(left).cmp(trimmed(right)),
        }
    }
}

fn trimmed(mut text: &[u8]) -> &[u8] {
    while let [rest @ .., b' '] = text {
        text = rest;
    }
    text
}

impl Value<'_> {
    /// SQLite's order: `NULL`, then numbers, then text, then blobs.
    #[must_use]
    pub fn compare(&self, other: &Self, collation: Collation) -> Ordering {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => left.cmp(right),
            (Self::Real(left), Self::Real(right)) => reals(*left, *right),
            (Self::Integer(left), Self::Real(right)) => mixed(*left, *right),
            (Self::Real(left), Self::Integer(right)) => mixed(*right, *left).reverse(),
            (Self::Text(left), Self::Text(right)) => collation.compare(left, right),
            (Self::Blob(left), Self::Blob(right)) => left.cmp(right),
            _ => self.class().cmp(&other.class()),
        }
    }

    fn class(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Integer(_) | Self::Real(_) => 1,
            Self::Text(_) => 2,
            Self::Blob(_) => 3,
        }
    }
}

/// NaN is never stored, but a caller could hold one. It sorts as `NULL` would.
fn reals(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right)
        .unwrap_or_else(|| right.is_nan().cmp(&left.is_nan()))
}

/// Compares exactly: a large integer has digits that a real cannot hold.
fn mixed(integer: i64, real: f64) -> Ordering {
    // 2⁶³, the first real above every integer.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if real.is_nan() || real < -LIMIT {
        return Ordering::Greater;
    }
    if real >= LIMIT {
        return Ordering::Less;
    }
    // In range, so this only drops the fraction.
    #[allow(clippy::cast_possible_truncation)]
    let whole = real as i64;
    integer
        .cmp(&whole)
        .then_with(|| reals(0.0, real - real.trunc()))
}

/// One value to look for in an index, and how the index orders its column.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyPart<'a> {
    /// The value.
    pub value: Value<'a>,
    /// How the column compares text.
    pub collation: Collation,
    /// Whether the column is `DESC`.
    pub descending: bool,
}

impl Record<'_> {
    /// Compares the record's first values with a key, in the order of the
    /// index. Values after those of the key do not count.
    ///
    /// # Errors
    ///
    /// When the record is damaged, or has fewer values than the key.
    pub fn compare(&self, key: &[KeyPart<'_>]) -> Result<Ordering> {
        let mut values = self.values();
        for part in key {
            let value = values
                .next()
                .ok_or(Error::Corrupt("an index entry with too few values"))??;
            let order = value.compare(&part.value, part.collation);
            if order.is_ne() {
                return Ok(if part.descending {
                    order.reverse()
                } else {
                    order
                });
            }
        }
        Ok(Ordering::Equal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_then_values() {
        let sorted = [
            Value::Null,
            Value::Real(f64::NEG_INFINITY),
            Value::Integer(i64::MIN),
            Value::Real(-1.5),
            Value::Integer(-1),
            Value::Real(-0.5),
            Value::Integer(0),
            Value::Real(0.5),
            // Neighbours that are one and the same as reals.
            Value::Integer((1 << 53) + 1),
            Value::Real(9_007_199_254_740_994.0),
            Value::Integer(i64::MAX),
            Value::Real(9_223_372_036_854_775_808.0),
            Value::Text(b""),
            Value::Text(b"a"),
            Value::Text(b"ab"),
            Value::Blob(b""),
            Value::Blob(b"a"),
        ];
        for (i, left) in sorted.iter().enumerate() {
            for (j, right) in sorted.iter().enumerate() {
                let order = left.compare(right, Collation::Binary);
                assert_eq!(order, i.cmp(&j), "{left:?} {right:?}");
            }
        }
        let equal = |left: Value<'_>, right| left.compare(&right, Collation::Binary).is_eq();
        assert!(equal(Value::Integer(3), Value::Real(3.0)));
        assert!(equal(Value::Real(-0.0), Value::Integer(0)));
        assert!(equal(Value::Real(-0.0), Value::Real(0.0)));
        let limit = Value::Real(-9_223_372_036_854_775_808.0);
        assert!(equal(Value::Integer(i64::MIN), limit));
    }

    #[test]
    fn collations() {
        use Collation::{Binary, NoCase, RTrim};
        assert_eq!(Binary.compare(b"a", b"B"), Ordering::Greater);
        assert_eq!(NoCase.compare(b"a", b"B"), Ordering::Less);
        assert_eq!(NoCase.compare(b"aBc", b"AbC"), Ordering::Equal);
        assert_eq!(NoCase.compare(b"ab", b"ABC"), Ordering::Less);
        assert_eq!(NoCase.compare(b"a\0b", b"A\0a"), Ordering::Equal);
        assert_eq!(NoCase.compare(b"a\0b", b"a\0aa"), Ordering::Less);
        assert_eq!(NoCase.compare(b"a\0z", b"ab"), Ordering::Less);
        assert_eq!(Binary.compare(b"a\0b", b"a\0aa"), Ordering::Greater);
        // Only English letters: É and é differ.
        assert_ne!(
            NoCase.compare("É".as_bytes(), "é".as_bytes()),
            Ordering::Equal
        );
        // Between the cases: `_` sorts before `a`, though after `A`.
        assert_eq!(NoCase.compare(b"_", b"A"), Ordering::Less);
        assert_eq!(RTrim.compare(b"a  ", b"a"), Ordering::Equal);
        assert_eq!(RTrim.compare(b"  ", b""), Ordering::Equal);
        assert_eq!(RTrim.compare(b" a", b"a"), Ordering::Less);
        assert_eq!(RTrim.compare(b"a\t", b"a"), Ordering::Greater);
    }

    #[test]
    fn keys() {
        let part = |value, descending| KeyPart {
            value,
            collation: Collation::Binary,
            descending,
        };
        // The values 1 and 'b'.
        let record = Record::parse(&[3, 9, 15, b'b']).unwrap();
        let compare = |key: &[_]| record.compare(key).unwrap();
        assert_eq!(compare(&[]), Ordering::Equal);
        assert_eq!(compare(&[part(Value::Integer(1), false)]), Ordering::Equal);
        assert_eq!(compare(&[part(Value::Integer(2), false)]), Ordering::Less);
        assert_eq!(compare(&[part(Value::Integer(2), true)]), Ordering::Greater);
        let one = part(Value::Integer(1), true);
        let text = part(Value::Text(b"a"), false);
        assert_eq!(compare(&[one, text]), Ordering::Greater);
        assert!(
            record
                .compare(&[one, part(Value::Text(b"b"), false), one])
                .is_err()
        );
    }
}
