//! `format()`, and what is written the same way, as SQLite's `printf` does it.

use crate::error::{ErrorKind, Result};
use crate::pattern::before_nul;
use crate::real::Decimal;
use crate::value::OwnedValue;

/// How a value is to be written: what stands between `%` and the letter.
#[derive(Debug, Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Spec {
    /// `-`
    pub left: bool,
    /// `+` or a space, for numbers that are not negative.
    pub plus: Option<u8>,
    /// `#`
    pub alternate: bool,
    /// `!`: count characters, not bytes, and write reals to their last digit.
    pub exact: bool,
    /// `0`
    pub zeros: bool,
    /// `,`
    pub thousands: bool,
    pub width: i64,
    pub precision: Option<i64>,
}

/// The most digits behind a point.
const DIGITS: i64 = 100_000_000;

/// A text of limited length.
pub(crate) struct Writer {
    bytes: Vec<u8>,
    most: usize,
}

fn size(bytes: &[u8]) -> i64 {
    i64::try_from(bytes.len()).unwrap_or(i64::MAX)
}

fn continues(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

/// The bytes that only go on with a character.
fn continuing(text: &[u8]) -> i64 {
    let count = text.iter().filter(|byte| continues(**byte)).count();
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// The start of a text: so many bytes or, if `exact`, characters.
fn start(text: &[u8], count: i64, exact: bool) -> &[u8] {
    let count = usize::try_from(count).unwrap_or(0);
    let mut end = count.min(text.len());
    if exact {
        end = 0;
        for _ in 0..count {
            let Some(first) = text.get(end) else { break };
            end = end.saturating_add(1);
            if *first >= 0xc0 {
                while text.get(end).is_some_and(|byte| continues(*byte)) {
                    end = end.saturating_add(1);
                }
            }
        }
    }
    text.get(..end).unwrap_or(text)
}

/// So many characters. For JSON SQLite counts them so that bytes which only go on with
/// a character, but follow none, come on top.
fn json_start(text: &[u8], count: i64) -> &[u8] {
    let (mut at, mut end) = (0, usize::try_from(count).unwrap_or(0));
    while at < end.min(text.len()) {
        if text.get(at).copied().is_some_and(continues) {
            end = end.saturating_add(1);
        }
        at = at.saturating_add(1);
    }
    while text.get(end).copied().is_some_and(continues) {
        end = end.saturating_add(1);
    }
    text.get(..end).unwrap_or(text)
}

impl Writer {
    pub(crate) fn new(most: usize) -> Self {
        Self {
            bytes: Vec::new(),
            most,
        }
    }

    pub(crate) fn finish(self) -> Vec<u8> {
        self.bytes
    }

    /// Whether so many bytes more are allowed.
    fn fits(&self, more: i64) -> Result<usize> {
        let more = usize::try_from(more.max(0)).unwrap_or(usize::MAX);
        if self.bytes.len().saturating_add(more) > self.most {
            return Err(ErrorKind::Limit("the bytes of a value").into());
        }
        Ok(more)
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<()> {
        self.fits(size(bytes))?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    fn fill(&mut self, byte: u8, count: i64) -> Result<()> {
        let count = self.fits(count)?;
        let size = self.bytes.len().saturating_add(count);
        self.bytes.resize(size, byte);
        Ok(())
    }

    /// A text, with spaces up to a width.
    fn field(&mut self, text: &[u8], spec: Spec) -> Result<()> {
        let spaces = spec.width.saturating_sub(size(text));
        if !spec.left {
            self.fill(b' ', spaces)?;
        }
        self.push(text)?;
        if spec.left {
            self.fill(b' ', spaces)?;
        }
        Ok(())
    }

    /// The same. With `exact` the width counts characters.
    fn text(&mut self, text: &[u8], mut spec: Spec) -> Result<()> {
        if spec.exact && spec.width > 0 {
            spec.width = spec.width.saturating_add(continuing(text));
        }
        self.field(text, spec)
    }

    /// `%d` and its like.
    fn integer(&mut self, letter: u8, value: i64, mut spec: Spec) -> Result<()> {
        let (base, prefix): (u64, &[u8]) = match letter {
            b'o' => (8, b"0"),
            b'x' | b'p' => (16, b"0x"),
            b'X' => (16, b"0X"),
            _ => (10, b""),
        };
        let signed = matches!(letter, b'd' | b'i' | b'r');
        let (mut left, sign) = match (signed, value < 0) {
            (true, true) => (value.unsigned_abs(), Some(b'-')),
            (true, false) => (value.unsigned_abs(), spec.plus),
            (false, _) => (value.cast_unsigned(), None),
        };
        let prefix = if spec.alternate && left != 0 {
            prefix
        } else {
            b""
        };
        let mut precision = spec.precision.unwrap_or(-1);
        if spec.zeros {
            spec.width = spec.width.saturating_sub(size(prefix));
            precision = precision.max(spec.width.saturating_sub(i64::from(sign.is_some())));
        }
        self.fits(precision)?;
        // From the last to the first.
        let mut text = Vec::new();
        if letter == b'r' {
            let tens = left / 10 % 10;
            let ending = match left % 10 {
                1 if tens != 1 => b"ts",
                2 if tens != 1 => b"dn",
                3 if tens != 1 => b"dr",
                _ => b"ht",
            };
            text.extend_from_slice(ending);
        }
        loop {
            let digit = char::from_digit(
                u32::try_from(left.checked_rem(base).unwrap_or(0)).unwrap_or(0),
                16,
            );
            let digit = digit.unwrap_or('0');
            let digit = if letter == b'x' {
                digit
            } else {
                digit.to_ascii_uppercase()
            };
            text.push(u8::try_from(digit).unwrap_or(b'0'));
            left = left.checked_div(base).unwrap_or(0);
            if left == 0 {
                break;
            }
        }
        let digits = text.len().max(usize::try_from(precision).unwrap_or(0));
        text.resize(digits, b'0');
        if spec.thousands && matches!(letter, b'd' | b'i' | b'u') {
            let groups: Vec<&[u8]> = text.chunks(3).collect();
            text = groups.join(&b',');
        }
        text.extend(sign);
        text.extend(prefix.iter().rev());
        text.reverse();
        self.field(&text, spec)
    }

    /// `%f`, `%e` and `%g`.
    pub(crate) fn real(&mut self, letter: u8, value: f64, spec: Spec) -> Result<()> {
        let mut precision = spec.precision.unwrap_or(6).min(DIGITS);
        let mut kind = letter.to_ascii_lowercase();
        let round = match kind {
            b'f' => precision.saturating_neg(),
            b'g' => {
                precision = precision.max(1);
                precision
            }
            _ => precision.saturating_add(1),
        };
        let mut decimal = Decimal {
            digits: vec![9],
            point: 1000,
        };
        if value.is_finite() {
            decimal = Decimal::of(value, round, if spec.exact { 20 } else { 16 });
        } else if !spec.zeros {
            let mut text: Vec<u8> = if value < 0.0 { Some(b'-') } else { spec.plus }
                .into_iter()
                .collect();
            text.extend_from_slice(b"Inf");
            return self.field(&text, spec);
        }
        let Decimal { digits, point } = decimal;
        // With `#`, what shows as zero is not negative.
        let shows_zero = spec.alternate && spec.plus.is_none() && kind == b'f' && point <= round;
        let sign = match value < 0.0 {
            true if shows_zero => None,
            true => Some(b'-'),
            false => spec.plus,
        };
        let exponent = point.saturating_sub(1);
        let short = if kind == b'g' {
            precision = precision.saturating_sub(1);
            if exponent < -4 || exponent > precision {
                kind = b'e';
            } else {
                precision = precision.saturating_sub(exponent);
                kind = b'f';
            }
            !spec.alternate
        } else {
            spec.exact
        };
        let mut before = if kind == b'e' { 0 } else { exponent };
        let needed = before.max(0).saturating_add(precision);
        self.fits(needed.saturating_add(spec.width))?;

        let mut text: Vec<u8> = sign.into_iter().collect();
        let mut digits = digits.iter().map(|digit| b'0'.wrapping_add(*digit));
        if before < 0 {
            text.push(b'0');
        }
        while before >= 0 {
            text.push(digits.next().unwrap_or(b'0'));
            if spec.thousands && before % 3 == 0 && before > 1 {
                text.push(b',');
            }
            before = before.saturating_sub(1);
        }
        let point = precision > 0 || spec.alternate || spec.exact;
        if point {
            text.push(b'.');
        }
        // Zeros before the first digit that counts.
        while before < -1 && precision > 0 {
            text.push(b'0');
            before = before.saturating_add(1);
            precision = precision.saturating_sub(1);
        }
        while precision > 0 {
            match digits.next() {
                Some(digit) => text.push(digit),
                None if short => break,
                None => text.push(b'0'),
            }
            precision = precision.saturating_sub(1);
        }
        if short && point {
            while text.last() == Some(&b'0') {
                text.pop();
            }
            if text.last() == Some(&b'.') {
                if spec.exact {
                    text.push(b'0');
                } else {
                    text.pop();
                }
            }
        }
        if kind == b'e' {
            text.push(if letter.is_ascii_uppercase() {
                b'E'
            } else {
                b'e'
            });
            let sign = if exponent < 0 { '-' } else { '+' };
            let power = format!("{sign}{:02}", exponent.unsigned_abs());
            text.extend_from_slice(power.as_bytes());
        }
        if spec.zeros && !spec.left {
            let sign = usize::from(sign.is_some());
            let (sign, rest) = text.split_at_checked(sign).unwrap_or_default();
            self.push(sign)?;
            self.fill(b'0', spec.width.saturating_sub(size(&text)))?;
            return self.push(rest);
        }
        self.field(&text, spec)
    }

    /// `%q`, `%Q` and `%w`: a text in which quotes are doubled.
    fn quoted(&mut self, letter: u8, text: Option<&[u8]>, spec: Spec) -> Result<()> {
        let whole = letter == b'Q' && text.is_some();
        let quote = if letter == b'w' { b'"' } else { b'\'' };
        let text = text.unwrap_or(if letter == b'Q' { b"NULL" } else { b"(NULL)" });
        let text = match spec.precision {
            Some(count) => start(text, count, spec.exact),
            None => text,
        };
        self.fits(size(text))?;
        let controls = text.iter().any(|byte| *byte < b' ');
        let escape = spec.alternate && letter != b'w' && (controls || letter == b'q');
        let called = escape && letter == b'Q';
        let mut out = Vec::with_capacity(text.len());
        if called {
            out.extend_from_slice(b"unistr('");
        } else if whole {
            out.push(b'\'');
        }
        for byte in text {
            match byte {
                0..b' ' if escape => out.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
                b'\\' if escape => out.extend_from_slice(b"\\\\"),
                _ if *byte == quote => out.extend_from_slice(&[quote, quote]),
                _ => out.push(*byte),
            }
        }
        if whole {
            out.push(b'\'');
        }
        if called {
            out.push(b')');
        }
        self.text(&out, spec)
    }

    /// `%J`, and `%j` without the quotes: a text as JSON writes it.
    fn json(&mut self, letter: u8, text: Option<&[u8]>, spec: Spec) -> Result<()> {
        let quote = letter == b'J';
        let mut out = Vec::new();
        if let Some(text) = text {
            let text = match spec.precision {
                Some(count) if spec.exact => json_start(text, count),
                Some(count) => start(text, count, false),
                None => text,
            };
            self.fits(size(text))?;
            if quote {
                out.push(b'"');
            }
            for byte in text {
                match byte {
                    b'"' | b'\\' => out.extend_from_slice(&[b'\\', *byte]),
                    8 => out.extend_from_slice(b"\\b"),
                    9 => out.extend_from_slice(b"\\t"),
                    10 => out.extend_from_slice(b"\\n"),
                    12 => out.extend_from_slice(b"\\f"),
                    13 => out.extend_from_slice(b"\\r"),
                    0..b' ' => out.extend_from_slice(format!("\\u{byte:04x}").as_bytes()),
                    _ => out.push(*byte),
                }
            }
            if quote {
                out.push(b'"');
            }
        } else if quote {
            out.extend_from_slice(b"null");
        }
        self.text(&out, spec)
    }

    /// `%c`: the first character of a text, as often as the precision says.
    fn character(&mut self, text: Option<&[u8]>, mut spec: Spec) -> Result<()> {
        let text = text.unwrap_or_default();
        let mut bytes = text.iter().copied();
        let first = bytes.next().unwrap_or(0);
        let mut one = vec![first];
        if first >= 0xc0 {
            one.extend(bytes.take(3).take_while(|byte| continues(*byte)));
        }
        spec.exact = true;
        let times = spec.precision.unwrap_or(1);
        if times > 1 {
            let more = times.saturating_sub(1);
            spec.width = spec.width.saturating_sub(more);
            if spec.width > 1 && !spec.left {
                self.fill(b' ', spec.width.saturating_sub(1))?;
                spec.width = 0;
            }
            let count = self.fits(more.saturating_mul(size(&one)))?;
            self.bytes.extend(one.iter().copied().cycle().take(count));
        }
        self.text(&one, spec)
    }
}

/// The arguments after the format. One that is missing is 0 or `NULL`.
struct Arguments<'a>(std::slice::Iter<'a, OwnedValue>);

impl Arguments<'_> {
    fn integer(&mut self) -> i64 {
        self.0.next().map_or(0, OwnedValue::integer)
    }

    /// The same as a width or precision, which SQLite cuts to 32 bits.
    fn count(&mut self) -> i64 {
        #[allow(clippy::cast_possible_truncation)]
        let count = self.integer() as i32;
        count.into()
    }

    fn text(&mut self) -> Option<std::sync::Arc<[u8]>> {
        match self.0.next() {
            None | Some(OwnedValue::Null) => None,
            Some(value) => Some(value.clone().into_bytes()),
        }
    }
}

/// `format(…)`. `None` if there is no format.
pub(crate) fn format(arguments: &[OwnedValue], most: usize) -> Result<Option<Vec<u8>>> {
    let (Some(format), rest) = (arguments.first(), arguments.get(1..)) else {
        return Ok(None);
    };
    if *format == OwnedValue::Null {
        return Ok(None);
    }
    let format = format.clone().into_bytes();
    let format = before_nul(&format);
    let mut arguments = Arguments(rest.unwrap_or_default().iter());
    let mut out = Writer::new(most);
    let mut at = 0_usize;
    // 0 is behind the end.
    let peek = |at: usize| format.get(at).copied().unwrap_or(0);
    let number = |at: &mut usize| {
        let mut number = 0_u32;
        while peek(*at).is_ascii_digit() {
            let digit = peek(*at).wrapping_sub(b'0');
            number = number.wrapping_mul(10).wrapping_add(digit.into());
            *at = at.saturating_add(1);
        }
        i64::from(number & 0x7fff_ffff)
    };
    loop {
        let rest = format.get(at..).unwrap_or_default();
        let plain = rest.iter().position(|byte| *byte == b'%');
        let plain = rest.get(..plain.unwrap_or(rest.len())).unwrap_or_default();
        out.push(plain)?;
        at = at.saturating_add(plain.len());
        if peek(at) == 0 {
            break;
        }
        at = at.saturating_add(1);
        if peek(at) == 0 {
            out.push(b"%")?;
            break;
        }
        let mut spec = Spec::default();
        // An `l` changes nothing, but ends this.
        let ends = |at: &mut usize| {
            for _ in 0..2 {
                if peek(*at) == b'l' {
                    *at = at.saturating_add(1);
                }
            }
        };
        loop {
            match peek(at) {
                b'-' => spec.left = true,
                b'+' => spec.plus = Some(b'+'),
                b' ' => spec.plus = Some(b' '),
                b'#' => spec.alternate = true,
                b'!' => spec.exact = true,
                b'0' => spec.zeros = true,
                b',' => spec.thousands = true,
                b'1'..=b'9' | b'*' => {
                    if peek(at) == b'*' {
                        spec.width = arguments.count();
                        if spec.width < 0 {
                            spec.left = true;
                            // The least of 32 bits has no opposite.
                            let width = spec.width.saturating_neg();
                            spec.width = if width > 0x7fff_ffff { 0 } else { width };
                        }
                        at = at.saturating_add(1);
                    } else {
                        spec.width = number(&mut at);
                    }
                    if !matches!(peek(at), b'.' | b'l') {
                        break;
                    }
                    continue;
                }
                b'.' => {
                    at = at.saturating_add(1);
                    let precision = if peek(at) == b'*' {
                        at = at.saturating_add(1);
                        let count = arguments.count().saturating_abs();
                        (count <= 0x7fff_ffff).then_some(count)
                    } else {
                        Some(number(&mut at))
                    };
                    spec.precision = precision;
                    if peek(at) != b'l' {
                        break;
                    }
                    continue;
                }
                b'l' => {
                    ends(&mut at);
                    break;
                }
                _ => break,
            }
            at = at.saturating_add(1);
        }
        let letter = peek(at);
        at = at.saturating_add(1);
        match letter {
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' | b'p' | b'r' => {
                out.integer(letter, arguments.integer(), spec)?;
            }
            b'f' | b'e' | b'E' | b'g' | b'G' => {
                let value = arguments.0.next().map_or(0.0, OwnedValue::as_real);
                out.real(letter, value, spec)?;
            }
            b'n' => {}
            b'%' => out.field(b"%", spec)?,
            b'c' | b's' | b'z' | b'q' | b'Q' | b'w' | b'j' | b'J' => {
                let text = arguments.text();
                let text = text.as_deref().map(before_nul);
                match letter {
                    b'c' => out.character(text, spec)?,
                    b'q' | b'Q' | b'w' => out.quoted(letter, text, spec)?,
                    b'j' | b'J' => out.json(letter, text, spec)?,
                    _ => {
                        let text = text.unwrap_or_default();
                        let text = match spec.precision {
                            Some(count) => start(text, count, spec.exact),
                            None => text,
                        };
                        out.text(text, spec)?;
                    }
                }
            }
            // SQLite ends the text here.
            _ => break,
        }
    }
    Ok(Some(out.finish()))
}

/// `quote(…)`: the value as SQL. With `escape` control characters are written with
/// `unistr()`.
pub(crate) fn quote(value: &OwnedValue, escape: bool, most: usize) -> Result<Vec<u8>> {
    let mut out = Writer::new(most);
    match value {
        OwnedValue::Null => out.push(b"NULL")?,
        OwnedValue::Integer(value) => out.push(value.to_string().as_bytes())?,
        OwnedValue::Real(value) => {
            // The zeros write infinity as a number that is too large.
            let spec = Spec {
                exact: true,
                zeros: true,
                precision: Some(17),
                ..Spec::default()
            };
            out.real(b'g', *value, spec)?;
        }
        OwnedValue::Blob(bytes) => {
            out.fits(size(bytes).saturating_mul(2).saturating_add(3))?;
            out.push(b"X'")?;
            out.bytes.extend(hex(bytes));
            out.push(b"'")?;
        }
        OwnedValue::Text(bytes) => {
            let spec = Spec {
                alternate: escape,
                ..Spec::default()
            };
            out.quoted(b'Q', Some(before_nul(bytes)), spec)?;
        }
    }
    Ok(out.finish())
}

/// Bytes as hexadecimal digits.
pub(crate) fn hex(bytes: &[u8]) -> impl Iterator<Item = u8> {
    let digit = |half: u8| match half {
        0..=9 => b'0'.wrapping_add(half),
        _ => b'A'.wrapping_add(half.wrapping_sub(10)),
    };
    bytes
        .iter()
        .flat_map(move |byte| [digit(byte >> 4), digit(byte & 0xf)])
}
