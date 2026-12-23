//! Reals as decimal digits, rounded as SQLite rounds them.

use otf_sqldb_syntax::{digits, scaled};

/// The digits of a real, without its sign.
pub(crate) struct Decimal {
    /// Each from 0 to 9. At least one, and the last is 0 only if it is alone.
    pub digits: Vec<u8>,
    /// Where the point stands, counted from the first digit.
    pub point: i64,
}

impl Decimal {
    /// Rounds to `round` digits, or if that is not above 0, to so many behind the
    /// point. There are never more than `most`. The real must be finite.
    pub(crate) fn of(real: f64, mut round: i64, most: i64) -> Self {
        if real == 0.0 {
            return Self {
                digits: vec![0],
                point: 1,
            };
        }
        let size = real.abs();
        let wanted = match u8::try_from(round) {
            Ok(few @ 1..=15) => few.saturating_add(3),
            _ => 18,
        };
        let (number, power) = digits(size, wanted);
        let mut all: Vec<u8> = number.to_string().into_bytes();
        for digit in &mut all {
            *digit = digit.wrapping_sub(b'0');
        }
        let count = i64::try_from(all.len()).unwrap_or(0);
        let mut own = Self {
            digits: all,
            point: count.saturating_add(power),
        };
        if round <= 0 {
            round = own.point.saturating_sub(round);
            if round == 0 && own.digits.first().is_some_and(|digit| *digit >= 5) {
                round = 1;
                own.digits.insert(0, 0);
                own.point = own.point.saturating_add(1);
            }
        }
        if round > 0 && (round < count || count > most) {
            round = round.min(most);
            if round == 17 {
                round = own.shortest(size, count);
            }
            own.round(usize::try_from(round).unwrap_or(0));
        }
        while own.digits.len() > 1 && own.digits.last() == Some(&0) {
            own.digits.pop();
        }
        own
    }

    /// How many digits to round to so that they still say the same, if a few do. If not,
    /// 17.
    fn shortest(&self, size: f64, count: i64) -> i64 {
        let digits = &self.digits;
        let same = |count: usize, more: u64| {
            let digits = digits.iter().take(count);
            let number = digits.fold(0_u64, |number, digit| {
                number.saturating_mul(10).saturating_add(u64::from(*digit))
            });
            let below = self.point.saturating_sub(i64::try_from(count).unwrap_or(0));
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
        let found = if is(14, 16, 9) {
            let few = before(14, 9);
            same(few, 1).then_some(few)
        } else if self.point >= count || is(13, 16, 0) {
            let few = before(13, 0);
            same(few, 0).then_some(few)
        } else {
            None
        };
        let found = found.and_then(|few| i64::try_from(few).ok());
        found.map_or(17, |few| few.saturating_add(1))
    }

    /// Rounds to so many digits. Half goes up. A digit more in front moves the point.
    fn round(&mut self, count: usize) {
        let up = self.digits.get(count).is_some_and(|digit| *digit >= 5);
        self.digits.truncate(count);
        if !up {
            return;
        }
        for digit in self.digits.iter_mut().rev() {
            if *digit < 9 {
                *digit = digit.saturating_add(1);
                return;
            }
            *digit = 0;
        }
        self.digits.insert(0, 1);
        self.point = self.point.saturating_add(1);
    }
}

/// The text of a real: at most 17 digits, fewer if they say the same.
pub(crate) fn write_real(real: f64) -> String {
    if real.is_infinite() {
        return if real > 0.0 { "Inf" } else { "-Inf" }.to_owned();
    }
    let Decimal { digits, point } = Decimal::of(real, 17, 17);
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
