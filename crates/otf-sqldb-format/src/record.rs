use crate::bytes::split;
use crate::error::{Error, Result};
use crate::varint;

/// A stored value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value<'a> {
    /// `NULL`.
    Null,
    /// An integer.
    Integer(i64),
    /// A real, never NaN: SQLite reads that as `NULL`.
    Real(f64),
    /// Text. The file may hold bytes that are not UTF-8.
    Text(&'a [u8]),
    /// A blob.
    Blob(&'a [u8]),
}

/// A row or index entry: the types of its values, then their bytes.
#[derive(Debug, Clone, Copy)]
pub struct Record<'a> {
    types: &'a [u8],
    body: &'a [u8],
}

impl<'a> Record<'a> {
    /// Reads a whole payload. The values are checked as they are read.
    ///
    /// # Errors
    ///
    /// When it is shorter than its header.
    pub fn parse(payload: &'a [u8]) -> Result<Self> {
        let short = Error::Corrupt("a record shorter than its header");
        let (size, length) = varint::read(payload).ok_or(short)?;
        let size = usize::try_from(size).map_err(|_| short)?;
        let (header, body) = split(payload, size).ok_or(short)?;
        // The size counts its own bytes.
        let (_, types) = split(header, length).ok_or(short)?;
        if types.is_empty() && !body.is_empty() {
            return Err(Error::Corrupt("a record longer than its values"));
        }
        Ok(Self { types, body })
    }

    /// Its values, in order. After an error there are no more.
    ///
    /// Only what is read is checked. A damaged row can claim more values than
    /// its table has columns, and SQLite never notices those: to agree with it,
    /// read no more than the columns.
    #[must_use]
    pub fn values(&self) -> Values<'a> {
        Values {
            types: self.types,
            body: self.body,
            failed: false,
        }
    }
}

/// Makes a record of these values, each in as few bytes as it takes. Integers
/// are written as schema format 4 allows, and NaN as `NULL`.
#[must_use]
pub fn write_record(values: &[Value<'_>]) -> Vec<u8> {
    let (mut types, mut body) = (Vec::new(), Vec::new());
    for value in values {
        let kind = match value {
            Value::Null => 0,
            Value::Integer(0) => 8,
            Value::Integer(1) => 9,
            Value::Integer(value) => {
                let bits = 65_u32.saturating_sub((value ^ (value >> 63)).leading_zeros());
                let (kind, size) = match bits.div_ceil(8) {
                    size @ 0..=4 => (size, size),
                    5 | 6 => (5, 6),
                    _ => (6, 8),
                };
                let bytes = value.to_be_bytes();
                let skipped = 8_u32.saturating_sub(size);
                let skipped = usize::try_from(skipped).unwrap_or_default();
                body.extend(bytes.iter().skip(skipped));
                u64::from(kind)
            }
            Value::Real(value) if value.is_nan() => 0,
            Value::Real(value) => {
                body.extend(value.to_be_bytes());
                7
            }
            Value::Text(bytes) | Value::Blob(bytes) => {
                body.extend_from_slice(bytes);
                let first = if matches!(value, Value::Text(_)) {
                    13
                } else {
                    12
                };
                (bytes.len() as u64).saturating_mul(2).saturating_add(first)
            }
        };
        varint::write(kind, &mut types);
    }
    // The size of the types counts its own bytes.
    let mut record = Vec::new();
    let mut own = 1_u64;
    loop {
        record.clear();
        varint::write((types.len() as u64).saturating_add(own), &mut record);
        if record.len() as u64 == own {
            break;
        }
        own = own.saturating_add(1);
    }
    record.append(&mut types);
    record.append(&mut body);
    record
}

/// The values of a [`Record`].
#[derive(Debug, Clone)]
pub struct Values<'a> {
    types: &'a [u8],
    body: &'a [u8],
    failed: bool,
}

const RESERVED: Error = Error::Corrupt("a reserved record type");
const CUT: Error = Error::Corrupt("a record type cut short");
const SHORT: Error = Error::Corrupt("a record shorter than its values");
const LONG: Error = Error::Corrupt("a record longer than its values");

/// How many bytes a value of this type has.
fn size(kind: u64) -> Result<usize> {
    let size = match kind {
        0 | 8 | 9 => 0,
        1..=4 => kind,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => return Err(RESERVED),
        _ => kind.saturating_sub(12) / 2,
    };
    usize::try_from(size).map_err(|_| SHORT)
}

/// The value of this type that has these bytes.
fn decode(kind: u64, bytes: &[u8]) -> Value<'_> {
    match kind {
        1..=6 => Value::Integer(integer(bytes)),
        7 => {
            let real = f64::from_bits(integer(bytes).cast_unsigned());
            if real.is_nan() {
                Value::Null
            } else {
                Value::Real(real)
            }
        }
        8 => Value::Integer(0),
        9 => Value::Integer(1),
        0 | 10 | 11 => Value::Null,
        _ if kind.is_multiple_of(2) => Value::Blob(bytes),
        _ => Value::Text(bytes),
    }
}

impl<'a> Values<'a> {
    fn read(&mut self) -> Result<Value<'a>> {
        let (kind, length) = varint::read(self.types).ok_or(CUT)?;
        self.types = split(self.types, length).ok_or(CUT)?.1;
        let (bytes, rest) = split(self.body, size(kind)?).ok_or(SHORT)?;
        self.body = rest;
        if self.types.is_empty() && !self.body.is_empty() {
            return Err(LONG);
        }
        Ok(decode(kind, bytes))
    }
}

/// Where the values of a record are, found as they are asked for. For reading
/// some of many, in any order. It does not keep the record itself.
#[derive(Debug, Clone, Default)]
pub struct Places {
    /// The type and the first byte of each value met so far.
    found: Vec<(u64, usize)>,
    /// The next type, and where the types end.
    next: usize,
    end: usize,
    /// The first byte of the next value.
    body: usize,
}

impl Places {
    /// Starts on another record.
    ///
    /// # Errors
    ///
    /// As [`Record::parse`].
    pub fn start(&mut self, payload: &[u8]) -> Result<()> {
        let record = Record::parse(payload)?;
        self.found.clear();
        self.end = payload.len().saturating_sub(record.body.len());
        self.next = self.end.saturating_sub(record.types.len());
        self.body = self.end;
        Ok(())
    }

    /// A value of the record it was started on, by its place. `None` if the record
    /// has fewer. Checks those before it too, and none after.
    ///
    /// # Errors
    ///
    /// When the record is damaged up to there.
    #[inline]
    pub fn value<'a>(&mut self, payload: &'a [u8], place: usize) -> Result<Option<Value<'a>>> {
        while self.found.len() <= place && self.next < self.end {
            let types = payload.get(self.next..self.end).ok_or(CUT)?;
            let (kind, length) = varint::read(types).ok_or(CUT)?;
            let end = self.body.checked_add(size(kind)?).ok_or(SHORT)?;
            if end > payload.len() {
                return Err(SHORT);
            }
            let next = self.next.saturating_add(length);
            if next >= self.end && end < payload.len() {
                return Err(LONG);
            }
            self.found.push((kind, self.body));
            self.next = next;
            self.body = end;
        }
        let Some((kind, start)) = self.found.get(place).copied() else {
            return Ok(None);
        };
        let rest = payload.get(start..).ok_or(SHORT)?;
        let (bytes, _) = split(rest, size(kind)?).ok_or(SHORT)?;
        Ok(Some(decode(kind, bytes)))
    }
}

impl<'a> Iterator for Values<'a> {
    type Item = Result<Value<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.types.is_empty() {
            return None;
        }
        let value = self.read();
        self.failed = value.is_err();
        Some(value)
    }
}

/// Up to 8 bytes, the first of which has the sign.
fn integer(bytes: &[u8]) -> i64 {
    let negative = bytes.first().is_some_and(|byte| *byte >= 0x80);
    let start = if negative { -1 } else { 0 };
    bytes
        .iter()
        .fold(start, |value: i64, byte| value << 8 | i64::from(*byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(payload: &[u8]) -> Result<Vec<Value<'_>>> {
        Record::parse(payload)?.values().collect()
    }

    #[test]
    fn written_records() {
        let mut all = vec![
            Value::Null,
            Value::Real(-0.5),
            Value::Text(b"t"),
            Value::Blob(b""),
        ];
        for bit in 0..63 {
            for value in [(1_i64 << bit) - 1, 1 << bit] {
                all.extend([Value::Integer(value), Value::Integer(!value)]);
            }
        }
        all.extend([Value::Integer(i64::MAX), Value::Integer(i64::MIN)]);
        assert_eq!(values(&write_record(&all)).unwrap(), all);
        for (value, bytes) in [
            (Value::Integer(1), &[2, 9][..]),
            (Value::Integer(-1), &[2, 1, 0xff]),
            (Value::Integer(127), &[2, 1, 127]),
            (Value::Integer(128), &[2, 2, 0, 128]),
            (Value::Integer(-129), &[2, 2, 0xff, 0x7f]),
            (Value::Integer(1 << 31), &[2, 5, 0, 0, 0x80, 0, 0, 0]),
            (Value::Real(f64::NAN), &[2, 0]),
            (Value::Text(b"ab"), &[2, 17, b'a', b'b']),
        ] {
            assert_eq!(write_record(&[value]), bytes);
        }
        // Where the size of the types takes one byte more by counting itself.
        for count in [0, 125, 126, 127, 128, 16_381, 16_382, 16_383] {
            let nulls = vec![Value::Null; count];
            assert_eq!(values(&write_record(&nulls)).unwrap(), nulls, "{count}");
        }
    }

    #[test]
    fn every_type() {
        let mut payload = vec![12, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 14];
        payload.extend([0xff]);
        payload.extend([0x80, 0]);
        payload.extend([0x7f, 0xff, 0xff]);
        payload.extend([0xff, 0xff, 0xff, 0xfe]);
        payload.extend([0, 1, 0, 0, 0, 0]);
        payload.extend(i64::MIN.to_be_bytes());
        payload.extend(2.5_f64.to_be_bytes());
        payload.extend([0xab]);
        let expected = [
            Value::Null,
            Value::Integer(-1),
            Value::Integer(-32768),
            Value::Integer(0x7f_ffff),
            Value::Integer(-2),
            Value::Integer(1 << 32),
            Value::Integer(i64::MIN),
            Value::Real(2.5),
            Value::Integer(0),
            Value::Integer(1),
            Value::Blob(&[0xab]),
        ];
        assert_eq!(values(&payload).unwrap(), expected);
    }

    #[test]
    fn text_and_empty_values() {
        assert_eq!(values(&[2, 17, b'h', b'i']).unwrap(), [Value::Text(b"hi")]);
        let empty = [Value::Blob(b""), Value::Text(b"")];
        assert_eq!(values(&[3, 12, 13]).unwrap(), empty);
        assert_eq!(values(&[1]).unwrap(), []);
    }

    #[test]
    fn not_a_number_is_null() {
        let mut payload = vec![2, 7];
        payload.extend(f64::NAN.to_be_bytes());
        assert_eq!(values(&payload).unwrap(), [Value::Null]);
    }

    #[test]
    fn damaged_records() {
        for (payload, why) in [
            (&[][..], "a record shorter than its header"),
            (&[0x80], "a record shorter than its header"),
            // A header that does not even hold its own size.
            (&[0], "a record shorter than its header"),
            (&[3, 0], "a record shorter than its header"),
            (&[0xff; 9], "a record shorter than its header"),
            (&[2, 0x81], "a record type cut short"),
            (&[2, 1], "a record shorter than its values"),
            (&[2, 15], "a record shorter than its values"),
            (&[2, 10], "a reserved record type"),
            (&[2, 11], "a reserved record type"),
            (&[2, 1, 5, 5], "a record longer than its values"),
            (&[1, 5], "a record longer than its values"),
        ] {
            assert_eq!(values(payload), Err(Error::Corrupt(why)), "{payload:?}");
        }
        let huge = [10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        assert!(values(&huge).is_err());
    }

    #[test]
    fn nothing_follows_an_error() {
        let record = Record::parse(&[4, 1, 8, 8]).unwrap();
        let found: Vec<_> = record.values().collect();
        assert!(found.len() == 1 && found[0].is_err());
    }

    #[test]
    fn places_give_the_values_in_any_order() {
        let values = [
            Value::Integer(-70_000),
            Value::Text(b"text"),
            Value::Null,
            Value::Integer(1),
            Value::Real(2.5),
            Value::Blob(b"\0\xff"),
        ];
        let record = write_record(&values);
        let mut places = Places::default();
        for order in [[0, 1, 2, 3, 4, 5], [5, 4, 3, 2, 1, 0], [3, 3, 0, 5, 1, 2]] {
            places.start(&record).unwrap();
            for place in order {
                let value = places.value(&record, place).unwrap();
                assert_eq!(value, Some(values[place]));
            }
            assert_eq!(places.value(&record, 6), Ok(None));
        }
    }

    #[test]
    fn places_judge_damage_as_values_do() {
        let whole = write_record(&[Value::Integer(300), Value::Text(b"abc"), Value::Real(0.5)]);
        let mut places = Places::default();
        for at in 0..whole.len() {
            for byte in 0..=255 {
                let mut record = whole.clone();
                record[at] = byte;
                let started = places.start(&record);
                let Ok(parsed) = Record::parse(&record) else {
                    assert!(started.is_err());
                    continue;
                };
                started.unwrap();
                for (place, value) in parsed.values().enumerate() {
                    assert_eq!(places.value(&record, place).transpose(), Some(value));
                }
            }
        }
        // What was never asked for is not looked at.
        let cut = &whole[..whole.len() - 1];
        places.start(cut).unwrap();
        assert_eq!(places.value(cut, 1), Ok(Some(Value::Text(b"abc"))));
        assert!(places.value(cut, 2).is_err());
    }
}
