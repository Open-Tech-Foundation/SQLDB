//! Random JSON, paths into it, and queries of `json_each` and `json_tree`.
use std::path::Path;

use otf_sqldb_sim::Rng;

use crate::results::{Defined, Summary, Table};

const NAMES: &[&str] = &[
    "a", "b", "c1", "", "a.b", "x y", "é", "\\u0061", "q\\\"r", "[0]", "$", "_", "a\\nb", "0",
    "null",
];

const PLAIN: &[&str] = &[
    "null",
    "true",
    "false",
    "0",
    "-0",
    "1",
    "-12",
    "9223372036854775807",
    "9223372036854775808",
    "-9223372036854775808",
    "-9223372036854775809",
    "123456789012345678901234567890",
    "1.5",
    "-0.0",
    "1e3",
    "1E-5",
    "2.5e+10",
    "1e400",
    "0.1",
    "100000000000000000000.0",
    "\"\"",
    "\"a\"",
    "\"é\"",
    "\"\\n\\t\\\\\\/\"",
    "\"\\u00e9\\ud83d\\ude00\"",
    "\"\\ud83d\"",
    "\"\\u0000x\"",
    "\"it's\"",
    "\"a long text of more than eleven bytes\"",
    "[]",
    "{}",
];

/// What only JSON5 has, and what nothing has.
const ODD: &[&str] = &[
    "'a'",
    "'a\"b'",
    "'\\'\\v\\0'",
    "\"\\x41\"",
    "\"a\\\nb\"",
    "\"a\\\r\nb\\\n\"",
    "\"a\tb\"",
    "+1",
    "+0x1F",
    "-0x10",
    "0xffffffffffffffff",
    "0x7fffffffffffffff",
    "-0x8000000000000000",
    "0x123456789abcdef01",
    ".5",
    "5.",
    "-.5e1",
    "+5.e2",
    "Infinity",
    "-Infinity",
    "+inf",
    "-INF",
    "nan",
    "NaN",
    "QNaN",
    "inf",
    "infinitys",
    "01",
    "-",
    "+",
    ".",
    "1.e",
    "1e",
    "1.2.3",
    "1e2e3",
    "0x",
    "- 1",
    "tru",
    "truex",
    "nul",
    "\"a",
    "\"\\q\"",
    "\"\\u12\"",
    "\"\\01\"",
    "''",
    "True",
    "--1",
    "1a",
    "\"\\\u{2028}x\"",
];

const SPACES: &[&str] = &[
    " ",
    "\n",
    "\t ",
    "/* a */",
    "/**/",
    "// b\n",
    "\u{a0}",
    "\u{feff}",
    "\u{2003}",
    "\u{b}",
    "\u{3000}",
    "/*",
    "/",
    "// c\u{2028}",
    "//",
];

fn one<'a>(rng: &mut Rng, of: &[&'a str]) -> &'a str {
    of[rng.index(of.len())]
}

struct Writer<'r> {
    rng: &'r mut Rng,
    /// How often, of a hundred, something is not plain JSON.
    odd: u64,
    text: String,
}

impl Writer<'_> {
    fn space(&mut self) {
        if self.rng.percent(10) {
            self.text += if self.rng.percent(self.odd) {
                one(self.rng, SPACES)
            } else {
                " "
            };
        }
    }

    fn mark(&mut self, mark: &str) {
        self.space();
        // One too many, or too few.
        if !self.rng.percent(self.odd / 8) {
            self.text += mark;
        }
        if self.rng.percent(self.odd / 8) {
            self.text += one(self.rng, &[",", ":", "}", "]", "[", "x", "\\"]);
        }
        self.space();
    }

    fn value(&mut self, depth: usize) {
        self.space();
        match self.rng.below(if depth == 0 { 6 } else { 12 }) {
            0..=5 => {
                let odd = self.rng.percent(self.odd);
                self.text += one(self.rng, if odd { ODD } else { PLAIN });
            }
            kind => {
                let object = kind < 9;
                self.text += if object { "{" } else { "[" };
                let count = self.rng.index(4);
                for place in 0..count {
                    if place > 0 {
                        self.mark(",");
                    }
                    if object {
                        let name = one(self.rng, NAMES);
                        if self.rng.percent(self.odd) {
                            self.text += &match self.rng.below(3) {
                                0 => format!("'{name}'"),
                                1 => one(
                                    self.rng,
                                    &["a", "$b_1", "é", "true", "nan", "infinity", "\\u0062c", "1"],
                                )
                                .to_owned(),
                                _ => name.to_owned(),
                            };
                        } else {
                            self.text += &format!("\"{name}\"");
                        }
                        self.mark(":");
                    }
                    self.value(depth - 1);
                }
                if self.rng.percent(self.odd / 3) {
                    self.text.push(',');
                }
                self.mark(if object { "}" } else { "]" });
            }
        }
        self.space();
    }
}

fn document(rng: &mut Rng) -> String {
    let odd = if rng.percent(50) { 0 } else { 30 };
    let mut writer = Writer {
        rng,
        odd,
        text: String::new(),
    };
    writer.value(4);
    writer.text
}

fn path(rng: &mut Rng) -> String {
    let mut path = "$".to_owned();
    for _ in 0..rng.index(4) {
        path += &match rng.below(8) {
            0..=2 => format!("[{}]", rng.below(4)),
            3 => format!("[#-{}]", rng.below(4)),
            4 => one(
                rng,
                &[
                    "[#]",
                    "[",
                    "[x]",
                    "[1",
                    "[#-]",
                    ".",
                    "..a",
                    "x",
                    ".\"a",
                    "[99999999999999999999]",
                ],
            )
            .to_owned(),
            5 => format!(".\"{}\"", one(rng, NAMES)),
            _ => format!(".{}", one(rng, &["a", "b", "c1", "é", "true"])),
        };
    }
    if rng.percent(3) {
        path.split_off(1)
    } else {
        path
    }
}

/// Whether damaged JSONB has an escape that JSON has not and SQLite takes: a zero byte
/// after a backslash, or `x` or `u` without its digits. What is no UTF-8 after a line that
/// goes on, SQLite changes.
fn has_odd_escape(blob: &[u8]) -> bool {
    let hex =
        |digits: Option<&[u8]>| digits.is_some_and(|own| own.iter().all(u8::is_ascii_hexdigit));
    (0..blob.len()).any(|place| match &blob[place..] {
        [b'\\', 0, ..] => true,
        [b'\\', b'x', rest @ ..] => !hex(rest.get(..2)),
        [b'\\', b'u', rest @ ..] => !hex(rest.get(..4)),
        [b'\\', b'\r', b'\n', rest @ ..]
        | [b'\\', b'\r' | b'\n', rest @ ..]
        | [b'\\', 0xe2, 0x80, 0xa8 | 0xa9, rest @ ..] => std::str::from_utf8(rest).is_err(),
        _ => false,
    })
}

/// Compares the rows of random JSON, as text and as JSONB that SQLite made or that was
/// damaged since.
///
/// # Errors
///
/// When the database cannot be made.
pub fn walked(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut rng = Rng::new(seed);
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let mut made = vec!["CREATE TABLE t(a)".to_owned()];
    let scratch = rusqlite::Connection::open_in_memory().map_err(|error| error.to_string())?;
    for _ in 0..300 {
        let text = document(&mut rng);
        let blob: Option<Vec<u8>> = scratch
            .query_row("SELECT jsonb(?1)", [&text], |row| row.get(0))
            .ok();
        let Some(mut blob) = blob.filter(|_| rng.percent(40)) else {
            made.push(format!("INSERT INTO t VALUES ({})", quote(&text)));
            continue;
        };
        if rng.percent(40) {
            let place = rng.index(blob.len());
            blob[place] = u8::try_from(rng.below(256)).unwrap_or(0);
        }
        // SQLite does not say of all JSONB that it is damaged, and we do.
        let sound: bool = scratch
            .query_row("SELECT json_valid(?1, 8)", [&blob], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        let odd = has_odd_escape(&blob);
        if sound && !odd {
            let hex: String = blob.iter().map(|byte| format!("{byte:02x}")).collect();
            made.push(format!("INSERT INTO t VALUES (x'{hex}')"));
        }
    }
    let table = Table::new(directory, &made)?;
    let mut summary = Summary::default();
    for (row, sql) in made.iter().enumerate().skip(1) {
        for _ in 0..2 {
            let name = one(&mut rng, &["json_tree", "json_tree", "json_each"]);
            let path = if rng.percent(60) {
                format!(", {}", quote(&path(&mut rng)))
            } else {
                String::new()
            };
            let query = format!("SELECT j.* FROM t, {name}(a{path}) AS j WHERE t.rowid = {row}");
            if let Err(what) = table.compare((&query, Defined::Order), &mut summary) {
                // SQLite sees that a path is wrong only as far as it follows it. Where
                // nothing is on the way, it finds no rows.
                let lazy = what.starts_with("we say: bad JSON path")
                    && table.their_rows(&query).is_ok_and(|rows| rows.is_empty());
                if lazy {
                    summary.contradicted += 1;
                    continue;
                }
                summary.findings.push((format!("{}\n{query}", sql), what));
            }
        }
    }
    Ok(summary)
}
