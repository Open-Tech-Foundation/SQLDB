//! JSON, kept as SQLite's JSONB: each element is a header, which has its kind and its
//! size, followed by its text or by the elements in it.
//!
//! Text is read with the extensions of JSON5, as SQLite reads it. Neither what is read
//! nor what is walked uses the stack of the program for what is nested, so no input can
//! exhaust it.
mod call;
mod edit;

use std::ops::Range;

use crate::value::OwnedValue;

pub(crate) use call::{Given, Work, binary, call, error, member, written_value};

/// How deep arrays and objects can be nested, as in SQLite.
const DEEPEST: usize = 1000;

/// Where text that is not finite stands for infinity.
const INFINITE: &[u8] = b"9e999";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Null,
    True,
    False,
    Integer,
    /// Hexadecimal.
    Integer5,
    Real,
    /// Without digits on one side of the point.
    Real5,
    /// The same in SQL and JSON.
    Text,
    /// With the escapes of JSON.
    TextJ,
    /// With those of JSON5, or what JSON must escape.
    Text5,
    /// As in SQL, with nothing escaped.
    TextRaw,
    Array,
    Object,
}

const KINDS: [Kind; 13] = [
    Kind::Null,
    Kind::True,
    Kind::False,
    Kind::Integer,
    Kind::Integer5,
    Kind::Real,
    Kind::Real5,
    Kind::Text,
    Kind::TextJ,
    Kind::Text5,
    Kind::TextRaw,
    Kind::Array,
    Kind::Object,
];

impl Kind {
    fn is_text(self) -> bool {
        (Self::Text..=Self::TextRaw).contains(&self)
    }

    fn has_elements(self) -> bool {
        self >= Self::Array
    }

    fn name(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::True => "true",
            Self::False => "false",
            Self::Integer | Self::Integer5 => "integer",
            Self::Real | Self::Real5 => "real",
            Self::Text | Self::TextJ | Self::Text5 | Self::TextRaw => "text",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

/// What is wrong with JSON, or with a path into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wrong {
    Malformed,
    Path,
    /// The path leads to no element of an array.
    NotElement,
    /// It is a blob, and no JSONB.
    Blob,
    /// It takes more memory than it may.
    Large,
}

type Result<T> = std::result::Result<T, Wrong>;

/// One value of JSON, which is known to be well formed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Json(Vec<u8>);

/// An element, by its place.
#[derive(Debug, Clone, Copy)]
struct Element {
    at: usize,
    kind: Kind,
    /// Where its text or its elements start and end.
    first: usize,
    end: usize,
}

/// An array or object whose elements are being walked.
struct Walk {
    kind: Kind,
    /// Its `id`.
    id: usize,
    end: usize,
    index: i64,
    /// How long the path to it is.
    path: usize,
}

fn at(text: &[u8], place: usize) -> u8 {
    text.get(place).copied().unwrap_or(0)
}

fn from(text: &[u8], place: usize) -> &[u8] {
    text.get(place..).unwrap_or_default()
}

fn starts(text: &[u8], place: usize, with: &[u8]) -> bool {
    from(text, place).starts_with(with)
}

fn starts_any_case(text: &[u8], place: usize, with: &str) -> bool {
    let own = from(text, place).get(..with.len());
    own.is_some_and(|own| own.eq_ignore_ascii_case(with.as_bytes()))
}

fn are_hex(text: &[u8], place: usize, count: usize) -> bool {
    let own = from(text, place).get(..count);
    own.is_some_and(|own| own.iter().all(u8::is_ascii_hexdigit))
}

/// Whether a name without quotes can start with it.
fn starts_name(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$' | 0x80..)
}

/// How much white space and comments there are.
fn space(text: &[u8], start: usize) -> usize {
    let mut place = start;
    loop {
        let rest = from(text, place);
        place = place.saturating_add(match rest {
            [0x09..=0x0d | b' ', ..] => 1,
            [0xc2, 0xa0, ..] => 2,
            [0xe1, 0x9a, 0x80, ..]
            | [0xe2, 0x80, 0x80..=0x8a | 0xa8 | 0xa9 | 0xaf, ..]
            | [0xe2, 0x81, 0x9f, ..]
            | [0xe3, 0x80, 0x80, ..]
            | [0xef, 0xbb, 0xbf, ..] => 3,
            [b'/', b'*', rest @ ..] => match rest.windows(2).position(|own| own == b"*/") {
                Some(end) => end.saturating_add(4),
                None => return place,
            },
            [b'/', b'/', rest @ ..] => {
                let end = rest.iter().position(|byte| matches!(byte, b'\n' | b'\r'));
                let other = rest
                    .windows(3)
                    .position(|own| matches!(own, [0xe2, 0x80, 0xa8 | 0xa9]));
                match (end, other) {
                    (Some(end), Some(other)) if other < end => other.saturating_add(5),
                    (Some(end), _) => end.saturating_add(3),
                    (None, Some(other)) => other.saturating_add(5),
                    (None, None) => rest.len().saturating_add(2),
                }
            }
            _ => return place,
        });
    }
}

/// What an element is made of, before its size is known.
enum Made {
    Text(Range<usize>),
    Fixed(&'static [u8]),
    /// The size of what is in it.
    Holds(usize),
}

impl Made {
    fn size(&self) -> usize {
        match self {
            Self::Text(range) => range.len(),
            Self::Fixed(text) => text.len(),
            Self::Holds(size) => *size,
        }
    }
}

fn header(size: usize) -> usize {
    match size {
        0..=11 => 1,
        12..=0xff => 2,
        0x100..=0xffff => 3,
        _ => 5,
    }
}

struct Parser<'t> {
    text: &'t [u8],
    place: usize,
    made: Vec<(Kind, Made)>,
    /// The arrays and objects around: where each is made, and how much is in it.
    open: Vec<(usize, usize)>,
    /// How many elements there may be.
    most: usize,
    /// Whether something is not JSON, but of JSON5.
    five: bool,
}

/// What a text without its quotes is.
struct Quoted {
    kind: Kind,
    text: Range<usize>,
    end: usize,
}

/// Reads a text in quotes. Where it is wrong is the error.
fn quoted(text: &[u8], start: usize) -> std::result::Result<Quoted, usize> {
    let quote = at(text, start);
    let mut kind = Kind::Text;
    let first = start.saturating_add(1);
    let mut place = first;
    loop {
        let byte = *text.get(place).ok_or(text.len())?;
        let next = place.saturating_add(1);
        match byte {
            _ if byte == quote => {
                return Ok(Quoted {
                    kind,
                    text: first..place,
                    end: next,
                });
            }
            b'\\' => {
                let after = next.saturating_add(1);
                let (five, end) = match at(text, next) {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => (false, after),
                    b'u' if are_hex(text, after, 4) => (false, after),
                    b'\'' | b'v' | b'\n' => (true, after),
                    b'0' if !at(text, after).is_ascii_digit() => (true, after),
                    b'x' if are_hex(text, after, 2) => (true, after),
                    b'\r' if at(text, after) == b'\n' => (true, after.saturating_add(1)),
                    b'\r' => (true, after),
                    0xe2 if matches!(from(text, after), [0x80, 0xa8 | 0xa9, ..]) => (true, after),
                    _ => return Err(next),
                };
                kind = if five {
                    Kind::Text5
                } else {
                    kind.max(Kind::TextJ)
                };
                place = end;
                continue;
            }
            0 => return Err(place),
            ..=0x1f | b'"' => kind = Kind::Text5,
            _ => {}
        }
        place = next;
    }
}

/// The kind of a number, its text, and where it ends.
fn number(text: &[u8], start: usize) -> Result<Quoted> {
    let wrong = Err(Wrong::Malformed);
    let signed = matches!(at(text, start), b'-' | b'+');
    let digits = if signed {
        start.saturating_add(1)
    } else {
        start
    };
    // A plus is left out.
    let first = if at(text, start) == b'+' {
        digits
    } else {
        start
    };
    if at(text, digits) == b'0' {
        let next = digits.saturating_add(1);
        if matches!(at(text, next), b'x' | b'X') && are_hex(text, next.saturating_add(1), 1) {
            let hex = from(text, next.saturating_add(1));
            let count = hex.iter().take_while(|byte| byte.is_ascii_hexdigit());
            let end = next.saturating_add(1).saturating_add(count.count());
            return Ok(Quoted {
                kind: Kind::Integer5,
                text: first..end,
                end,
            });
        }
        if at(text, next).is_ascii_digit() {
            return wrong;
        }
    }
    let count = |place: usize| {
        let digits = from(text, place).iter();
        digits.take_while(|byte| byte.is_ascii_digit()).count()
    };
    let whole = count(digits);
    let mut end = digits.saturating_add(whole);
    let (mut real, mut five) = (false, whole == 0);
    if at(text, end) == b'.' {
        let part = count(end.saturating_add(1));
        if whole == 0 && part == 0 {
            return wrong;
        }
        real = true;
        five |= part == 0;
        end = end.saturating_add(1).saturating_add(part);
    } else if whole == 0 {
        return wrong;
    }
    if matches!(at(text, end), b'e' | b'E') {
        let mut power = end.saturating_add(1);
        if matches!(at(text, power), b'+' | b'-') {
            power = power.saturating_add(1);
        }
        let count = count(power);
        if count == 0 {
            return wrong;
        }
        real = true;
        end = power.saturating_add(count);
    }
    // Another point or power cannot follow.
    if matches!(at(text, end), b'.' | b'e' | b'E') {
        return wrong;
    }
    let kind = match (real, five) {
        (false, _) => Kind::Integer,
        (true, false) => Kind::Real,
        (true, true) => Kind::Real5,
    };
    Ok(Quoted {
        kind,
        text: first..end,
        end,
    })
}

impl Parser<'_> {
    fn add(&mut self, kind: Kind, made: Made, end: usize) {
        self.five |= matches!(kind, Kind::Text5 | Kind::Integer5 | Kind::Real5);
        self.place = end;
        self.count(made.size());
        self.made.push((kind, made));
    }

    /// Counts an element of this size as part of what it is in.
    fn count(&mut self, size: usize) {
        if let Some((_, held)) = self.open.last_mut() {
            *held = held.saturating_add(header(size)).saturating_add(size);
        }
    }

    fn start(&mut self, kind: Kind) -> Result<()> {
        if self.open.len() >= DEEPEST {
            return Err(Wrong::Malformed);
        }
        self.open.push((self.made.len(), 0));
        self.made.push((kind, Made::Holds(0)));
        self.place = self.place.saturating_add(1);
        Ok(())
    }

    fn end(&mut self) {
        self.place = self.place.saturating_add(1);
        if let Some((place, size)) = self.open.pop() {
            if let Some((_, made)) = self.made.get_mut(place) {
                *made = Made::Holds(size);
            }
            self.count(size);
        }
    }

    fn skip(&mut self) -> u8 {
        let end = space(self.text, self.place);
        let skipped = self.text.get(self.place..end).unwrap_or_default();
        self.five |= !skipped
            .iter()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'));
        self.place = end;
        at(self.text, self.place)
    }

    /// Reads a text in quotes.
    fn quoted(&mut self) -> Result<()> {
        self.five |= at(self.text, self.place) == b'\'';
        match quoted(self.text, self.place) {
            Ok(own) => {
                self.add(own.kind, Made::Text(own.text), own.end);
                Ok(())
            }
            Err(place) => {
                self.place = place;
                Err(Wrong::Malformed)
            }
        }
    }

    /// Whether it is in an object.
    fn in_object(&self) -> bool {
        let made = self
            .open
            .last()
            .and_then(|(place, _)| self.made.get(*place));
        made.is_some_and(|(kind, _)| *kind == Kind::Object)
    }

    fn label(&mut self) -> Result<()> {
        let byte = self.skip();
        if matches!(byte, b'"' | b'\'') {
            self.quoted()?;
        } else {
            let (text, start) = (self.text, self.place);
            let mut kind = Kind::Text;
            let mut end = start;
            loop {
                let byte = at(text, end);
                let next = end.saturating_add(1);
                if byte == b'\\'
                    && at(text, next) == b'u'
                    && are_hex(text, next.saturating_add(1), 4)
                {
                    kind = Kind::TextJ;
                } else if !(starts_name(byte) || (end > start && byte.is_ascii_digit()))
                    || (end > start && space(text, end) > end)
                {
                    break;
                }
                end = next;
            }
            if end == start {
                return Err(Wrong::Malformed);
            }
            self.five = true;
            self.add(kind, Made::Text(start..end), end);
        }
        if self.skip() != b':' {
            return Err(Wrong::Malformed);
        }
        self.place = self.place.saturating_add(1);
        Ok(())
    }

    /// Reads a value that has nothing in it.
    fn plain(&mut self, byte: u8) -> Result<()> {
        let (text, start) = (self.text, self.place);
        let after = |length: usize| start.saturating_add(length);
        let ends = |length: usize| !at(text, after(length)).is_ascii_alphanumeric();
        match byte {
            b'"' | b'\'' => return self.quoted(),
            b'+' | b'-' if starts_any_case(text, after(1), "inf") => {
                self.five = true;
                let long = starts_any_case(text, after(4), "inity");
                let own: &[u8] = if byte == b'-' { b"-9e999" } else { INFINITE };
                self.add(
                    Kind::Real,
                    Made::Fixed(own),
                    after(if long { 9 } else { 4 }),
                );
                return Ok(());
            }
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                self.five |= byte == b'+';
                let own = number(text, start)?;
                self.add(own.kind, Made::Text(own.text), own.end);
                return Ok(());
            }
            _ => {}
        }
        for (word, kind) in [
            ("true", Kind::True),
            ("false", Kind::False),
            ("null", Kind::Null),
        ] {
            if starts(text, start, word.as_bytes()) && ends(word.len()) {
                self.add(kind, Made::Fixed(b""), after(word.len()));
                return Ok(());
            }
        }
        for word in ["inf", "infinity", "nan", "qnan", "snan"] {
            if starts_any_case(text, start, word) && ends(word.len()) {
                let (kind, own) = if word.starts_with('i') {
                    (Kind::Real, INFINITE)
                } else {
                    (Kind::Null, &b""[..])
                };
                self.five = true;
                self.add(kind, Made::Fixed(own), after(word.len()));
                return Ok(());
            }
        }
        Err(Wrong::Malformed)
    }

    fn run(&mut self) -> Result<()> {
        loop {
            if self.made.len() > self.most {
                return Err(Wrong::Large);
            }
            // An element, or the end of what holds it.
            let byte = self.skip();
            let object = self.in_object();
            let ends = !self.open.is_empty() && byte == if object { b'}' } else { b']' };
            if ends {
                // After a comma, unless nothing is in it.
                let last = self.made.len().checked_sub(1);
                self.five |= self.open.last().map(|(place, _)| *place) != last;
                self.end();
            } else {
                if object {
                    self.label()?;
                }
                match self.skip() {
                    b'{' => {
                        self.start(Kind::Object)?;
                        continue;
                    }
                    b'[' => {
                        self.start(Kind::Array)?;
                        continue;
                    }
                    byte => self.plain(byte)?,
                }
            }
            // What follows it.
            loop {
                let byte = self.skip();
                if self.open.is_empty() {
                    let done = self.place >= self.text.len();
                    return if done { Ok(()) } else { Err(Wrong::Malformed) };
                }
                match (byte, self.in_object()) {
                    (b',', _) => {
                        self.place = self.place.saturating_add(1);
                        break;
                    }
                    (b'}', true) | (b']', false) => self.end(),
                    _ => return Err(Wrong::Malformed),
                }
            }
        }
    }
}

/// Appends the header of an element.
fn put_header(out: &mut Vec<u8>, kind: Kind, size: usize) -> Result<()> {
    let kind = kind as u8;
    let size = u32::try_from(size).map_err(|_| Wrong::Malformed)?;
    let bytes = size.to_be_bytes();
    let [_, _, high, low] = bytes;
    match size {
        0..=11 => out.push(low << 4 | kind),
        12..=0xff => out.extend([0xc0 | kind, low]),
        0x100..=0xffff => out.extend([0xd0 | kind, high, low]),
        _ => {
            out.push(0xe0 | kind);
            out.extend(bytes);
        }
    }
    Ok(())
}

/// The character that an escape stands for, if any, and how long it is.
fn unescape(text: &[u8]) -> (Option<u32>, usize) {
    let hex = |range: Range<usize>| {
        let digits = text
            .get(range)
            .and_then(|own| std::str::from_utf8(own).ok());
        digits.and_then(|digits| u32::from_str_radix(digits, 16).ok())
    };
    let one = |of: char| (Some(u32::from(of)), 2);
    match at(text, 1) {
        b'u' => {
            let low = || {
                let next = at(text, 6) == b'\\' && at(text, 7) == b'u';
                hex(8..12).filter(|low| next && low & 0xfc00 == 0xdc00)
            };
            match hex(2..6) {
                Some(high) if high & 0xfc00 == 0xd800 => match low() {
                    Some(low) => {
                        let both = (high & 0x3ff) << 10 | (low & 0x3ff);
                        (Some(both.saturating_add(0x1_0000)), 12)
                    }
                    None => (Some(high), 6),
                },
                own => (own, 6),
            }
        }
        b'b' => one('\u{8}'),
        b'f' => one('\u{c}'),
        b'n' => one('\n'),
        b'r' => one('\r'),
        b't' => one('\t'),
        b'v' => one('\u{b}'),
        b'0' => one('\0'),
        b'x' => (hex(2..4), 4),
        // A line that goes on.
        b'\r' if at(text, 2) == b'\n' => (None, 3),
        b'\r' | b'\n' => (None, 2),
        0xe2 => (None, 4),
        byte => one(char::from(byte)),
    }
}

/// Appends a character as UTF-8, also half of one that needs two.
fn put_char(out: &mut Vec<u8>, char: u32) {
    let part = |shift: u32| 0x80 | (char >> shift & 0x3f);
    let bytes = match char {
        ..=0x7f => vec![char],
        0x80..=0x7ff => vec![0xc0 | char >> 6, part(0)],
        0x800..=0xffff => vec![0xe0 | char >> 12, part(6), part(0)],
        _ => vec![0xf0 | char >> 18, part(12), part(6), part(0)],
    };
    out.extend(bytes.into_iter().filter_map(|byte| u8::try_from(byte).ok()));
}

/// The text that one with escapes stands for.
fn unescaped(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(place) = rest.iter().position(|byte| *byte == b'\\') {
        let (before, own) = rest.split_at(place);
        out.extend(before);
        let (char, length) = unescape(own);
        if let Some(char) = char {
            put_char(&mut out, char);
        }
        rest = from(own, length);
    }
    out.extend(rest);
    out
}

fn put_control(out: &mut Vec<u8>, byte: u8) {
    let short = match byte {
        0x08 => b'b',
        0x09 => b't',
        0x0a => b'n',
        0x0c => b'f',
        0x0d => b'r',
        _ => {
            out.extend(format!("\\u{byte:04x}").bytes());
            return;
        }
    };
    out.extend([b'\\', short]);
}

/// Appends a text with the escapes of JSON5, or none, as JSON.
fn put_text(out: &mut Vec<u8>, text: &[u8], raw: bool) {
    out.push(b'"');
    let mut rest = text;
    while let [byte, more @ ..] = rest {
        rest = more;
        match byte {
            b'"' => out.extend(b"\\\""),
            b'\\' if raw => out.extend(b"\\\\"),
            ..=0x1f => put_control(out, *byte),
            b'\\' => {
                let mut length = 1;
                match at(rest, 0) {
                    b'\'' => out.push(b'\''),
                    b'v' => out.extend(b"\\u000b"),
                    b'0' => out.extend(b"\\u0000"),
                    b'x' => {
                        out.extend(b"\\u00");
                        out.extend(rest.get(1..3).unwrap_or_default());
                        length = 3;
                    }
                    b'\r' if at(rest, 1) == b'\n' => length = 2,
                    b'\r' | b'\n' => {}
                    0xe2 => length = 3,
                    other => out.extend([b'\\', other]),
                }
                rest = from(rest, length);
            }
            byte => out.push(*byte),
        }
    }
    out.push(b'"');
}

/// A whole number of JSON5 in hexadecimal. As in SQLite, one that is too large is a
/// real that only its first digits decide.
fn hexadecimal(text: &[u8]) -> OwnedValue {
    let negative = at(text, 0) == b'-';
    let digits = from(text, if negative { 3 } else { 2 });
    let (mut value, mut more) = (0_u64, 1.0);
    for digit in digits {
        let digit = char::from(*digit).to_digit(16).unwrap_or(0);
        if value >> 60 == 0 {
            value = value << 4 | u64::from(digit);
        } else {
            more *= 16.0;
        }
    }
    let most = i64::MAX.unsigned_abs();
    if more == 1.0 && (value <= most || (negative && value == i64::MIN.unsigned_abs())) {
        let whole = i64::from_ne_bytes(value.to_ne_bytes());
        return OwnedValue::Integer(if negative {
            whole.wrapping_neg()
        } else {
            whole
        });
    }
    #[allow(clippy::cast_precision_loss)]
    let real = more * value as f64;
    OwnedValue::real(if negative { -real } else { real })
}

fn is_number(kind: Kind, text: &[u8]) -> bool {
    if at(text, 0) == b'+' {
        return false;
    }
    let own = number(text, 0);
    own.is_ok_and(|own| {
        own.end == text.len() && {
            // One that has a point missing can be called so also if it has all.
            own.kind == kind || (own.kind, kind) == (Kind::Real, Kind::Real5)
        }
    })
}

fn is_text(kind: Kind, text: &[u8]) -> bool {
    if kind == Kind::TextRaw {
        return true;
    }
    let mut rest = text;
    while let [byte, more @ ..] = rest {
        rest = more;
        match byte {
            b'"' | ..=0x1f if kind != Kind::Text5 => return false,
            b'\\' if kind == Kind::Text => return false,
            b'\\' => {
                // As the parser reads it, between quotes that end nothing else.
                let mut length = 1;
                let fits = match at(rest, 0) {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => true,
                    b'u' => are_hex(rest, 1, 4),
                    _ if kind != Kind::Text5 => false,
                    b'\'' | b'v' | b'\n' => true,
                    b'\r' => {
                        length = if at(rest, 1) == b'\n' { 2 } else { 1 };
                        true
                    }
                    b'0' => !rest.is_empty() && !at(rest, 1).is_ascii_digit(),
                    b'x' => are_hex(rest, 1, 2),
                    0xe2 => {
                        length = 3;
                        matches!(rest, [_, 0x80, 0xa8 | 0xa9, ..])
                    }
                    _ => false,
                };
                if !fits {
                    return false;
                }
                rest = from(rest, length);
            }
            _ => {}
        }
    }
    true
}

impl Json {
    /// How many columns `json_each` and `json_tree` have.
    pub(crate) const COLUMNS: usize = 8;

    /// How much memory it takes.
    pub(crate) fn size(&self) -> usize {
        self.0.len()
    }

    /// Reads JSON or JSON5. That may take so many bytes of `memory`.
    pub(crate) fn parse(text: &[u8], memory: usize) -> Result<Self> {
        Self::read(text, memory)
            .map_err(|(wrong, _)| wrong)
            .map(|(own, _)| own)
    }

    /// Reads JSON or JSON5, and says whether it is JSON5 only. If it is wrong, also
    /// where.
    fn read(text: &[u8], memory: usize) -> std::result::Result<(Self, bool), (Wrong, usize)> {
        let mut parser = Parser {
            text,
            place: 0,
            made: Vec::new(),
            open: Vec::new(),
            most: memory.checked_div(size_of::<(Kind, Made)>()).unwrap_or(0),
            five: false,
        };
        parser.run().map_err(|wrong| (wrong, parser.place))?;
        let five = parser.five;
        let mut out = Vec::with_capacity(text.len());
        for (kind, made) in parser.made {
            put_header(&mut out, kind, made.size()).map_err(|wrong| (wrong, 0))?;
            match made {
                Made::Text(range) => out.extend(text.get(range).unwrap_or_default()),
                Made::Fixed(text) => out.extend(text),
                Made::Holds(_) => {}
            }
        }
        Ok((Self(out), five))
    }

    /// JSONB that is well formed all through.
    pub(crate) fn from_blob(blob: &[u8]) -> Option<Self> {
        let own = Self(blob.to_vec());
        own.fault().is_none().then_some(own)
    }

    /// Where the first element that is not well formed is.
    fn fault(&self) -> Option<usize> {
        let Some(root) = self.element(0).filter(|root| root.end == self.0.len()) else {
            return Some(0);
        };
        // Those around: whether each is an object, where it ends, and whether a label
        // comes next.
        let mut open: Vec<(bool, usize, bool)> = Vec::new();
        let mut next = Some(root);
        while let Some(own) = next {
            let text = self.0.get(own.first..own.end).unwrap_or_default();
            let sound = match own.kind {
                Kind::Null | Kind::True | Kind::False => {
                    text.is_empty() && own.first == own.at.saturating_add(1)
                }
                Kind::Integer | Kind::Integer5 | Kind::Real | Kind::Real5 => {
                    is_number(own.kind, text)
                }
                Kind::Array | Kind::Object => open.len() < DEEPEST,
                kind => is_text(kind, text),
            };
            if !sound {
                return Some(own.at);
            }
            let mut place = own.end;
            if own.kind.has_elements() {
                let object = own.kind == Kind::Object;
                open.push((object, own.end, object));
                place = own.first;
            }
            next = None;
            while let Some((object, end, label)) = open.last_mut() {
                if place >= *end {
                    // Each label has a value.
                    if place > *end || (*object && !*label) {
                        return Some(place);
                    }
                    open.pop();
                    continue;
                }
                let Some(own) = self.element(place).filter(|own| own.end <= *end) else {
                    return Some(place);
                };
                if *object {
                    if *label && !own.kind.is_text() {
                        return Some(place);
                    }
                    *label = !*label;
                }
                next = Some(own);
                break;
            }
        }
        None
    }

    /// The element at a place, if one is there and is whole.
    fn element(&self, place: usize) -> Option<Element> {
        let byte = *self.0.get(place)?;
        let kind = *KINDS.get(usize::from(byte & 0x0f))?;
        let more = match byte >> 4 {
            12 => 1,
            13 => 2,
            14 => 4,
            15 => 8,
            _ => 0,
        };
        let start = place.checked_add(1)?;
        let first = start.checked_add(more)?;
        let size = if more == 0 {
            usize::from(byte >> 4)
        } else {
            let bytes = self.0.get(start..first)?.iter();
            let size = bytes.fold(0_u64, |size, byte| size << 8 | u64::from(*byte));
            usize::try_from(size).ok()?
        };
        let end = first.checked_add(size)?;
        (end <= self.0.len()).then_some(Element {
            at: place,
            kind,
            first,
            end,
        })
    }

    fn there(&self, place: usize) -> Result<Element> {
        self.element(place).ok_or(Wrong::Malformed)
    }

    fn text(&self, own: Element) -> &[u8] {
        self.0.get(own.first..own.end).unwrap_or_default()
    }

    /// An element as SQL has it. An array or object is JSON.
    fn value(&self, own: Element) -> Result<OwnedValue> {
        let text = self.text(own);
        Ok(match own.kind {
            Kind::Null => OwnedValue::Null,
            Kind::True => OwnedValue::Integer(1),
            Kind::False => OwnedValue::Integer(0),
            Kind::Integer5 => hexadecimal(text),
            Kind::Integer => {
                let whole = std::str::from_utf8(text)
                    .ok()
                    .and_then(|own| own.parse().ok());
                whole.map_or_else(|| real(text), OwnedValue::Integer)
            }
            Kind::Real | Kind::Real5 => real(text),
            Kind::Text | Kind::TextRaw => OwnedValue::Text(text.into()),
            Kind::TextJ | Kind::Text5 => OwnedValue::Text(unescaped(text).into()),
            Kind::Array | Kind::Object => OwnedValue::Text(self.written(own)?.into()),
        })
    }

    /// An element as JSON.
    fn written(&self, root: Element) -> Result<Vec<u8>> {
        let text = self.write(root, None)?;
        text.ok_or(Wrong::Malformed)
    }

    /// The whole of it as JSON on many lines, each with so much before it. `None` if it
    /// has more than `most` bytes.
    fn pretty(&self, indent: &[u8], most: usize) -> Result<Option<Vec<u8>>> {
        self.write(self.there(0)?, Some((indent, most)))
    }

    fn write(&self, root: Element, pretty: Option<(&[u8], usize)>) -> Result<Option<Vec<u8>>> {
        // A new line inside so many. Whether it still fits.
        let line = |out: &mut Vec<u8>, depth: usize| {
            let Some((indent, most)) = pretty else {
                return true;
            };
            let more = indent.len().saturating_mul(depth);
            if out.len().saturating_add(more) >= most {
                return false;
            }
            out.push(b'\n');
            (0..depth).for_each(|_| out.extend(indent));
            true
        };
        let mut out = Vec::with_capacity(root.end.saturating_sub(root.at));
        // Whether each around is an object, where it ends, and how many are written.
        let mut open: Vec<(bool, usize, usize)> = Vec::new();
        let mut place = root.at;
        loop {
            let own = self.there(place)?;
            let text = self.text(own);
            place = own.end;
            match own.kind {
                Kind::Null => out.extend(b"null"),
                Kind::True => out.extend(b"true"),
                Kind::False => out.extend(b"false"),
                Kind::Integer | Kind::Real => out.extend(text),
                Kind::Integer5 => out.extend(&*hexadecimal(text).into_bytes()),
                Kind::Real5 => {
                    let mut before = 0;
                    for (place, byte) in text.iter().enumerate() {
                        let after = at(text, place.saturating_add(1));
                        if *byte == b'.' && !u8::is_ascii_digit(&before) {
                            out.push(b'0');
                        }
                        out.push(*byte);
                        if *byte == b'.' && !after.is_ascii_digit() {
                            out.push(b'0');
                        }
                        before = *byte;
                    }
                }
                Kind::Text | Kind::TextJ => {
                    out.push(b'"');
                    out.extend(text);
                    out.push(b'"');
                }
                Kind::Text5 | Kind::TextRaw => put_text(&mut out, text, own.kind == Kind::TextRaw),
                Kind::Array | Kind::Object => {
                    let object = own.kind == Kind::Object;
                    out.push(if object { b'{' } else { b'[' });
                    open.push((object, own.end, 0));
                    place = own.first;
                }
            }
            loop {
                let Some((object, end, count)) = open.last_mut() else {
                    return Ok(Some(out));
                };
                let (object, any) = (*object, *count > 0);
                if place < *end {
                    let value = object && *count % 2 == 1;
                    *count = count.saturating_add(1);
                    if value {
                        out.push(b':');
                        if pretty.is_some() {
                            out.push(b' ');
                        }
                        break;
                    }
                    if any {
                        out.push(b',');
                    }
                    if !line(&mut out, open.len()) {
                        return Ok(None);
                    }
                    break;
                }
                open.pop();
                if any && !line(&mut out, open.len()) {
                    return Ok(None);
                }
                out.push(if object { b'}' } else { b']' });
            }
        }
    }

    /// The element that a path leads to, with its label or its place in an array, and
    /// how much of the path leads to what holds it.
    ///
    /// A path that is not one is wrong also if nothing is there.
    fn find(&self, path: &[u8]) -> Result<Option<(Found, usize)>> {
        let mut rest = path.strip_prefix(b"$").ok_or(Wrong::Path)?;
        let mut found = Some(Found {
            own: self.there(0)?,
            step: None,
        });
        let mut around = 1;
        let mut depth = 0_usize;
        while !rest.is_empty() {
            around = path.len().saturating_sub(rest.len());
            let (step, more) = step(rest)?;
            rest = more;
            depth = depth.saturating_add(1);
            if depth >= DEEPEST {
                return Err(Wrong::Path);
            }
            let Some(Found { own, .. }) = found else {
                continue;
            };
            found = match step {
                Step::Label(key) if own.kind == Kind::Object => {
                    self.labelled(own, &key.unescaped())?
                }
                Step::Index { place, from_end } if own.kind == Kind::Array => {
                    self.indexed(own, place, from_end)?
                }
                _ => None,
            };
        }
        Ok(found.map(|found| (found, around)))
    }

    fn labelled(&self, object: Element, key: &[u8]) -> Result<Option<Found>> {
        let mut place = object.first;
        while place < object.end {
            let label = self.there(place)?;
            let own = self.there(label.end)?;
            let same = match label.kind {
                Kind::Text | Kind::TextRaw => self.text(label) == key,
                _ => unescaped(self.text(label)) == key,
            };
            if same {
                let step = Some(Place::Label(label));
                return Ok(Some(Found { own, step }));
            }
            place = own.end;
        }
        Ok(None)
    }

    /// How many elements an array has.
    fn count(&self, array: Element) -> Result<u64> {
        let mut count = 0_u64;
        let mut place = array.first;
        while place < array.end {
            place = self.there(place)?.end;
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    fn indexed(&self, array: Element, index: u64, from_end: bool) -> Result<Option<Found>> {
        let index = if from_end {
            let Some(index) = self.count(array)?.checked_sub(index) else {
                return Ok(None);
            };
            index
        } else {
            index
        };
        let mut place = array.first;
        let mut at = 0;
        while place < array.end {
            let own = self.there(place)?;
            if at == index {
                let step = Some(Place::Index(i64::try_from(index).unwrap_or(i64::MAX)));
                return Ok(Some(Found { own, step }));
            }
            at = at.saturating_add(1);
            place = own.end;
        }
        Ok(None)
    }

    /// Appends the step of a path that leads to a label.
    fn put_label(&self, path: &mut Vec<u8>, label: Element) {
        let text = self.text(label);
        path.push(b'.');
        if text.first().is_some_and(u8::is_ascii_alphabetic)
            && text.iter().all(u8::is_ascii_alphanumeric)
        {
            path.extend(text);
            return;
        }
        path.push(b'"');
        let mut rest = text;
        while let [byte, more @ ..] = rest {
            rest = more;
            match (byte, more) {
                (b'\\', [next, more @ ..]) if label.kind != Kind::TextRaw => {
                    path.extend([b'\\', *next]);
                    rest = more;
                }
                (b'"' | b'\\', _) => path.extend([b'\\', *byte]),
                _ => path.push(*byte),
            }
        }
        path.push(b'"');
    }

    /// Gives the rows of `json_each`, or with `deep` of `json_tree`, for what `path`
    /// leads to.
    pub(crate) fn each<E>(
        &self,
        path: &[u8],
        deep: bool,
        wrong: impl Fn(Wrong) -> E,
        mut give: impl FnMut(Vec<OwnedValue>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let there = |place| self.there(place).map_err(&wrong);
        let value = |own| self.value(own).map_err(&wrong);
        let Some((Found { own: root, step }, around)) = self.find(path).map_err(&wrong)? else {
            return Ok(());
        };
        let mut path = path.to_vec();
        let mut open: Vec<Walk> = Vec::new();
        let id = match step {
            Some(Place::Label(label)) => label.at,
            _ => root.at,
        };
        let mut next = root.end;
        if deep || !root.kind.has_elements() {
            let key = match step {
                _ if !deep => OwnedValue::Null,
                None => OwnedValue::Null,
                Some(Place::Label(label)) => value(label)?,
                Some(Place::Index(index)) => OwnedValue::Integer(index),
            };
            let around = if deep { around } else { path.len() };
            let around = path.get(..around).unwrap_or_default().to_vec();
            let row = self.row(root, key, (id, None), (path.clone(), around));
            give(row.map_err(&wrong)?)?;
        }
        if root.kind.has_elements() {
            next = root.first;
            open.push(Walk {
                kind: root.kind,
                id,
                end: root.end,
                index: 0,
                path: path.len(),
            });
        }
        while let Some(around) = open.last_mut() {
            path.truncate(around.path);
            if next >= around.end {
                open.pop();
                continue;
            }
            let before = path.clone();
            let mut own = there(next)?;
            let id = own.at;
            let key = if around.kind == Kind::Object {
                let label = own;
                own = there(label.end)?;
                self.put_label(&mut path, label);
                value(label)?
            } else {
                let index = around.index;
                around.index = index.saturating_add(1);
                path.extend(format!("[{index}]").bytes());
                OwnedValue::Integer(index)
            };
            let parent = deep.then_some(around.id);
            let row = self.row(own, key, (id, parent), (path.clone(), before));
            give(row.map_err(&wrong)?)?;
            next = own.end;
            if deep && own.kind.has_elements() {
                next = own.first;
                open.push(Walk {
                    kind: own.kind,
                    id,
                    end: own.end,
                    index: 0,
                    path: path.len(),
                });
            }
        }
        Ok(())
    }

    fn row(
        &self,
        own: Element,
        key: OwnedValue,
        (id, parent): (usize, Option<usize>),
        (full, path): (Vec<u8>, Vec<u8>),
    ) -> Result<Vec<OwnedValue>> {
        let value = self.value(own)?;
        let atom = if own.kind.has_elements() {
            OwnedValue::Null
        } else {
            value.clone()
        };
        let place = |place| OwnedValue::Integer(i64::try_from(place).unwrap_or(i64::MAX));
        Ok(vec![
            key,
            value,
            OwnedValue::text(own.kind.name()),
            atom,
            place(id),
            parent.map_or(OwnedValue::Null, place),
            OwnedValue::Text(full.into()),
            OwnedValue::Text(path.into()),
        ])
    }
}

fn real(text: &[u8]) -> OwnedValue {
    OwnedValue::Text(text.into()).cast(crate::affinity::Affinity::Real)
}

/// What a path leads to.
struct Found {
    own: Element,
    step: Option<Place>,
}

#[derive(Clone, Copy)]
enum Place {
    Label(Element),
    Index(i64),
}

/// A label in a path.
struct Key<'p> {
    /// As it is written.
    text: &'p [u8],
    escaped: bool,
}

impl Key<'_> {
    fn unescaped(&self) -> std::borrow::Cow<'_, [u8]> {
        if self.escaped {
            unescaped(self.text).into()
        } else {
            self.text.into()
        }
    }
}

enum Step<'p> {
    Label(Key<'p>),
    /// `[#-1]` counts from the end.
    Index {
        place: u64,
        from_end: bool,
    },
}

/// Reads one step of a path. Returns what follows it.
fn step(path: &[u8]) -> Result<(Step<'_>, &[u8])> {
    match path {
        [b'.', b'"', rest @ ..] => {
            let mut end = 0;
            while at(rest, end) != b'"' {
                if end >= rest.len() {
                    return Err(Wrong::Path);
                }
                let escape = at(rest, end) == b'\\';
                end = end.saturating_add(if escape { 2 } else { 1 });
            }
            let key = rest.get(..end).ok_or(Wrong::Path)?;
            let key = Key {
                text: key,
                escaped: key.contains(&b'\\'),
            };
            Ok((Step::Label(key), from(rest, end.saturating_add(1))))
        }
        [b'.', rest @ ..] => {
            let end = rest.iter().position(|byte| matches!(byte, b'.' | b'['));
            let (key, more) = rest.split_at(end.unwrap_or(rest.len()));
            if key.is_empty() {
                return Err(Wrong::Path);
            }
            let key = Key {
                text: key,
                escaped: false,
            };
            Ok((Step::Label(key), more))
        }
        [b'[', rest @ ..] => {
            let end = rest
                .iter()
                .position(|byte| *byte == b']')
                .ok_or(Wrong::Path)?;
            let (own, more) = rest.split_at(end);
            let (from_end, digits) = match own {
                [b'#'] => (true, &b"0"[..]),
                [b'#', b'-', digits @ ..] => (true, digits),
                digits => (false, digits),
            };
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                return Err(Wrong::Path);
            }
            // No array has so many that this matters.
            let place = digits.iter().fold(0_u64, |place, digit| {
                let digit = u64::from(digit.saturating_sub(b'0'));
                place.saturating_mul(10).saturating_add(digit)
            });
            Ok((Step::Index { place, from_end }, from(more, 1)))
        }
        _ => Err(Wrong::Path),
    }
}
