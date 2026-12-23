//! The functions of single values, by SQLite's rules. Text is bytes, which need not be
//! UTF-8, and most functions stop at a NUL.

use std::sync::Arc;

use otf_sqldb_format::Collation;
use otf_sqldb_syntax::Scanned;

use crate::affinity::Affinity;
use crate::error::{Error, ErrorKind, Result, invalid};
use crate::format::{Spec, Writer, format, hex, quote};
use crate::pattern::{before_nul, next};
use crate::program::Builtin;
use crate::resolved::Comparison;
use crate::value::OwnedValue;

fn too_long() -> Error {
    ErrorKind::Limit("the bytes of a value").into()
}

fn text(bytes: impl Into<Arc<[u8]>>) -> OwnedValue {
    OwnedValue::Text(bytes.into())
}

/// The bytes of a value as text. `None` for `NULL`.
fn bytes(value: &OwnedValue) -> Option<Arc<[u8]>> {
    (*value != OwnedValue::Null).then(|| value.clone().into_bytes())
}

fn count(number: usize) -> OwnedValue {
    OwnedValue::Integer(i64::try_from(number).unwrap_or(i64::MAX))
}

fn continues(text: &[u8], at: usize) -> bool {
    text.get(at).is_some_and(|byte| byte & 0xc0 == 0x80)
}

/// Where the character after the one at `at` starts. `lone` is whether a byte that only
/// goes on with a character takes those behind it along; SQLite does both.
fn after(text: &[u8], at: usize, lone: bool) -> usize {
    let first = text.get(at).copied().unwrap_or(0);
    let mut at = at.saturating_add(1);
    if first >= if lone { 0x80 } else { 0xc0 } {
        while continues(text, at) {
            at = at.saturating_add(1);
        }
    }
    at
}

fn characters(text: &[u8], lone: bool) -> usize {
    let (mut at, mut count) = (0, 0_usize);
    while at < text.len() {
        at = after(text, at, lone);
        count = count.saturating_add(1);
    }
    count
}

/// A number, or a text that is one. `None` for anything else.
fn number(value: &OwnedValue) -> Option<OwnedValue> {
    match value.clone().adapted(Affinity::Numeric) {
        value @ (OwnedValue::Integer(_) | OwnedValue::Real(_)) => Some(value),
        _ => None,
    }
}

/// Finds texts in others. Asks `tick` about its work, in bytes.
struct Finder<'a> {
    text: &'a [u8],
    wanted: &'a [u8],
    tick: &'a mut dyn FnMut(usize) -> Result<()>,
    work: usize,
}

impl Finder<'_> {
    /// Whether what is wanted is at a place. `None` once too little is left.
    fn is_at(&mut self, at: usize) -> Result<Option<bool>> {
        let rest = self.text.get(at..).unwrap_or_default();
        if self.wanted.len() > rest.len() {
            return Ok(None);
        }
        let same = rest.iter().zip(self.wanted).take_while(|(a, b)| a == b);
        let same = same.count();
        self.work = self.work.saturating_add(same).saturating_add(1);
        if self.work >= 4096 {
            (self.tick)(self.work)?;
            self.work = 0;
        }
        Ok(Some(same == self.wanted.len()))
    }
}

fn instr(arguments: [&OwnedValue; 2], tick: &mut dyn FnMut(usize) -> Result<()>) -> Result<i64> {
    let blobs = arguments.map(|value| matches!(value, OwnedValue::Blob(_)));
    let [text, wanted] = arguments.map(|value| value.clone().into_bytes());
    if wanted.is_empty() {
        return Ok(1);
    }
    let mut finder = Finder {
        text: &text,
        wanted: &wanted,
        tick,
        work: 0,
    };
    let (mut at, mut place) = (0, 1_i64);
    while let Some(found) = finder.is_at(at)? {
        if found {
            return Ok(place);
        }
        at = if blobs == [true, true] {
            at.saturating_add(1)
        } else {
            after(&text, at, true)
        };
        place = place.saturating_add(1);
    }
    Ok(0)
}

/// `substr()`. `length` is `None` if it was not given.
fn substr(value: &OwnedValue, from: &OwnedValue, length: Option<&OwnedValue>) -> OwnedValue {
    let Some(whole) = bytes(value) else {
        return OwnedValue::Null;
    };
    if *from == OwnedValue::Null || length == Some(&OwnedValue::Null) {
        return OwnedValue::Null;
    }
    let blob = matches!(value, OwnedValue::Blob(_));
    let whole = if blob { &whole } else { before_nul(&whole) };
    let size = |text: &[u8]| {
        let count = if blob {
            text.len()
        } else {
            characters(text, false)
        };
        i64::try_from(count).unwrap_or(i64::MAX)
    };
    let mut from = from.integer();
    let mut count = length.map_or(i64::MAX, OwnedValue::integer);
    if from < 0 {
        from = from.saturating_add(size(whole));
        if from < 0 {
            if count < 0 {
                count = 0;
            } else if length.is_some() {
                count = count.saturating_add(from);
            }
            from = 0;
        }
    } else if from > 0 {
        from = from.saturating_sub(1);
    } else if count > 0 {
        count = count.saturating_sub(1);
    }
    if count < 0 {
        // So many before the place.
        count = count.saturating_neg().min(from);
        from = from.saturating_sub(count);
    }
    let from = usize::try_from(from).unwrap_or(usize::MAX);
    let count = usize::try_from(count).unwrap_or(0);
    let step = |mut at: usize, count: usize| {
        if blob {
            return at.saturating_add(count).min(whole.len());
        }
        let mut left = count;
        while left > 0 && at < whole.len() {
            at = after(whole, at, true);
            left = left.saturating_sub(1);
        }
        at.min(whole.len())
    };
    let start = step(0, from);
    let end = step(start, count);
    let part = whole.get(start..end).unwrap_or_default();
    if blob {
        OwnedValue::Blob(part.into())
    } else {
        text(part)
    }
}

fn round(value: &OwnedValue, digits: Option<&OwnedValue>, most: usize) -> Result<OwnedValue> {
    /// From here on a real has no fraction.
    const WHOLE: f64 = 4_503_599_627_370_496.0;
    if *value == OwnedValue::Null || digits == Some(&OwnedValue::Null) {
        return Ok(OwnedValue::Null);
    }
    let digits = digits.map_or(0, OwnedValue::integer).clamp(0, 30);
    let real = value.as_real();
    if real.abs() > WHOLE {
        return Ok(OwnedValue::real(real));
    }
    let spec = Spec {
        alternate: true,
        exact: true,
        precision: Some(digits),
        ..Spec::default()
    };
    let mut out = Writer::new(most.max(400));
    out.real(b'f', real, spec)?;
    Ok(OwnedValue::real(Scanned::of(&out.finish()).value))
}

/// `replace()`
fn replace(
    [text, wanted, by]: [&[u8]; 3],
    most: usize,
    tick: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut finder = Finder {
        text,
        wanted,
        tick,
        work: 0,
    };
    let (mut at, mut kept) = (0, 0);
    let mut push = |bytes: &[u8]| {
        if out.len().saturating_add(bytes.len()) > most {
            return Err(too_long());
        }
        out.extend_from_slice(bytes);
        Ok(())
    };
    while let Some(found) = finder.is_at(at)? {
        if found {
            push(text.get(kept..at).unwrap_or_default())?;
            push(by)?;
            at = at.saturating_add(wanted.len());
            kept = at;
        } else {
            at = at.saturating_add(1);
        }
    }
    push(text.get(kept..).unwrap_or_default())?;
    Ok(out)
}

/// `trim()` and its like: without the characters of a set at the ends.
fn trim(
    function: Builtin,
    text: &[u8],
    set: &[u8],
    tick: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<OwnedValue> {
    let set = before_nul(set);
    let mut characters = Vec::new();
    let mut at = 0;
    while at < set.len() {
        let end = after(set, at, false);
        characters.push(set.get(at..end).unwrap_or_default());
        at = end;
    }
    let mut text = text;
    if function != Builtin::RightTrim {
        while !text.is_empty() {
            tick(set.len())?;
            let mut each = characters.iter();
            match each.find_map(|character| text.strip_prefix(*character)) {
                Some(rest) => text = rest,
                None => break,
            }
        }
    }
    if function != Builtin::LeftTrim {
        while !text.is_empty() {
            tick(set.len())?;
            let mut each = characters.iter();
            match each.find_map(|character| text.strip_suffix(*character)) {
                Some(rest) => text = rest,
                None => break,
            }
        }
    }
    Ok(self::text(text))
}

/// The texts of all values but `NULL`, with one between them.
fn concat(values: &[OwnedValue], between: &[u8], most: usize) -> Result<OwnedValue> {
    let mut out = Vec::new();
    for (place, value) in values.iter().filter_map(bytes).enumerate() {
        let between = if place > 0 { between } else { b"" };
        let more = between.len().saturating_add(value.len());
        if out.len().saturating_add(more) > most {
            return Err(too_long());
        }
        out.extend_from_slice(between);
        out.extend_from_slice(&value);
    }
    Ok(text(out))
}

/// Writes a character as SQLite does, which takes any number.
fn push_character(out: &mut Vec<u8>, character: u32) {
    let part = |shift: u32, mark: u8, bits: u8| {
        let part = u8::try_from(character >> shift & u32::from(bits)).unwrap_or(0);
        mark | part
    };
    match character {
        0..0x80 => out.push(part(0, 0, 0x7f)),
        0x80..0x800 => out.extend([part(6, 0xc0, 0x1f), part(0, 0x80, 0x3f)]),
        0x800..0x1_0000 => out.extend([
            part(12, 0xe0, 0x0f),
            part(6, 0x80, 0x3f),
            part(0, 0x80, 0x3f),
        ]),
        _ => out.extend([
            part(18, 0xf0, 0x07),
            part(12, 0x80, 0x3f),
            part(6, 0x80, 0x3f),
            part(0, 0x80, 0x3f),
        ]),
    }
}

fn digit(byte: u8) -> Option<u8> {
    let digit = char::from(byte).to_digit(16)?;
    u8::try_from(digit).ok()
}

/// `unhex()`. `ignored` are characters that may stand between the bytes. `None` if
/// anything else does.
fn unhex(
    text: &[u8],
    ignored: &[u8],
    tick: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<Option<Vec<u8>>> {
    let text = before_nul(text);
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(first) = text.get(at) {
        let Some(high) = digit(*first) else {
            let Some((character, end)) = next(text, at) else {
                break;
            };
            tick(ignored.len())?;
            let mut place = 0;
            loop {
                match next(ignored, place) {
                    None => return Ok(None),
                    Some((own, _)) if own == character => break,
                    Some((_, end)) => place = end,
                }
            }
            at = end;
            continue;
        };
        let low = text.get(at.saturating_add(1)).and_then(|byte| digit(*byte));
        let Some(low) = low else { return Ok(None) };
        out.push(high << 4 | low);
        at = at.saturating_add(2);
    }
    Ok(Some(out))
}

/// `unistr()`: writes the characters that `\0041` and the like stand for.
fn unistr(text: &[u8]) -> Result<Vec<u8>> {
    let wrong = || invalid("invalid Unicode escape");
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    loop {
        // One behind a NUL is none.
        let end = rest.iter().position(|byte| matches!(byte, 0 | b'\\'));
        let end = end.filter(|end| rest.get(*end) == Some(&b'\\'));
        let Some((plain, escape)) = end.and_then(|end| rest.split_at_checked(end)) else {
            out.extend_from_slice(rest);
            return Ok(out);
        };
        out.extend_from_slice(plain);
        let (skip, count) = match escape.get(1) {
            Some(b'\\') => {
                out.push(b'\\');
                rest = escape.get(2..).unwrap_or_default();
                continue;
            }
            Some(b'+') => (2, 6),
            Some(b'u') => (2, 4),
            Some(b'U') => (2, 8),
            Some(byte) if byte.is_ascii_hexdigit() => (1, 4),
            _ => return Err(wrong()),
        };
        let digits = escape
            .get(skip..)
            .and_then(|rest| rest.split_at_checked(count));
        let (digits, after) = digits.ok_or_else(wrong)?;
        let mut character = 0_u32;
        for byte in digits {
            let digit = digit(*byte).ok_or_else(wrong)?;
            character = character << 4 | u32::from(digit);
        }
        push_character(&mut out, character);
        rest = after;
    }
}

/// The functions of numbers. `NULL` for what is no number, and where there is no result.
fn maths(function: Builtin, arguments: &[OwnedValue]) -> OwnedValue {
    use std::f64::consts::PI;
    if function == Builtin::Pi {
        return OwnedValue::Real(PI);
    }
    let mut reals = Vec::with_capacity(2);
    for argument in arguments {
        match (function, number(argument)) {
            (_, None) => return OwnedValue::Null,
            // They are whole already.
            (Builtin::Ceil | Builtin::Floor | Builtin::Trunc, Some(OwnedValue::Integer(whole))) => {
                return OwnedValue::Integer(whole);
            }
            (_, Some(number)) => reals.push(number.as_real()),
        }
    }
    let logarithm = |real: f64, of: fn(f64) -> f64| (real > 0.0).then(|| of(real));
    let result = match (function, &reals[..]) {
        (Builtin::Ceil, [x]) => Some(x.ceil()),
        (Builtin::Floor, [x]) => Some(x.floor()),
        (Builtin::Trunc, [x]) => Some(x.trunc()),
        (Builtin::Sign, [x]) => {
            let sign = i64::from(*x > 0.0).saturating_sub(i64::from(*x < 0.0));
            return OwnedValue::Integer(sign);
        }
        (Builtin::Ln, [x]) => logarithm(*x, f64::ln),
        (Builtin::Log | Builtin::Log10, [x]) => logarithm(*x, f64::log10),
        (Builtin::Log2, [x]) => logarithm(*x, f64::log2),
        (Builtin::Log, [base, x]) => logarithm(*base, f64::ln)
            .filter(|base| *base != 0.0)
            .and_then(|base| Some(logarithm(*x, f64::ln)? / base)),
        (Builtin::Exp, [x]) => Some(x.exp()),
        (Builtin::Pow, [x, y]) => Some(x.powf(*y)),
        (Builtin::Mod, [x, y]) => Some(x % y),
        (Builtin::Sqrt, [x]) => Some(x.sqrt()),
        (Builtin::Radians, [x]) => Some(x * (PI / 180.0)),
        (Builtin::Degrees, [x]) => Some(x * (180.0 / PI)),
        (Builtin::Acos, [x]) => Some(x.acos()),
        (Builtin::Acosh, [x]) => Some(x.acosh()),
        (Builtin::Asin, [x]) => Some(x.asin()),
        (Builtin::Asinh, [x]) => Some(x.asinh()),
        (Builtin::Atan, [x]) => Some(x.atan()),
        (Builtin::Atan2, [y, x]) => Some(y.atan2(*x)),
        (Builtin::Atanh, [x]) => Some(x.atanh()),
        (Builtin::Cos, [x]) => Some(x.cos()),
        (Builtin::Cosh, [x]) => Some(x.cosh()),
        (Builtin::Sin, [x]) => Some(x.sin()),
        (Builtin::Sinh, [x]) => Some(x.sinh()),
        (Builtin::Tan, [x]) => Some(x.tan()),
        (Builtin::Tanh, [x]) => Some(x.tanh()),
        _ => None,
    };
    result.map_or(OwnedValue::Null, OwnedValue::real)
}

/// The least or the greatest. `NULL` if one is.
fn extreme(least: bool, arguments: &[OwnedValue], collation: Collation) -> OwnedValue {
    let how = Comparison {
        affinity: None,
        collation,
    };
    let mut best = OwnedValue::Null;
    for (place, value) in arguments.iter().enumerate() {
        if *value == OwnedValue::Null {
            return OwnedValue::Null;
        }
        let order = best.compared(value, how);
        // Of equal ones `min` gives the last and `max` the first, as SQLite does.
        if place == 0 || if least { order.is_ge() } else { order.is_lt() } {
            best = value.clone();
        }
    }
    best
}

fn absolute(value: &OwnedValue) -> Result<OwnedValue> {
    match value {
        OwnedValue::Null => Ok(OwnedValue::Null),
        OwnedValue::Integer(number) => {
            let size = number.checked_abs();
            let size = size.ok_or_else(|| invalid("integer overflow"))?;
            Ok(OwnedValue::Integer(size))
        }
        _ => Ok(OwnedValue::real(value.as_real().abs())),
    }
}

/// Calls a function whose result depends on its arguments alone. Asks `tick` about work
/// that is more than looking at each byte once.
pub(crate) fn call(
    function: Builtin,
    arguments: &[OwnedValue],
    collation: Collation,
    most: usize,
    tick: &mut dyn FnMut(usize) -> Result<()>,
) -> Result<OwnedValue> {
    use Builtin as B;
    // For those of texts, where a first `NULL` gives `NULL`.
    let first = arguments.first().and_then(bytes);
    let null = Ok(OwnedValue::Null);
    let limited = |size: usize| {
        if size > most {
            Err(too_long())
        } else {
            Ok(size)
        }
    };
    match (function, arguments) {
        (B::TypeOf, [value]) => Ok(OwnedValue::text(match value {
            OwnedValue::Null => "null",
            OwnedValue::Integer(_) => "integer",
            OwnedValue::Real(_) => "real",
            OwnedValue::Text(_) => "text",
            OwnedValue::Blob(_) => "blob",
        })),
        (B::Min | B::Max, _) => Ok(extreme(function == B::Min, arguments, collation)),
        (B::Abs, [value]) => absolute(value),
        (B::Round, [value, digits @ ..]) => round(value, digits.first(), most),
        (B::Char, _) => {
            let mut out = Vec::new();
            for value in arguments {
                let character = u32::try_from(value.integer()).ok();
                let character = character.filter(|character| *character <= 0x10_ffff);
                push_character(&mut out, character.unwrap_or(0xfffd));
            }
            limited(out.len())?;
            Ok(text(out))
        }
        (B::Concat, _) => concat(arguments, b"", most),
        (B::ConcatWith, [_, values @ ..]) => {
            first.map_or(null, |between| concat(values, &between, most))
        }
        (B::Format, _) => Ok(format(arguments, most)?.map_or(OwnedValue::Null, text)),
        (B::Quote | B::UnistrQuote, [value]) => {
            quote(value, function == B::UnistrQuote, most).map(text)
        }
        // `NULL` has no bytes here.
        (B::Hex, [_]) => {
            let bytes = first.unwrap_or_default();
            limited(bytes.len().saturating_mul(2))?;
            Ok(text(hex(&bytes).collect::<Vec<u8>>()))
        }
        (B::ZeroBlob, [size]) => {
            let size = usize::try_from(size.integer().max(0)).unwrap_or(usize::MAX);
            Ok(OwnedValue::Blob(vec![0; limited(size)?].into()))
        }
        (B::Version, []) => Ok(OwnedValue::text("3.55.0")),
        (B::OwnVersion, []) => Ok(OwnedValue::text(env!("CARGO_PKG_VERSION"))),
        (B::Substr, [value, from, length @ ..]) => Ok(substr(value, from, length.first())),
        (B::Instr, [value, wanted]) => {
            if first.is_none() || *wanted == OwnedValue::Null {
                return null;
            }
            instr([value, wanted], tick).map(OwnedValue::Integer)
        }
        (B::Length | B::OctetLength, [value]) => {
            let Some(whole) = first else { return null };
            let plain = !matches!(value, OwnedValue::Text(_)) || function == B::OctetLength;
            Ok(count(if plain {
                whole.len()
            } else {
                characters(before_nul(&whole), true)
            }))
        }
        (B::Lower | B::Upper, [_]) => {
            let Some(whole) = first else { return null };
            Ok(text(if function == B::Lower {
                whole.to_ascii_lowercase()
            } else {
                whole.to_ascii_uppercase()
            }))
        }
        (B::Unicode, [_]) => {
            let Some(whole) = first else { return null };
            let character = next(before_nul(&whole), 0);
            Ok(character.map_or(OwnedValue::Null, |(character, _)| {
                OwnedValue::Integer(character.into())
            }))
        }
        (B::Unistr, [_]) => first.map_or(null, |whole| Ok(text(unistr(&whole)?))),
        (B::Unhex, [_, ignored @ ..]) => {
            let ignored = ignored.first().map_or_else(|| Some(Arc::default()), bytes);
            let (Some(whole), Some(ignored)) = (first, ignored) else {
                return null;
            };
            let found = unhex(&whole, &ignored, tick)?;
            Ok(found.map_or(OwnedValue::Null, |bytes| OwnedValue::Blob(bytes.into())))
        }
        (B::Trim | B::LeftTrim | B::RightTrim, [_, set @ ..]) => {
            let set = set.first().map_or_else(|| Some((*b" ").into()), bytes);
            let (Some(whole), Some(set)) = (first, set) else {
                return null;
            };
            trim(function, &whole, &set, tick)
        }
        (B::Replace, [_, wanted, by]) => {
            let (Some(whole), Some(wanted)) = (first, bytes(wanted)) else {
                return null;
            };
            if before_nul(&wanted).is_empty() {
                return Ok(text(whole));
            }
            let Some(by) = bytes(by) else { return null };
            replace([&whole, &wanted, &by], most, tick).map(text)
        }
        _ => Ok(maths(function, arguments)),
    }
}

/// `random()`: any integer but the least, whose `abs()` would fail.
pub(crate) fn random(bytes: [u8; 8]) -> OwnedValue {
    OwnedValue::Integer(i64::from_le_bytes(bytes).max(i64::MIN.saturating_add(1)))
}

/// How many bytes `randomblob()` makes, at least one.
pub(crate) fn random_size(count: &OwnedValue, most: usize) -> Result<usize> {
    let count = usize::try_from(count.integer().max(1)).unwrap_or(usize::MAX);
    if count > most {
        return Err(too_long());
    }
    Ok(count)
}
