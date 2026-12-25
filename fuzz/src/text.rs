//! Changes a text by its words, so that most of what comes out is still sound. Changed
//! byte by byte, nearly all SQL fails to parse, and what comes after is never tested.

use std::ops::Range;

use libfuzzer_sys::fuzzer_mutate;
use otf_sqldb_syntax::{Options, parse};

/// What to put into a text.
pub struct Words {
    /// Whether it is for SQL, and not for JSON.
    is_sql: bool,
    /// Names that often mean something.
    pub names: &'static [&'static str],
    /// Other values.
    pub values: &'static [&'static str],
    /// Values around another, which stands where the `$` is.
    pub around: &'static [&'static str],
    /// What can stand at the end.
    pub ends: &'static [&'static str],
}

/// For SQL. The names are those in the schemas of the targets.
pub const SQL: Words = Words {
    is_sql: true,
    names: &[
        "a", "b", "c", "d", "e", "id", "rowid", "t", "u", "p", "g", "v", "w", "x", "k",
    ],
    values: &[
        "0",
        "-1",
        "2.5",
        "9223372036854775807",
        "1e300",
        "NULL",
        "'a'",
        "''",
        "'12'",
        "x'00ff'",
        "?1",
        "rowid",
        "(SELECT 1)",
        "\"a\"",
        "current_date",
    ],
    around: &[
        "($)",
        "-$",
        "+$",
        "NOT $",
        "$ + 1",
        "$ || 'x'",
        "$ IS NULL",
        "$ = 1",
        "$ < 2",
        "$, $",
        "$ IN (1, $)",
        "$ BETWEEN 0 AND $",
        "$ COLLATE nocase",
        "CASE WHEN $ THEN 1 ELSE $ END",
        "CASE $ WHEN 1 THEN 2 END",
        "CAST($ AS INTEGER)",
        "abs($)",
        "count($)",
        "max($)",
        "total(DISTINCT $)",
        "coalesce($, 1)",
        "typeof($)",
        "length($)",
        "substr($, 2)",
        "(SELECT $)",
        "(SELECT max($) FROM t)",
        "$ LIKE '%a_'",
        "($, 1) = (1, $)",
        "$ IN (SELECT a FROM t)",
        "EXISTS (SELECT $)",
        "$ AS x",
        "$ DESC",
        "$ AND $",
        "sum($) OVER (ORDER BY $)",
    ],
    ends: &[
        " WHERE a > 1",
        " ORDER BY 1",
        " LIMIT 2",
        " LIMIT 1 OFFSET 1",
        " GROUP BY a",
        " UNION SELECT 1",
        " EXCEPT SELECT a FROM t",
        " RETURNING *",
        " RETURNING a, rowid",
        " ON CONFLICT DO NOTHING",
        "; SELECT * FROM t",
        "; COMMIT",
        "; DELETE FROM t",
        "; PRAGMA integrity_check",
        " STRICT",
        " WITHOUT ROWID",
        "\nCREATE INDEX i ON t(a)",
    ],
};

/// For the objects of a schema, one on each line. Their names are used by others, so few
/// new ones come in.
pub const SCHEMA: Words = Words {
    is_sql: true,
    names: &["a", "b", "c", "rowid"],
    values: &["0", "-1", "2.5", "NULL", "'a'", "x'00'", "(1 + 2)", "\"a\""],
    around: &[
        "($)",
        "$ COLLATE nocase",
        "$ DESC",
        "$ UNIQUE",
        "$ NOT NULL",
        "$ DEFAULT 1",
        "$ CHECK (1)",
        "$, z",
        "$ + 1",
        "abs($)",
        "$ REFERENCES t(a)",
        "$ AS (1)",
    ],
    ends: &[
        " STRICT",
        " WITHOUT ROWID",
        "\nCREATE INDEX i9 ON t(a)",
        "\nCREATE TABLE z(a, b)",
        "\nCREATE UNIQUE INDEX i8 ON t(b, a DESC) WHERE a > 1",
        "\nCREATE VIEW y AS SELECT 1",
        "\nCREATE TRIGGER q AFTER INSERT ON t BEGIN SELECT new.a; END",
    ],
};

/// For JSON.
pub const JSON: Words = Words {
    is_sql: false,
    names: &["null", "true", "false", "Infinity", "NaN"],
    values: &[
        "0",
        "-1.5e3",
        "\"a\"",
        "'b\\n'",
        "null",
        "true",
        "[]",
        "{}",
        "+.5",
        "0x1F",
        "\"\\u00e9\"",
        "9223372036854775808",
    ],
    around: &[
        "[$]",
        "[$, $]",
        "{\"a\": $}",
        "{b: $, \"a b\": 1}",
        "[$,]",
        "/* c */ $",
        " $ ",
    ],
    ends: &[" ", " // c", "\n"],
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Name,
    Number,
    Text,
    Sign,
    Open,
    Close,
    Comma,
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, most: usize) -> usize {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((mixed ^ (mixed >> 31)) % most.max(1) as u64) as usize
    }

    fn of<'a, T: ?Sized>(&mut self, all: &[&'a T]) -> &'a T {
        all[self.below(all.len())]
    }
}

/// The words of a text, and what they are.
fn words(text: &str) -> Vec<(Kind, Range<usize>)> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let start = at;
        let is_word = |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | 128..);
        let run = |from: usize, of: &dyn Fn(&u8) -> bool| {
            from + bytes[from..].iter().take_while(|byte| of(byte)).count()
        };
        let kind = match byte {
            _ if byte.is_ascii_whitespace() => {
                at += 1;
                continue;
            }
            b'0'..=b'9' => {
                at = run(at, &|byte| is_word(byte) || *byte == b'.');
                Kind::Number
            }
            b'\'' | b'"' | b'`' => {
                at = run(at + 1, &|other| *other != byte) + 1;
                Kind::Text
            }
            _ if is_word(&byte) => {
                at = run(at, &is_word);
                Kind::Name
            }
            b'(' | b'[' | b'{' => {
                at += 1;
                Kind::Open
            }
            b')' | b']' | b'}' => {
                at += 1;
                Kind::Close
            }
            b',' => {
                at += 1;
                Kind::Comma
            }
            _ => {
                at = run(at, &|byte| b"<>=!|&*/%+-~".contains(byte)).max(at + 1);
                Kind::Sign
            }
        };
        at = at.min(bytes.len());
        // Never inside a character: all that end a word are ASCII.
        found.push((kind, start..at));
    }
    found
}

/// From the opening bracket at this word to the closing one.
fn closed(words: &[(Kind, Range<usize>)], open: usize) -> Option<Range<usize>> {
    let mut depth = 0_usize;
    for (kind, at) in &words[open..] {
        match kind {
            Kind::Open => depth += 1,
            Kind::Close => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(words[open].1.start..at.end);
        }
    }
    None
}

/// A name that is written in capitals is mostly a keyword, which only another one of the
/// text may replace.
fn is_keyword(word: &str) -> bool {
    word.len() > 1 && word.bytes().all(|byte| byte.is_ascii_uppercase())
}

fn change(text: &str, with: &Words, rng: &mut Rng) -> Option<String> {
    let words = words(text);
    if words.is_empty() {
        return None;
    }
    let put =
        |at: Range<usize>, new: &str| Some([&text[..at.start], new, &text[at.end..]].concat());
    let place = rng.below(words.len());
    let (kind, at) = words[place].clone();
    let own = &text[at.clone()];
    let is_value =
        matches!(kind, Kind::Number | Kind::Text) || (kind == Kind::Name && !is_keyword(own));
    // The name of a member of an object can only be another name.
    if !with.is_sql && text[at.end..].trim_start().starts_with(':') {
        return put(at, ["a", "'b c'", "\"\\u0041\"", "$_"][rng.below(4)]);
    }
    match rng.below(10) {
        // By another of its kind, from the text or from the lists.
        0..=2 => {
            let alike: Vec<&str> = words
                .iter()
                .filter(|(other, _)| *other == kind)
                .map(|(_, at)| &text[at.clone()])
                .filter(|other| is_keyword(other) == is_keyword(own))
                .collect();
            let new = match kind {
                Kind::Name if !is_keyword(own) && rng.below(2) == 0 => rng.of(with.names),
                Kind::Number | Kind::Text if rng.below(2) == 0 => rng.of(with.values),
                _ => rng.of(&alike),
            };
            put(at, new)
        }
        3 if is_value => put(at, rng.of(with.values)),
        4 | 5 if is_value => put(at, &rng.of(with.around).replace('$', own)),
        // Something in brackets by something else in brackets.
        6 => {
            let open = |place: &usize| words[*place].0 == Kind::Open;
            let opens: Vec<usize> = (0..words.len()).filter(open).collect();
            if opens.is_empty() {
                return None;
            }
            let one = closed(&words, opens[rng.below(opens.len())])?;
            let other = closed(&words, opens[rng.below(opens.len())])?;
            let other = text[other].to_owned();
            put(one, &other)
        }
        // One of a list away, or twice.
        7 if kind == Kind::Comma => {
            let (_, next) = words
                .get(place + 1)
                .filter(|(kind, _)| *kind != Kind::Open)?;
            put(at.start..next.end, "")
        }
        7 if is_value => put(at, &format!("{own}, {own}")),
        8 => Some([text, rng.of(with.ends)].concat()),
        // Without its last part.
        9 if with.is_sql && place > 0 && rng.below(4) == 0 => Some(text[..at.start].to_owned()),
        _ => None,
    }
}

/// Whether each statement of a text can be parsed. Lines of a schema are apart.
fn parses(text: &str) -> bool {
    let all = |text: &str| {
        let mut from = 0;
        loop {
            match parse(text, from, &Options::untrusted()) {
                Ok(Some(parsed)) => from = parsed.next,
                Ok(None) => return from > 0,
                Err(_) => return false,
            }
        }
    };
    all(text) || text.lines().all(all)
}

/// Changes the text after some bytes that are not text. One time in eight byte by
/// byte, as also if it is no text.
pub fn mutate(
    data: &mut [u8],
    size: usize,
    most: usize,
    seed: u32,
    before: usize,
    with: &Words,
) -> usize {
    let mut rng = Rng(seed.into());
    let kept = before.min(size);
    let text = std::str::from_utf8(&data[kept..size]).map(str::to_owned);
    if let Ok(text) = text
        && rng.below(8) > 0
    {
        // Most of them must parse. What does not is tested as well.
        let any = !with.is_sql || rng.below(8) == 0;
        for _ in 0..20 {
            let Some(new) = change(&text, with, &mut rng) else {
                continue;
            };
            let end = kept + new.len();
            if end <= most && (any || parses(&new)) {
                data[kept..end].copy_from_slice(new.as_bytes());
                return end;
            }
        }
    }
    fuzzer_mutate(data, size, most)
}
