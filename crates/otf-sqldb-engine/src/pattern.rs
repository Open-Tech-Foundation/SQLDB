//! `LIKE` and `GLOB`, by SQLite's rules.

/// Which characters of a pattern mean something.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wildcards {
    /// Stands for any text. 0 if nothing does.
    all: u32,
    /// Stands for one character.
    one: u32,
    /// Makes the next character stand for itself.
    escape: Option<u32>,
    /// Whether `[…]` stands for one of a set, and case matters.
    glob: bool,
}

impl Wildcards {
    pub(crate) const GLOB: Self = Self {
        all: b'*' as u32,
        one: b'?' as u32,
        escape: None,
        glob: true,
    };

    pub(crate) const LIKE: Self = Self {
        all: b'%' as u32,
        one: b'_' as u32,
        escape: None,
        glob: false,
    };

    /// `LIKE … ESCAPE`. A wildcard that escapes is no wildcard.
    pub(crate) fn escaped(escape: u32) -> Self {
        let but = |own| if own == escape { 0 } else { own };
        Self {
            all: but(Self::LIKE.all),
            one: but(Self::LIKE.one),
            escape: Some(escape),
            glob: false,
        }
    }
}

/// The next character, and where the one after it starts. SQLite's reading, which
/// takes any bytes. `None` at the end.
pub(crate) fn next(text: &[u8], at: usize) -> Option<(u32, usize)> {
    let first = *text.get(at)?;
    let mut at = at.saturating_add(1);
    let mut value = u32::from(match first {
        0..=0xbf => return Some((first.into(), at)),
        0xc0..=0xdf => first & 0x1f,
        0xe0..=0xef => first & 0x0f,
        0xf0..=0xf7 => first & 0x07,
        0xf8..=0xfb => first & 0x03,
        0xfc..=0xfd => first & 0x01,
        0xfe..=0xff => 0,
    });
    while let Some(byte) = text.get(at).filter(|byte| **byte & 0xc0 == 0x80) {
        value = value << 6 | u32::from(byte & 0x3f);
        at = at.saturating_add(1);
    }
    if value < 0x80 || value & 0xffff_f800 == 0xd800 {
        value = 0xfffd;
    }
    Some((value, at))
}

/// A text up to its first NUL, where SQLite stops.
pub(crate) fn before_nul(text: &[u8]) -> &[u8] {
    let end = text.iter().position(|byte| *byte == 0);
    text.get(..end.unwrap_or(text.len())).unwrap_or_default()
}

/// The character that a text consists of, if it is just one.
pub(crate) fn single(text: &[u8]) -> Option<u32> {
    let text = before_nul(text);
    let (character, end) = next(text, 0)?;
    (end == text.len()).then_some(character)
}

/// Whether a character is in the set that starts at `at`, after its `[`, and where
/// the pattern goes on. `None` if the set has no end.
fn in_set(pattern: &[u8], mut at: usize, character: u32) -> Option<(bool, usize)> {
    let mut take = || {
        let (found, after) = next(pattern, at)?;
        at = after;
        Some((found, pattern.get(after).copied()))
    };
    let mut inverted = false;
    let mut seen = false;
    let mut before = None;
    let (mut now, mut following) = take()?;
    if now == u32::from(b'^') {
        inverted = true;
        (now, following) = take()?;
    }
    if now == u32::from(b']') {
        seen = character == now;
        (now, following) = take()?;
    }
    while now != u32::from(b']') {
        match (before, following) {
            (Some(low), Some(byte)) if now == u32::from(b'-') && byte != b']' => {
                let (high, _) = take()?;
                seen |= (low..=high).contains(&character);
                before = None;
            }
            _ => {
                seen |= character == now;
                before = Some(now);
            }
        }
        (now, following) = take()?;
    }
    Some((seen != inverted, at))
}

/// Whether the text fits the pattern. Calls `tick` for each character it looks at,
/// which can stop it.
pub(crate) fn matches<E>(
    pattern: &[u8],
    text: &[u8],
    wildcards: Wildcards,
    mut tick: impl FnMut() -> Result<(), E>,
) -> Result<bool, E> {
    let (pattern, text) = (before_nul(pattern), before_nul(text));
    let (mut at, mut place) = (0, 0);
    // The pattern after the last wildcard for any text, and where that text ends. If
    // the rest does not fit, it takes one character more. One before it need not.
    let mut last: Option<(usize, usize)> = None;
    loop {
        tick()?;
        let fits = match next(pattern, at) {
            None if place >= text.len() || last.is_some_and(|(after, _)| after == at) => {
                return Ok(true);
            }
            None => None,
            Some((wanted, after)) if wanted == wildcards.all => {
                last = Some((after, place));
                at = after;
                continue;
            }
            Some((wanted, after)) => {
                let Some((found, end)) = next(text, place) else {
                    return Ok(false);
                };
                let folded = |character: u32| match u8::try_from(character) {
                    Ok(byte) if !wildcards.glob => byte.to_ascii_lowercase().into(),
                    _ => character,
                };
                let same = |wanted| folded(wanted) == folded(found);
                let after = if Some(wanted) == wildcards.escape {
                    match next(pattern, after) {
                        Some((wanted, after)) => same(wanted).then_some(after),
                        None => return Ok(false),
                    }
                } else if wildcards.glob && wanted == u32::from(b'[') {
                    match in_set(pattern, after, found) {
                        Some((seen, after)) => seen.then_some(after),
                        None => return Ok(false),
                    }
                } else {
                    (wanted == wildcards.one || same(wanted)).then_some(after)
                };
                after.map(|after| (after, end))
            }
        };
        (at, place) = match (fits, last) {
            (Some(both), _) => both,
            (None, Some((after, end))) => {
                let Some((_, end)) = next(text, end) else {
                    return Ok(false);
                };
                last = Some((after, end));
                (after, end)
            }
            (None, None) => return Ok(false),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(pattern: &str, text: &str, wildcards: Wildcards) -> bool {
        matches::<()>(pattern.as_bytes(), text.as_bytes(), wildcards, || Ok(())).unwrap()
    }

    #[test]
    fn like_ignores_the_case_of_ascii_only() {
        for (pattern, text, expected) in [
            ("", "", true),
            ("", "a", false),
            ("%", "", true),
            ("%%", "abc", true),
            ("a%c", "AbbC", true),
            ("a%b%c", "axbxbxc", true),
            ("a%b%c", "axbxbx", false),
            ("_", "é", true),
            ("_", "", false),
            ("%_", "", false),
            ("%__", "ab", true),
            ("É", "é", false),
            ("%é%", "caféx", true),
            ("[a]", "a", false),
            ("a", "ab", false),
            ("a\0b", "a", true),
        ] {
            assert_eq!(
                check(pattern, text, Wildcards::LIKE),
                expected,
                "{pattern:?} {text:?}"
            );
        }
    }

    #[test]
    fn an_escaped_character_stands_for_itself() {
        let like =
            |pattern, text, escape| check(pattern, text, Wildcards::escaped(u32::from(escape)));
        assert!(like("a\\%", "a%", '\\'));
        assert!(!like("a\\%", "ab", '\\'));
        assert!(like("%\\__", "x_y", '\\'));
        assert!(!like("%\\__", "xyz", '\\'));
        assert!(!like("a\\", "a", '\\'));
        assert!(!like("a\\", "a\\", '\\'));
        assert!(like("%%x", "%x", '%'));
        assert!(!like("%%x", "ax", '%'));
        assert!(like("__", "_", '_'));
        assert!(!like("___", "_x", '_'));
        assert!(like("xA", "a", 'x'));
    }

    #[test]
    fn glob_has_sets() {
        for (pattern, text, expected) in [
            ("a*", "abc", true),
            ("A*", "abc", false),
            ("?", "é", true),
            ("[abc]", "b", true),
            ("[^abc]", "b", false),
            ("[^abc]", "d", true),
            ("[a-c]", "b", true),
            ("[a-]", "-", true),
            ("[]]", "]", true),
            ("[]-a]", "_", false),
            ("[^]]", "]", false),
            ("[a", "a", false),
            ("[", "[", false),
            ("*[0-9]x", "ab5x", true),
            ("*[0-9]x", "ab5y", false),
            ("[é-ü]", "ö", true),
        ] {
            assert_eq!(
                check(pattern, text, Wildcards::GLOB),
                expected,
                "{pattern:?} {text:?}"
            );
        }
    }

    #[test]
    fn a_match_can_be_stopped() {
        let pattern = "%a".repeat(2000);
        let text = "a".repeat(1999) + &"b".repeat(100_000);
        let mut left = 10_000;
        let stopped = matches(pattern.as_bytes(), text.as_bytes(), Wildcards::LIKE, || {
            left -= 1;
            if left == 0 { Err("stopped") } else { Ok(()) }
        });
        assert_eq!(stopped, Err("stopped"));
    }

    #[test]
    fn only_one_character_can_escape() {
        assert_eq!(single(b"a"), Some(97));
        assert_eq!(single("é".as_bytes()), Some(0xe9));
        assert_eq!(single(b""), None);
        assert_eq!(single(b"ab"), None);
        assert_eq!(single(b"a\0b"), Some(97));
        assert_eq!(single(b"\xff"), Some(0xfffd));
    }
}
