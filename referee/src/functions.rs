//! Random calls of functions, with arguments that mean something to them.

use otf_sqldb_sim::Rng;

/// Functions of any values, with the fewest and the most arguments worth trying. Not
/// `asinh`, `acosh` and `atanh`, whose last digits are the C library's own.
const PLAIN: &[(&str, u64, u64)] = &[
    ("abs", 1, 1),
    ("acos", 1, 1),
    ("asin", 1, 1),
    ("atan", 1, 1),
    ("atan2", 2, 2),
    ("ceil", 1, 1),
    ("ceiling", 1, 1),
    ("char", 0, 4),
    ("concat", 1, 4),
    ("concat_ws", 2, 5),
    ("cos", 1, 1),
    ("cosh", 1, 1),
    ("degrees", 1, 1),
    ("exp", 1, 1),
    ("floor", 1, 1),
    ("hex", 1, 1),
    ("instr", 2, 2),
    ("length", 1, 1),
    ("ln", 1, 1),
    ("log", 1, 2),
    ("log10", 1, 1),
    ("log2", 1, 1),
    ("lower", 1, 1),
    ("ltrim", 1, 2),
    ("max", 2, 4),
    ("min", 2, 4),
    ("mod", 2, 2),
    ("octet_length", 1, 1),
    ("pow", 2, 2),
    ("power", 2, 2),
    ("quote", 1, 1),
    ("radians", 1, 1),
    ("replace", 3, 3),
    ("round", 1, 2),
    ("rtrim", 1, 2),
    ("sign", 1, 1),
    ("sin", 1, 1),
    ("sinh", 1, 1),
    ("sqrt", 1, 1),
    ("substr", 2, 3),
    ("substring", 2, 3),
    ("tan", 1, 1),
    ("tanh", 1, 1),
    ("trim", 1, 2),
    ("trunc", 1, 1),
    ("typeof", 1, 1),
    ("unhex", 1, 2),
    ("unicode", 1, 1),
    ("unistr", 1, 1),
    ("unistr_quote", 1, 1),
    ("upper", 1, 1),
];

/// Texts that the functions of texts take apart.
const TEXTS: &[&str] = &[
    "''",
    "' '",
    "'  ab  '",
    "'aaa'",
    "'abcabcabc'",
    "'xyx'",
    "'é'",
    "'aéb日本😀c'",
    "'日本'",
    "'61C3a9'",
    "'61 62-63'",
    "'6'",
    "'6g'",
    "' -'",
    "'it''s'",
    "'\\0041\\u00e9\\+01F600\\\\'",
    "'\\00'",
    "'\\x'",
    "'\\U0001F600'",
    "'\\uD800'",
    "'a\tb\nc'",
    "x'c3a9c3'",
    "x'8080'",
    "x'616261'",
    "CAST(x'c3a980ff61' AS TEXT)",
    "CAST(x'8061f0' AS TEXT)",
    "CAST(x'61620063' AS TEXT)",
    "CAST(x'00' AS TEXT)",
    "'12.50'",
    "'-7'",
    "' 3 '",
    "'1e2'",
];

const NUMBERS: &[&str] = &[
    "0",
    "1",
    "-1",
    "2",
    "3",
    "-2",
    "-3",
    "5",
    "10",
    "100",
    "0.0",
    "-0.0",
    "0.5",
    "-0.5",
    "1.5",
    "2.5",
    "-2.5",
    "0.05",
    "1.005",
    "2.675",
    "1e15",
    "123456789.987654321",
    "4503599627370497.5",
    "0.1",
    "1e-5",
    "1e100",
    "9e999",
    "-9e999",
    "65",
    "233",
    "55296",
    "128512",
    "1114112",
    "9223372036854775807",
    "-9223372036854775807",
    "-9223372036854775808",
    "4294967298",
    "NULL",
];

fn one<'a>(rng: &mut Rng, of: &[&'a str]) -> &'a str {
    of[rng.index(of.len())]
}

/// A call of some function. `other` writes arguments that may be anything.
pub fn call(rng: &mut Rng, other: &mut dyn FnMut(&mut Rng) -> String) -> String {
    match rng.below(10) {
        0..=2 => time(rng),
        3 | 4 => format(rng, other),
        _ => {
            let (name, least, most) = PLAIN[rng.index(PLAIN.len())];
            let count = least + rng.below(most - least + 1);
            let arguments: Vec<_> = (0..count)
                .map(|_| {
                    let value = match rng.below(5) {
                        _ if name == "unhex" && rng.percent(60) => {
                            one(rng, &["'61C3a9'", "'0aFF'", "'61 62-63'", "' -'"]).to_owned()
                        }
                        0 | 1 => one(rng, TEXTS).to_owned(),
                        2 | 3 => one(rng, NUMBERS).to_owned(),
                        _ => other(rng),
                    };
                    let collation = one(rng, &["", "", "", "", "", "", " COLLATE nocase"]);
                    value + collation
                })
                .collect();
            format!("{name}({})", arguments.join(", "))
        }
    }
}

fn number(rng: &mut Rng) -> String {
    match rng.below(4) {
        0 => one(rng, NUMBERS).to_owned(),
        1 => rng.bits().cast_signed().to_string(),
        2 => format!("{:?}", f64::from_bits(rng.bits()))
            .replace("inf", "9e999")
            .replace("NaN", "NULL"),
        _ => {
            let digits = rng.bits() >> rng.below(60);
            let sign = one(rng, &["", "-"]);
            let power = i64::try_from(rng.below(40)).unwrap() - 25;
            format!("{sign}{digits}e{power}")
        }
    }
}

/// `format()` with a random format, and mostly arguments that suit it.
fn format(rng: &mut Rng, other: &mut dyn FnMut(&mut Rng) -> String) -> String {
    let mut format = String::new();
    let mut arguments = Vec::new();
    for _ in 0..=rng.below(3) {
        format += one(rng, &["", "", "a", " ", "é", "%%"]);
        format.push('%');
        for _ in 0..rng.below(4) {
            format += one(rng, &["-", "+", " ", "#", "!", "0", ","]);
        }
        let count = |rng: &mut Rng, arguments: &mut Vec<String>| match rng.below(8) {
            0 => {
                let count = rng.below(30);
                arguments.push(format!("{}{count}", one(rng, &["", "-"])));
                "*".to_owned()
            }
            1 => (rng.below(400)).to_string(),
            _ => rng.below(25).to_string(),
        };
        if rng.percent(40) {
            format += &count(rng, &mut arguments);
        }
        if rng.percent(40) {
            format.push('.');
            if rng.percent(90) {
                format += &count(rng, &mut arguments);
            }
        }
        format += one(rng, &["", "", "", "", "l", "ll", "h", "-"]);
        let letter = one(
            rng,
            &[
                "d", "d", "i", "u", "x", "X", "o", "c", "s", "s", "z", "q", "Q", "w", "j", "J",
                "e", "E", "f", "f", "f", "g", "g", "G", "n", "p", "r", "S", "T", "a", "%",
            ],
        );
        format += letter;
        if rng.percent(4) {
            continue;
        }
        arguments.push(match letter {
            _ if rng.percent(10) => other(rng),
            "%" | "n" => continue,
            "c" | "s" | "z" | "q" | "Q" | "w" | "j" | "J" if rng.percent(80) => {
                one(rng, TEXTS).to_owned()
            }
            _ => number(rng),
        });
    }
    format += one(rng, &["", "", ".", "%"]);
    let name = one(rng, &["format", "printf"]);
    let mut all = vec![format!("'{format}'")];
    all.append(&mut arguments);
    format!("{name}({})", all.join(", "))
}

fn clock(rng: &mut Rng) -> String {
    let hour = rng.below(25);
    let mut text = format!("{hour:02}:{:02}", rng.below(60) * u64::from(hour < 24));
    if rng.percent(70) {
        text += &format!(":{:02}", rng.below(61) * u64::from(hour < 24));
        if rng.percent(40) {
            let digits = rng.bits() >> rng.below(60);
            text += &format!(".{digits}");
        }
    }
    text
}

fn date(rng: &mut Rng) -> String {
    let year = match rng.below(6) {
        0 => rng.below(10_000),
        1 => one(rng, &["0", "4713", "9999", "1582", "1900", "2000"])
            .parse()
            .unwrap(),
        _ => 1960 + rng.below(90),
    };
    let month = rng.below(13).max(u64::from(rng.percent(97)));
    let day = match rng.below(3) {
        0 => 28 + rng.below(5),
        _ => 1 + rng.below(28),
    };
    let sign = if rng.percent(6) { "-" } else { "" };
    format!("{sign}{year:04}-{month:02}-{day:02}")
}

/// A time as an argument.
fn moment(rng: &mut Rng) -> String {
    let zones = [
        "", "", "", "", "Z", " z", "+05:30", "-08:00", " +14:00", "+00:00", "+15:00", " x", "  ",
    ];
    match rng.below(10) {
        0..=2 => format!("'{}'", date(rng)),
        3..=5 => {
            let between = one(rng, &[" ", " ", "T", "  ", "Tx"]);
            let (date, clock) = (date(rng), clock(rng));
            format!("'{date}{between}{clock}{}'", one(rng, &zones))
        }
        6 => format!("'{}{}'", clock(rng), one(rng, &zones)),
        7 => {
            let days = rng.below(5_400_000);
            format!("{days}.{}", rng.below(100_000))
        }
        8 => {
            let number = rng.bits() >> (20 + rng.below(40));
            let sign = one(rng, &["", "", "-"]);
            let quote = one(rng, &["", "", "'"]);
            format!("{quote}{sign}{number}{quote}")
        }
        _ => one(rng, NUMBERS).to_owned(),
    }
}

fn modifier(rng: &mut Rng) -> String {
    let sign = one(rng, &["+", "-", "+", "-", ""]);
    let text = match rng.below(12) {
        0..=3 => {
            let count = match rng.below(4) {
                0 => format!("{}.{}", rng.below(100), rng.below(1000)),
                1 => (rng.bits() >> (20 + rng.below(44))).to_string(),
                _ => rng.below(40).to_string(),
            };
            let unit = one(
                rng,
                &[
                    "days", "day", "hours", "minutes", "seconds", "second", "months", "month",
                    "years", "year", "YEARS", "weeks", "s", " months ",
                ],
            );
            format!("{sign}{count} {unit}")
        }
        4 => format!("{sign}{}", clock(rng)),
        5 => {
            let (years, months, days) = (rng.below(30), rng.below(13), rng.below(32));
            let time = match rng.below(3) {
                0 => format!(" {}", clock(rng)),
                _ => String::new(),
            };
            format!("{sign}{years:04}-{months:02}-{days:02}{time}")
        }
        6 => format!(
            "weekday {}",
            one(
                rng,
                &[
                    "0", "1", "2", "3", "4", "5", "6", "7", "1.5", "-1", " 2", "x"
                ]
            )
        ),
        7 => one(
            rng,
            &[
                "start of month",
                "start of year",
                "start of day",
                "end of month",
                "end of year",
                "end of day",
                "START OF MONTH",
                "start of week",
                "start of",
            ],
        )
        .to_owned(),
        8 => one(rng, &["unixepoch", "auto", "julianday", "Auto"]).to_owned(),
        9 => one(rng, &["ceiling", "floor"]).to_owned(),
        10 => one(rng, &["localtime", "utc", "localtime"]).to_owned(),
        _ => one(rng, &["subsec", "subsecond", "", "x", "+", "1"]).to_owned(),
    };
    format!("'{text}'")
}

fn time(rng: &mut Rng) -> String {
    let name = one(
        rng,
        &[
            "date",
            "time",
            "datetime",
            "datetime",
            "julianday",
            "unixepoch",
            "strftime",
            "strftime",
            "timediff",
        ],
    );
    if name == "timediff" {
        return format!("timediff({}, {})", moment(rng), moment(rng));
    }
    let mut arguments = Vec::new();
    if name == "strftime" {
        let mut format = String::new();
        for _ in 0..=rng.below(5) {
            format += one(rng, &["", "", " ", "é", "-"]);
            format.push('%');
            format.push(match rng.below(40) {
                0 => 'x',
                1 => '%',
                _ => {
                    let letters = "deFfGgHIjJklmMpPRsSTuUVwWY";
                    let place = rng.index(letters.len());
                    letters.chars().nth(place).unwrap()
                }
            });
        }
        arguments.push(format!("'{format}'"));
    }
    arguments.push(moment(rng));
    // A number is mostly one of days, so say often what it is.
    if arguments.last().is_some_and(|last| !last.starts_with('\'')) && rng.percent(40) {
        arguments.push(one(rng, &["'unixepoch'", "'auto'"]).to_owned());
    }
    for _ in 0..rng.below(4) {
        arguments.push(modifier(rng));
    }
    format!("{name}({})", arguments.join(", "))
}
