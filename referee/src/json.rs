//! Random JSON, paths into it, and queries of the functions of JSON.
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

/// Values that are no JSON, or look like it.
const VALUES: &[&str] = &[
    "NULL",
    "1",
    "-7",
    "9223372036854775807",
    "1.5",
    "-0.0",
    "0.1",
    "1e300",
    "9e999",
    "-9e999",
    "'a'",
    "''",
    "'it\"s \\ é'",
    "char(1, 9, 10, 31, 127, 47)",
    "'a' || char(0) || 'b'",
    "'[1]'",
    "'null'",
    "x'00'",
    "x'616263'",
    "x'5b315d'",
];

/// Where `->` looks: also what is no path.
const SHORT: &[&str] = &[
    "0", "1", "-1", "-9", "'a'", "'b'", "'0'", "'[0]'", "'[#-1]'", "'a.b'", "'x y'", "''", "'é'",
    "1.0", "NULL", "'$'", "'$.a'", "'$['", "'a\"b'", "'_'",
];

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A path that mostly leads somewhere, or right after it.
fn near(rng: &mut Rng) -> String {
    if rng.percent(4) {
        return "NULL".to_owned();
    }
    if rng.percent(40) {
        return quote(&path(rng));
    }
    let steps = rng.index(4);
    let steps = (0..steps).map(|_| {
        one(
            rng,
            &[
                "[0]",
                "[1]",
                "[2]",
                "[#]",
                "[#-1]",
                ".a",
                ".b",
                ".c1",
                ".\"a\"",
                ".\"x\\ty\"",
                ".new",
                ".\"\"",
            ],
        )
    });
    quote(&format!("${}", steps.collect::<String>()))
}

/// Something that is JSON, mostly.
fn json(rng: &mut Rng, depth: usize) -> String {
    match rng.below(if depth == 0 { 6 } else { 12 }) {
        0..=3 => quote(&document(rng)),
        4 => format!("jsonb({})", quote(&document(rng))),
        5 => one(
            rng,
            &[
                "'{\"a\":[1,2,{\"b\":null}],\"b\":\"x\"}'",
                "'[[1,2],{\"a\":{\"c1\":true}},\"t\"]'",
                "'{}'",
                "'[]'",
                "'{\"a\":1,\"a\":{\"b\":2}}'",
            ],
        )
        .to_owned(),
        _ => function(rng, depth - 1),
    }
}

fn value(rng: &mut Rng, depth: usize) -> String {
    if rng.percent(60) {
        one(rng, VALUES).to_owned()
    } else {
        json(rng, depth)
    }
}

/// A call of a function of JSON.
fn function(rng: &mut Rng, depth: usize) -> String {
    let values = |rng: &mut Rng, count: usize| -> Vec<String> {
        (0..count).map(|_| value(rng, depth)).collect()
    };
    let changes = |rng: &mut Rng| -> String {
        let count = rng.index(3);
        let odd = rng.percent(2);
        let mut all = json(rng, depth);
        for _ in 0..count {
            all += &format!(", {}, {}", near(rng), value(rng, depth));
        }
        if odd {
            all += ", '$'";
        }
        all
    };
    let binary = if rng.percent(25) { "b" } else { "" };
    match rng.below(24) {
        0 | 1 => format!("json{binary}({})", json(rng, depth)),
        2 => {
            let count = rng.index(4);
            format!("json{binary}_array({})", values(rng, count).join(", "))
        }
        3 => {
            let mut all = Vec::new();
            for _ in 0..rng.index(3) {
                let label = if rng.percent(3) { "1" } else { "'k\"'" };
                all.push(format!("{label}, {}", value(rng, depth)));
            }
            format!("json{binary}_object({})", all.join(", "))
        }
        4..=6 => format!("json{binary}_set({})", changes(rng)),
        7 => format!("json{binary}_insert({})", changes(rng)),
        8 => format!("json{binary}_replace({})", changes(rng)),
        9 => format!("json{binary}_array_insert({})", changes(rng)),
        10 | 11 => {
            let mut all = json(rng, depth);
            for _ in 0..rng.index(3) {
                all += &format!(", {}", near(rng));
            }
            format!("json{binary}_remove({all})")
        }
        12 | 13 => format!(
            "json{binary}_patch({}, {})",
            json(rng, depth),
            json(rng, depth)
        ),
        14 | 15 => {
            let mut all = json(rng, depth);
            for _ in 0..rng.index(3) {
                all += &format!(", {}", near(rng));
            }
            format!("json{binary}_extract({all})")
        }
        16 | 17 => {
            let arrow = one(rng, &["->", "->>"]);
            format!("({} {arrow} {})", json(rng, depth), one(rng, SHORT))
        }
        18 => format!("json_type({}, {})", json(rng, depth), near(rng)),
        19 => format!("json_array_length({}, {})", json(rng, depth), near(rng)),
        20 => {
            let indent = one(rng, &["", ", '  '", ", ''", ", NULL", ", char(9)"]);
            format!("json_pretty({}{indent})", json(rng, depth))
        }
        21 => format!("json_quote({})", value(rng, depth)),
        22 => {
            let own = if rng.percent(50) {
                json(rng, depth)
            } else {
                one(rng, VALUES).to_owned()
            };
            let flags = rng.below(17);
            format!("json_valid({own}, {flags})")
        }
        _ => {
            let other = one(rng, &["coalesce", "max", "min", "ifnull"]);
            let own = values(rng, 2);
            // A value that passes through stays JSON.
            format!("json_array({other}({}))", own.join(", "))
        }
    }
}

/// Compares random calls of the functions of JSON, alone and of many rows.
///
/// # Errors
///
/// When the database cannot be made.
pub fn called(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut rng = Rng::new(seed);
    let table = Table::new(directory, &["CREATE TABLE t(a)".to_owned()])?;
    let mut summary = Summary::default();
    for _ in 0..600 {
        let query = if rng.percent(85) {
            let call = function(&mut rng, 2);
            // An edit leaves headers in SQLite's JSONB that are larger than they need be.
            let edits = ["set(", "insert(", "replace(", "remove(", "patch("];
            if call.starts_with("jsonb") && edits.iter().any(|edit| call.contains(edit)) {
                format!("SELECT json({call})")
            } else {
                format!("SELECT {call}")
            }
        } else {
            let rows: Vec<_> = (0..rng.index(4))
                .map(|_| format!("SELECT {} AS k", rng.below(3)))
                .collect();
            let from = if rows.is_empty() {
                "(SELECT 1 AS k) WHERE k = 2".to_owned()
            } else {
                format!("({})", rows.join(" UNION ALL "))
            };
            let binary = if rng.percent(20) { "b" } else { "" };
            // Each row has another value.
            let own = format!(
                "CASE k WHEN 0 THEN {} WHEN 1 THEN {} ELSE {} END",
                value(&mut rng, 1),
                value(&mut rng, 1),
                value(&mut rng, 1)
            );
            let order = one(&mut rng, &["", "", " ORDER BY k DESC"]);
            let distinct = one(&mut rng, &["", "", "DISTINCT "]);
            if rng.percent(60) {
                let distinct = if order.is_empty() { distinct } else { "" };
                format!("SELECT json{binary}_group_array({distinct}{own}{order}) FROM {from}")
            } else {
                let label = one(&mut rng, &["k", "nullif(k, 1)", "'n' || k"]);
                format!("SELECT json{binary}_group_object({label}, {own}{order}) FROM {from}")
            }
        };
        if let Err(what) = table.compare((&query, Defined::Order), &mut summary) {
            // SQLite sees that a path is wrong only as far as it follows it.
            if what.starts_with("we say: bad JSON path") {
                summary.contradicted += 1;
                continue;
            }
            summary.findings.push((query, what));
        }
    }
    Ok(summary)
}
