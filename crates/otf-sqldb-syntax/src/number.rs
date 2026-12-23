use crate::decimal::scaled;

/// What a text says as a number, read as SQLite does: from its first digit on, as
/// far as it makes sense.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Scanned {
    /// The number. 0 if there is none.
    pub value: f64,
    /// Whether it starts with a number.
    pub number: bool,
    /// Whether that number is written as an integer, without a point or exponent.
    pub integer: bool,
    /// Whether nothing but spaces follows.
    pub whole: bool,
    /// Whether it is the word `Inf`, which counts only where a number is needed.
    pub word: bool,
}

/// What SQLite takes for a space.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

fn digit(byte: Option<u8>) -> Option<u64> {
    byte.filter(u8::is_ascii_digit)
        .map(|byte| u64::from(byte.wrapping_sub(b'0')))
}

impl Scanned {
    /// Reads the text, up to its first NUL.
    #[must_use]
    pub fn of(text: &[u8]) -> Self {
        /// More digits than this times ten do not fit.
        const FULL: u64 = (u64::MAX - 9) / 10;

        let end = text.iter().position(|byte| *byte == 0);
        let text = text.get(..end.unwrap_or(text.len())).unwrap_or_default();
        let mut found = Self {
            value: 0.0,
            number: false,
            integer: true,
            whole: false,
            word: false,
        };
        let mut at = text.iter().take_while(|byte| is_space(**byte)).count();
        let peek = |at: usize| text.get(at).copied();
        let negative = peek(at) == Some(b'-');
        if matches!(peek(at), Some(b'-' | b'+')) {
            at = at.saturating_add(1);
        }
        // Digits that do not fit are not rounded, as in SQLite.
        let (mut digits, mut exponent) = (0_u64, 0_i64);
        while let Some(next) = digit(peek(at)) {
            found.number = true;
            if digits < FULL {
                digits = digits.saturating_mul(10).saturating_add(next);
            } else {
                exponent = exponent.saturating_add(1);
            }
            at = at.saturating_add(1);
        }
        if peek(at) == Some(b'.') {
            let after = at.saturating_add(1);
            if !found.number && digit(peek(after)).is_none() {
                return found;
            }
            at = after;
            found.integer = false;
            while let Some(next) = digit(peek(at)) {
                found.number = true;
                if digits < FULL {
                    digits = digits.saturating_mul(10).saturating_add(next);
                    exponent = exponent.saturating_sub(1);
                }
                at = at.saturating_add(1);
            }
        } else if !found.number {
            let rest = text.get(at..).unwrap_or_default();
            if rest.eq_ignore_ascii_case(b"inf") {
                let value = f64::INFINITY;
                found.value = if negative { -value } else { value };
                (found.number, found.integer) = (true, false);
                (found.whole, found.word) = (true, true);
            }
            return found;
        }
        if matches!(peek(at), Some(b'e' | b'E')) {
            let sign = at.saturating_add(1);
            let signed = matches!(peek(sign), Some(b'-' | b'+'));
            let mut next = sign.saturating_add(usize::from(signed));
            let mut power = 0_i64;
            if digit(peek(next)).is_some() {
                while let Some(digit) = digit(peek(next)) {
                    power = power.saturating_mul(10).saturating_add_unsigned(digit);
                    next = next.saturating_add(1);
                }
                let down = peek(sign) == Some(b'-');
                exponent =
                    exponent.saturating_add(if down { power.saturating_neg() } else { power });
                found.integer = false;
                at = next;
            }
        }
        let value = scaled(digits, exponent);
        found.value = if negative { -value } else { value };
        found.whole = text.iter().skip(at).all(|byte| is_space(*byte));
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_read_as_far_as_they_are_numbers() {
        // The value, and whether it is a number, an integer, whole, and a word.
        for (text, value, flags) in [
            ("", 0.0, "-i--"),
            ("12", 12.0, "niw-"),
            (" \t\n\u{b}\u{c}\r-12 \n", -12.0, "niw-"),
            ("+7", 7.0, "niw-"),
            ("- 7", 0.0, "-i--"),
            ("12abc", 12.0, "ni--"),
            ("1.5", 1.5, "n-w-"),
            (".5", 0.5, "n-w-"),
            ("5.", 5.0, "n-w-"),
            (".", 0.0, "-i--"),
            ("-.", 0.0, "-i--"),
            ("1e3", 1000.0, "n-w-"),
            ("1E-2 ", 0.01, "n-w-"),
            ("1e", 1.0, "ni--"),
            ("1e+", 1.0, "ni--"),
            ("1.5e+x", 1.5, "n---"),
            ("1e999999999999999999999", f64::INFINITY, "n-w-"),
            ("1e-999999999999999999999", 0.0, "n-w-"),
            ("0e999", 0.0, "n-w-"),
            ("inf", f64::INFINITY, "n-ww"),
            ("-INF", f64::NEG_INFINITY, "n-ww"),
            ("infinity", 0.0, "-i--"),
            ("nan", 0.0, "-i--"),
            ("0x10", 0.0, "ni--"),
            ("9223372036854775808", 9_223_372_036_854_775_808.0, "niw-"),
            ("1\u{0}2", 1.0, "niw-"),
            ("\u{0}2", 0.0, "-i--"),
        ] {
            let found = Scanned::of(text.as_bytes());
            let flag = |set, name| if set { name } else { '-' };
            let seen: String = [
                flag(found.number, 'n'),
                flag(found.integer, 'i'),
                flag(found.whole, 'w'),
                flag(found.word, 'w'),
            ]
            .iter()
            .collect();
            assert_eq!((found.value, &*seen), (value, flags), "{text:?}");
        }
    }

    #[test]
    fn digits_that_do_not_fit_only_count() {
        let long = "1".repeat(400);
        assert_eq!(Scanned::of(long.as_bytes()).value, f64::INFINITY);
        let zeros = format!("0.{}25", "0".repeat(300));
        assert_eq!(Scanned::of(zeros.as_bytes()).value, 2.5e-301);
        // With its twentieth digit this would be nearer to …994.
        let text = b"9007199254740993.0001";
        assert_eq!(Scanned::of(text).value, 9_007_199_254_740_992.0);
    }
}
