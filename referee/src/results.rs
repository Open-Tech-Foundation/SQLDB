//! The results of queries, beside SQLite's: random tables with awkward values, and
//! random queries of one of them, or of several.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use otf_sqldb_engine::{
    AllowAll, ErrorKind, Host, OwnedValue, Planner, QueryLimits, RunLimits, Schema, Session,
    compile_with, resolve,
};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{MemoryStorage, Reader};
use otf_sqldb_syntax::{Options, parse};
use rusqlite::config::DbConfig;
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, ffi};

use crate::functions;
use crate::joined::Joined;
use crate::schema;

/// Values that conversions and comparisons treat in ways of their own.
const VALUES: &[&str] = &[
    "NULL",
    "0",
    "1",
    "-1",
    "2",
    "3",
    "10",
    "255",
    "4294967296",
    "9007199254740993",
    "9223372036854775807",
    "-9223372036854775808",
    "-9223372036854775807",
    "9223372036854775808",
    "0.0",
    "-0.0",
    "1.0",
    "0.1",
    "0.5",
    "-1.5",
    "2.5",
    "1e3",
    "1e15",
    "1e16",
    "1e17",
    "1e18",
    "1e19",
    "1e20",
    "1e-4",
    "1e-5",
    "123456789.125",
    "9007199254740993.0",
    "9.223372036854775e18",
    "-9223372036854775808.0",
    "0.30000000000000004",
    "1e308",
    "9e999",
    "-9e999",
    "5e-324",
    "49.47",
    "3.0e-5",
    "''",
    "' '",
    "'0'",
    "'1'",
    "'-1'",
    "'+1'",
    "' 1 '",
    "'1x'",
    "'01'",
    "'1.0'",
    "'1.5'",
    "'1e1'",
    "'1e'",
    "'.5'",
    "'5.'",
    "'.'",
    "'-'",
    "'0x10'",
    "'inf'",
    "'-Inf'",
    "'nan'",
    "'1e400'",
    "'9223372036854775807'",
    "'9223372036854775808'",
    "'-9223372036854775808'",
    "'-9223372036854775809'",
    "'99999999999999999999999'",
    "'12345678901234567890.5'",
    "'0.1234567890123456789012'",
    "'a'",
    "'A'",
    "'abc'",
    "'ABC'",
    "'abc '",
    "'a%c'",
    "'a_c'",
    "'é'",
    "'É'",
    "'100%'",
    "'[a]'",
    "'a\nb'",
    "x''",
    "x'00'",
    "x'31'",
    "x'61'",
    "x'616263'",
    "x'ff'",
    "x'c3a9'",
    "x'c3'",
    "x'312e35'",
    "CAST(x'ff61' AS TEXT)",
    "CAST(x'3100' AS TEXT)",
    "CAST(x'610062' AS TEXT)",
    "CAST(x'c361' AS TEXT)",
];

const TYPES: &[&str] = &[
    "",
    "INTEGER",
    "INT",
    "TEXT",
    "REAL",
    "NUMERIC",
    "BLOB",
    "VARCHAR(5)",
    "DOUBLE",
    "DECIMAL(5,2)",
    "TEXT COLLATE nocase",
    "TEXT COLLATE rtrim",
    "COLLATE nocase",
];

/// What SQL says about the result of a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Defined {
    /// All of it.
    Order,
    /// Which rows there are, in any order.
    Rows,
    /// As that, but of equal values it can show any, such as `a` for `A`.
    Values,
}

struct Writer {
    rng: Rng,
    /// The columns that a query can name.
    columns: Vec<String>,
    /// The indexes that `INDEXED BY` can name.
    indexes: Vec<String>,
    /// Expressions that an index has.
    indexed: Vec<String>,
    /// Conditions of indexes that have only some rows.
    filters: Vec<String>,
    /// A few values that it uses more than others, so that conditions meet rows.
    common: Vec<String>,
    /// An order in which no two rows are equal.
    unique: String,
}

impl Writer {
    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.rng.index(of.len())]
    }

    fn value(&mut self) -> String {
        if !self.common.is_empty() && self.rng.percent(70) {
            return self.common[self.rng.index(self.common.len())].clone();
        }
        match self.rng.below(12) {
            0 => format!("{:?}", f64::from_bits(self.rng.bits()))
                .replace("inf", "9e999")
                .replace("NaN", "NULL"),
            1 => {
                let digits = self.rng.bits();
                let point = self.rng.below(12);
                format!(
                    "{}.{point}{}",
                    digits >> self.rng.below(60),
                    self.rng.below(1000)
                )
            }
            2 => self.rng.bits().cast_signed().to_string(),
            _ => self.one(VALUES).to_owned(),
        }
    }

    fn column(&mut self) -> String {
        self.columns[self.rng.index(self.columns.len())].clone()
    }

    fn list(&mut self, most: u64, depth: usize) -> String {
        let count = 1 + self.rng.below(most);
        let items: Vec<_> = (0..count).map(|_| self.expression(depth)).collect();
        items.join(", ")
    }

    fn expression(&mut self, depth: usize) -> String {
        if depth == 0 || self.rng.percent(15) {
            return match self.rng.below(10) {
                0..=5 if !self.columns.is_empty() => self.column(),
                6 => format!("?{}", 1 + self.rng.below(5)),
                _ => self.value(),
            };
        }
        let depth = depth - 1;
        let one = self.expression(depth);
        match self.rng.below(30) {
            0..=4 => {
                let operator =
                    self.one(&["+", "-", "*", "/", "%", "&", "|", "<<", ">>", "||", "||"]);
                format!("({one} {operator} {})", self.expression(depth))
            }
            5..=9 => {
                let operator = self.one(&[
                    "=",
                    "<>",
                    "<",
                    "<=",
                    ">",
                    ">=",
                    "IS",
                    "IS NOT",
                    "IS NOT DISTINCT FROM",
                ]);
                format!("({one} {operator} {})", self.expression(depth))
            }
            10 | 11 => {
                let operator = self.one(&["AND", "OR"]);
                format!("({one} {operator} {})", self.expression(depth))
            }
            12 => format!("({} {one})", self.one(&["NOT", "-", "~", "+", "- -"])),
            13 => format!("({one} {})", self.one(&["ISNULL", "NOT NULL", "IS NULL"])),
            14 => {
                let test = self.one(&["IS TRUE", "IS FALSE", "IS NOT TRUE", "IS NOT FALSE"]);
                format!("({one} {test})")
            }
            15 | 16 => {
                let kind = self.one(&["TEXT", "INTEGER", "REAL", "NUMERIC", "BLOB", "INT"]);
                format!("CAST({one} AS {kind})")
            }
            17 => format!(
                "({one} COLLATE {})",
                self.one(&["nocase", "rtrim", "binary"])
            ),
            18 | 19 => {
                let not = self.one(&["", "NOT "]);
                let (low, high) = (self.expression(depth), self.expression(depth));
                format!("({one} {not}BETWEEN {low} AND {high})")
            }
            20 | 21 => {
                let not = self.one(&["", "NOT "]);
                let list = if self.rng.percent(5) {
                    String::new()
                } else {
                    self.list(5, depth)
                };
                format!("({one} {not}IN ({list}))")
            }
            22 | 23 => {
                let base = if self.rng.percent(50) { &one } else { "" };
                let mut text = format!("CASE {base}");
                for _ in 0..=self.rng.below(3) {
                    let (when, then) = (self.expression(depth), self.expression(depth));
                    text += &format!(" WHEN {when} THEN {then}");
                }
                if self.rng.percent(60) {
                    text += &format!(" ELSE {}", self.expression(depth));
                }
                text + " END"
            }
            24 => {
                let name = self.one(&["coalesce", "ifnull", "nullif", "iif", "typeof", "likely"]);
                let count = match name {
                    "typeof" | "likely" => 1,
                    "iif" => 2 + self.rng.below(4),
                    "coalesce" => 2 + self.rng.below(3),
                    _ => 2,
                };
                let rest: Vec<_> = (1..count).map(|_| self.expression(depth)).collect();
                let rest = rest
                    .iter()
                    .map(|value| format!(", {value}"))
                    .collect::<String>();
                format!("{name}({one}{rest})")
            }
            25 | 26 => {
                let not = self.one(&["", "NOT "]);
                let pattern = match self.rng.below(4) {
                    0 => self.expression(depth),
                    _ => self.pattern("%_%\\"),
                };
                let escape = match self.rng.below(4) {
                    0 => self.one(&[" ESCAPE '\\'", " ESCAPE '%'", " ESCAPE 'a'", " ESCAPE NULL"]),
                    _ => "",
                };
                format!("({one} {not}LIKE {pattern}{escape})")
            }
            27 | 28 => {
                let mut rng = self.rng.clone();
                let call = functions::call(&mut rng, &mut |rng| {
                    self.rng.clone_from(rng);
                    let value = self.expression(depth.min(1));
                    rng.clone_from(&self.rng);
                    value
                });
                self.rng = rng;
                call
            }
            _ => format!("({one} GLOB {})", self.pattern("*?*[]^-")),
        }
    }

    fn pattern(&mut self, wildcards: &str) -> String {
        let letters: Vec<char> = "abcABC1.é ".chars().chain(wildcards.chars()).collect();
        let count = self.rng.below(7);
        let text: String = (0..count)
            .map(|_| letters[self.rng.index(letters.len())])
            .collect();
        format!("'{text}'")
    }

    /// Statements that make a table `t` and its rows.
    fn table(&mut self) -> Vec<String> {
        let kind = self.rng.below(8);
        let (keyed, strict) = (kind == 0, kind == 1);
        let mut own = Vec::new();
        let mut names = Vec::new();
        for name in ["a", "b", "c", "d", "e"].iter().take(2 + self.rng.index(4)) {
            let kind = if strict {
                self.one(&["ANY", "TEXT", "INT", "REAL", "BLOB"])
            } else {
                self.one(TYPES)
            };
            own.push(format!("{name} {kind}"));
            names.push((*name).to_owned());
        }
        let given = names.join(", ");
        self.columns.clone_from(&names);
        for name in ["g", "h"] {
            if self.rng.percent(35) {
                let kind = if strict { "ANY" } else { self.one(TYPES) };
                let stored = self.one(&["", "", "STORED"]);
                let value = self.expression(2).replace('?', "1");
                own.push(format!("{name} {kind} AS ({value}) {stored}"));
                self.columns.push(name.to_owned());
            }
        }
        if keyed {
            own.push(match self.rng.below(3) {
                0 => "PRIMARY KEY (b, a)".to_owned(),
                1 => "PRIMARY KEY (b DESC, b)".to_owned(),
                _ => "PRIMARY KEY (a COLLATE nocase, b)".to_owned(),
            });
        } else if self.rng.percent(40) {
            own.insert(
                self.rng.index(own.len()),
                "id INTEGER PRIMARY KEY".to_owned(),
            );
            self.columns.push("id".to_owned());
        }
        let options = match (keyed, strict) {
            (true, _) => " WITHOUT ROWID",
            (_, true) => " STRICT",
            _ => "",
        };
        let mut made = vec![format!("CREATE TABLE t({}){options}", own.join(", "))];
        let rows = |writer: &mut Self, made: &mut Vec<String>| {
            for _ in 0..3 + writer.rng.below(12) {
                let values: Vec<_> = names.iter().map(|_| writer.value()).collect();
                let values = values.join(", ");
                made.push(format!(
                    "INSERT OR IGNORE INTO t({given}) VALUES ({values})"
                ));
            }
        };
        rows(self, &mut made);
        if self.rng.percent(40) {
            // The rows so far do not have it.
            let kind = if strict { "ANY" } else { self.one(TYPES) };
            let value = self.one(VALUES);
            made.push(format!("ALTER TABLE t ADD COLUMN z {kind} DEFAULT {value}"));
            self.columns.push("z".to_owned());
            rows(self, &mut made);
        }
        for number in 0..self.rng.below(4) {
            made.push(self.index(number, strict));
        }
        self.unique = if keyed {
            "a COLLATE binary, b COLLATE binary".to_owned()
        } else {
            self.columns.push("rowid".to_owned());
            "rowid".to_owned()
        };
        made
    }

    fn index(&mut self, number: u64, strict: bool) -> String {
        let mut parts = Vec::new();
        for _ in 0..=self.rng.below(3) {
            let part = if self.rng.percent(15) {
                let part = self.expression(1).replace('?', "1");
                self.indexed.push(part.clone());
                part
            } else {
                self.column()
            };
            let order = match self.rng.below(8) {
                0 | 1 => " DESC",
                2 => " COLLATE nocase",
                3 if !strict => " COLLATE rtrim DESC",
                _ => "",
            };
            parts.push(part + order);
        }
        // Mostly fails, and then there is none.
        let unique = if self.rng.percent(15) { "UNIQUE " } else { "" };
        let filter = if self.rng.percent(20) {
            let filter = match self.rng.below(6) {
                0 => self.expression(1),
                1 => format!("{} IS NOT NULL", self.column()),
                2 => format!("{} OR {}", self.condition(), self.condition()),
                _ => self.conditions(),
            };
            let filter = filter.replace('?', "1");
            self.filters.push(filter.clone());
            format!(" WHERE {filter}")
        } else {
            self.indexes.push(format!("i{number}"));
            String::new()
        };
        let parts = parts.join(", ");
        format!("CREATE {unique}INDEX i{number} ON t({parts}){filter}")
    }

    /// Conditions that an index may answer.
    fn conditions(&mut self) -> String {
        let count = 1 + self.rng.below(3);
        let mut all: Vec<_> = (0..count).map(|_| self.condition()).collect();
        if !self.filters.is_empty() && self.rng.percent(25) {
            let filter = self.rng.index(self.filters.len());
            all.push(format!("({})", self.filters[filter]));
        }
        if self.rng.percent(20) {
            let (one, two) = (self.condition(), self.condition());
            let more = match self.rng.below(3) {
                0 => format!(" OR {} AND {}", self.condition(), self.condition()),
                1 => format!(" OR {}", self.condition()),
                _ => String::new(),
            };
            all.push(format!("({one} OR {two}{more})"));
        }
        all.join(" AND ")
    }

    fn condition(&mut self) -> String {
        let mut column = self.column();
        if !self.indexed.is_empty() && self.rng.percent(15) {
            let expr = self.rng.index(self.indexed.len());
            column = format!("({})", self.indexed[expr]);
        }
        if self.rng.percent(12) {
            column += self.one(&[" COLLATE nocase", " COLLATE rtrim", " COLLATE binary"]);
        }
        let value = |writer: &mut Self| match writer.rng.below(8) {
            0 => writer.expression(1),
            1 => format!("?{}", 1 + writer.rng.below(5)),
            2 => {
                let kind = writer.one(&["TEXT", "INTEGER", "REAL", "BLOB"]);
                format!("CAST({} AS {kind})", writer.value())
            }
            _ => writer.value(),
        };
        let one = value(self);
        match self.rng.below(12) {
            0..=3 => format!("{column} = {one}"),
            4 | 5 => {
                let operator = self.one(&["<", "<=", ">", ">="]);
                format!("{column} {operator} {one}")
            }
            6 => {
                let operator = self.one(&["=", "<", "<=", ">", ">=", "IS"]);
                format!("{one} {operator} {column}")
            }
            7 => format!("{column} BETWEEN {one} AND {}", value(self)),
            8 | 9 => {
                let mut list = vec![one];
                for _ in 0..self.rng.below(5) {
                    list.push(value(self));
                }
                format!("{column} IN ({})", list.join(", "))
            }
            10 => format!("{column} IS {one}"),
            _ => format!("{column} IS NULL"),
        }
    }

    fn query(&mut self) -> (String, Defined) {
        match self.rng.below(100) {
            0..=24 => (self.ordered(), Defined::Order),
            25..=34 => (self.distinct(), Defined::Values),
            35..=59 => (self.grouped(), Defined::Values),
            60..=72 => (self.windowed(), Defined::Values),
            _ => (self.plain(), Defined::Rows),
        }
    }

    fn filter(&mut self) -> String {
        match self.rng.below(10) {
            0..=4 => String::new(),
            5..=7 => format!(" WHERE {}", self.conditions()),
            _ => format!(" WHERE {}", self.expression(2)),
        }
    }

    fn term(&mut self, width: u64) -> String {
        let mut term = match self.rng.below(8) {
            0 => (1 + self.rng.below(width)).to_string(),
            1 => self.expression(2),
            _ => self.column(),
        };
        if self.rng.percent(15) {
            term += self.one(&[" COLLATE nocase", " COLLATE rtrim", " COLLATE binary"]);
        }
        let ways = [
            "",
            "",
            "",
            " DESC",
            " DESC",
            " ASC",
            " NULLS LAST",
            " DESC NULLS FIRST",
        ];
        term + self.one(&ways)
    }

    fn ordered(&mut self) -> String {
        let width = 1 + self.rng.below(3);
        let columns: Vec<_> = (0..width)
            .map(|_| match self.rng.below(3) {
                0 => self.expression(2),
                _ => self.column(),
            })
            .collect();
        let filter = self.filter();
        let mut terms: Vec<_> = (0..self.rng.below(3)).map(|_| self.term(width)).collect();
        let way = self.one(&["", " DESC"]);
        terms.push(self.unique.replace(',', &format!("{way},")) + way);
        let mut query = format!(
            "SELECT {} FROM t{filter} ORDER BY {}",
            columns.join(", "),
            terms.join(", ")
        );
        if self.rng.percent(40) {
            query += &format!(" LIMIT {}", self.limit());
            if self.rng.percent(40) {
                query += &format!(" OFFSET {}", self.limit());
            }
        }
        query
    }

    fn distinct(&mut self) -> String {
        let width = 1 + self.rng.below(2);
        let columns: Vec<_> = (0..width).map(|_| self.column()).collect();
        let filter = self.filter();
        let order = self.one(&["", " ORDER BY 1", " ORDER BY 1 DESC"]);
        format!(
            "SELECT DISTINCT {} FROM t{filter}{order}",
            columns.join(", ")
        )
    }

    fn aggregate(&mut self, in_order: bool) -> String {
        let value = match self.rng.below(4) {
            0 => self.expression(1),
            _ => self.column(),
        };
        // The others give another result for the rows in another order.
        let names: &[&str] = if in_order {
            &["count", "min", "max", "sum", "total", "avg", "group_concat"]
        } else {
            &["count", "min", "max"]
        };
        let name = self.one(names);
        let mut call = if name == "count" && self.rng.percent(40) {
            "count(*)".to_owned()
        } else if name == "group_concat" && self.rng.percent(50) {
            let between = self.one(&["'-'", "''", "NULL", "a"]);
            let order = match self.rng.below(2) {
                0 => format!(" ORDER BY {}, {}", self.term(0), self.unique),
                _ => String::new(),
            };
            format!("group_concat({value}, {between}{order})")
        } else {
            let distinct = self.one(&["", "", "DISTINCT "]);
            format!("{name}({distinct}{value})")
        };
        if self.rng.percent(15) {
            call += &format!(" FILTER (WHERE {})", self.expression(1));
        }
        call
    }

    fn grouped(&mut self) -> String {
        let in_order = self.rng.percent(75);
        let keys: Vec<_> = (0..self.rng.below(3))
            .map(|_| match self.rng.below(5) {
                0 => self.expression(1),
                1 => self.column() + self.one(&[" COLLATE nocase", " COLLATE rtrim"]),
                _ => self.column(),
            })
            .collect();
        let mut columns = keys.clone();
        for _ in 0..=self.rng.below(3) {
            let call = self.aggregate(in_order);
            // The least of `0` and `0.0` can be either, and as a text they differ.
            columns.push(match self.rng.below(5) {
                0 if in_order => format!("{call} || '.'"),
                _ => call,
            });
        }
        // Of the row that has the least or the greatest value. With `DISTINCT` SQLite can
        // take another, and which of several calls decides is not clear if there are more
        // than two or one leaves the row out.
        let calls = columns.concat();
        let deciding = calls.matches("min(").count() + calls.matches("max(").count();
        let bare = in_order && !calls.contains("DISTINCT") && deciding < 3;
        let bare = bare && (deciding < 2 || !calls.contains("FILTER"));
        // A table that is its own index is read from either end, so of equal values each
        // can come first.
        let numbered = self.columns.iter().any(|name| name == "rowid");
        let bare = bare && numbered && self.rng.percent(30);
        if bare {
            columns.push(self.column());
        }
        let from = if in_order { "t NOT INDEXED" } else { "t" };
        let mut query = format!("SELECT {} FROM {from}", columns.join(", "));
        // Rows by number would come in another order.
        query += &match self.filter() {
            filter if in_order && (filter.contains("id")) => String::new(),
            filter => filter,
        };
        if !keys.is_empty() {
            // Not what may be the number of a column.
            let keys: Vec<_> = keys.iter().map(|key| format!("({key})")).collect();
            query += &format!(" GROUP BY {}", keys.join(", "));
        }
        if !bare && self.rng.percent(20) {
            query += &format!(" HAVING {} > {}", self.aggregate(in_order), self.value());
        }
        query
    }

    /// A call of a function over a window. Rows that are equal in its order come in that
    /// of the table, in both.
    fn over(&mut self, named: bool) -> String {
        let value = match self.rng.below(4) {
            0 => self.expression(1),
            _ => self.column(),
        };
        let mut call = match self.rng.below(16) {
            0 => "row_number()".to_owned(),
            1 => "rank()".to_owned(),
            2 => "dense_rank()".to_owned(),
            3 => "percent_rank()".to_owned(),
            4 => "cume_dist()".to_owned(),
            5 => format!("ntile({})", self.one(&["1", "2", "3", "7", "'2'", "0"])),
            6 => format!("first_value({value})"),
            7 => format!("last_value({value})"),
            8 => {
                let place = self.one(&["1", "2", "3", "2.0", "0", "1.5", "NULL", "n"]);
                let place = place.replace('n', self.unique.split(',').next().unwrap_or("1"));
                format!("nth_value({value}, {place})")
            }
            9 | 10 => {
                let name = self.one(&["lag", "lead"]);
                let by = self.one(&[
                    "", ", 2", ", 0", ", -1", ", 1.0", ", 0.5", ", NULL", ", '1'",
                ]);
                let other = if !by.is_empty() && self.rng.percent(40) {
                    format!(", {}", self.column())
                } else {
                    String::new()
                };
                format!("{name}({value}{by}{other})")
            }
            _ => {
                let names = ["count", "min", "max", "sum", "total", "avg", "group_concat"];
                let mut call = match self.one(&names) {
                    "count" if self.rng.percent(40) => "count(*)".to_owned(),
                    "group_concat" if self.rng.percent(50) => {
                        let between = self.one(&["'-'", "''", "NULL"]);
                        format!("group_concat({value}, {between})")
                    }
                    name => format!("{name}({value})"),
                };
                if self.rng.percent(20) {
                    call += &format!(" FILTER (WHERE {})", self.expression(1));
                }
                call
            }
        };
        let place = self.rng.below(3);
        call += &match (named, place) {
            (true, 0) => " OVER w".to_owned(),
            (true, 1) => format!(" OVER (w{})", self.frame(1)),
            _ => format!(" OVER ({})", self.window()),
        };
        // SQLite then leaves out rows that are in the frame (docs/RESEARCH.md, 1.13).
        let ahead = call.split("ROWS BETWEEN ").nth(1);
        let ahead = ahead.and_then(|frame| frame.split(" AND ").next());
        if ahead.is_some_and(|start| start.ends_with("FOLLOWING"))
            && let (Some(from), Some(to)) = (call.find(" FILTER ("), call.find(" OVER "))
        {
            call.replace_range(from..to, "");
        }
        // SQLite looks at such a place only if something is left of the frame.
        if call.starts_with("nth_value") {
            for exclude in [" EXCLUDE CURRENT ROW", " EXCLUDE GROUP", " EXCLUDE TIES"] {
                call = call.replace(exclude, "");
            }
        }
        call
    }

    fn window(&mut self) -> String {
        let mut window = String::new();
        if self.rng.percent(50) {
            let terms: Vec<_> = (0..=self.rng.below(2))
                .map(|_| self.column() + self.one(&["", "", " COLLATE nocase"]))
                .collect();
            window += &format!("PARTITION BY {}", terms.join(", "));
        }
        let mut count = self.rng.below(3);
        if self.rng.percent(20) {
            count = 1;
        }
        let mut terms: Vec<_> = (0..count).map(|_| self.term(9)).collect();
        if self.rng.percent(30) {
            terms.push(self.unique.clone());
            count = 2;
        }
        if !terms.is_empty() {
            window += &format!(" ORDER BY {}", terms.join(", "));
        }
        window + &self.frame(count)
    }

    /// A frame, for a window with so many terms in its order.
    fn frame(&mut self, terms: u64) -> String {
        if self.rng.percent(35) {
            return String::new();
        }
        let unit = self.one(&["ROWS", "RANGE", "GROUPS"]);
        let far = unit != "RANGE" || terms == 1;
        let whole = ["0", "1", "2", "3", "'1'", "2.0", "9223372036854775807"];
        let real = ["0", "1", "0.5", "2", "10", "'1.5'", "1e3"];
        let mut edges = Vec::new();
        for start in [true, false] {
            let by = self.one(if unit == "RANGE" { &real } else { &whole });
            edges.push(match self.rng.below(if far { 5 } else { 2 }) {
                0 => "CURRENT ROW".to_owned(),
                1 if start => "UNBOUNDED PRECEDING".to_owned(),
                1 => "UNBOUNDED FOLLOWING".to_owned(),
                2 | 3 => format!("{by} PRECEDING"),
                _ => format!("{by} FOLLOWING"),
            });
        }
        let exclude = self.one(&[
            "",
            "",
            "",
            " EXCLUDE CURRENT ROW",
            " EXCLUDE GROUP",
            " EXCLUDE TIES",
        ]);
        format!(" {unit} BETWEEN {}{exclude}", edges.join(" AND "))
    }

    fn windowed(&mut self) -> String {
        let named = self.rng.percent(30);
        let mut columns: Vec<_> = (0..self.rng.below(3)).map(|_| self.column()).collect();
        // A table that is its own index can be read from either end, but not in here.
        let mut from = if self.columns.iter().any(|name| name == "rowid") {
            "t NOT INDEXED".to_owned()
        } else {
            "(SELECT * FROM t NOT INDEXED LIMIT -1 OFFSET 0) AS t".to_owned()
        };
        from += &match self.filter() {
            filter if filter.contains("id") => String::new(),
            filter => filter,
        };
        for _ in 0..=self.rng.below(3) {
            let call = self.over(named);
            columns.push(match self.rng.below(6) {
                // SQLite forgets the collation of a column here if there are more windows.
                0 => format!("({call}) IS iif(1, {}, 0)", self.column()),
                1 => format!("coalesce({call}, {})", self.expression(1)),
                _ => call,
            });
        }
        let distinct = self.one(&["", "", "", "", "DISTINCT "]);
        let mut query = format!("SELECT {distinct}{} FROM {from}", columns.join(", "));
        if self.rng.percent(20) {
            // Over the groups.
            let key = self.column();
            let name = self.one(&["count", "min", "max"]);
            let own = self.column();
            query = format!(
                "SELECT {key}, {name}({own}), sum(count(*)) OVER (ORDER BY {key}{}), \
                 rank() OVER (ORDER BY {name}({own})) FROM {from} GROUP BY ({key})",
                self.frame(1)
            );
        }
        if named {
            // Without a frame, so that others can be based on it.
            let key = self.column();
            query += &match self.rng.below(3) {
                0 => format!(" WINDOW w AS (PARTITION BY {key})"),
                1 => format!(" WINDOW w AS (ORDER BY {key})"),
                _ => format!(" WINDOW w AS (PARTITION BY {key} ORDER BY {})", self.unique),
            };
        }
        query
    }

    fn plain(&mut self) -> String {
        let columns = std::mem::take(&mut self.columns);
        let mut parts = Vec::new();
        let width = 1 + self.rng.below(4);
        for _ in 0..if self.rng.percent(8) { 2 } else { 1 } {
            let mut core = String::new();
            let shape = self.rng.below(12);
            if shape > 1 {
                self.columns.clone_from(&columns);
            }
            let row = |writer: &mut Self| {
                let row: Vec<_> = (0..width).map(|_| writer.expression(3)).collect();
                row.join(", ")
            };
            if shape == 0 {
                // As one `VALUES` in a compound SQLite can store them, and then it reads
                // `1` as `1.0` if another row there has a `CAST(… AS REAL)`.
                core += &format!("VALUES ({}) UNION ALL VALUES ({})", row(self), row(self));
            } else {
                core += &format!("SELECT {}", row(self));
                if shape > 1 {
                    core += match self.rng.below(12) {
                        0 => " FROM (t NOT INDEXED)".to_owned(),
                        1 if !self.indexes.is_empty() => {
                            let index = self.rng.index(self.indexes.len());
                            format!(" FROM t INDEXED BY {}", self.indexes[index])
                        }
                        2..=4 => " FROM t NOT INDEXED".to_owned(),
                        _ => " FROM t".to_owned(),
                    }
                    .as_str();
                }
                if shape > 1 && self.rng.percent(60) {
                    core += &format!(" WHERE {}", self.conditions());
                    if self.rng.percent(15) {
                        core += &format!(" AND {}", self.expression(2));
                    }
                } else if self.rng.percent(50) {
                    core += &format!(" WHERE {}", self.expression(3));
                }
            }
            self.columns.clear();
            parts.push(core);
        }
        let mut query = parts.join(" UNION ALL ");
        if self.rng.percent(20) {
            query += &format!(" LIMIT {}", self.limit());
            if self.rng.percent(50) {
                query += &format!(" OFFSET {}", self.limit());
            }
        }
        self.columns = columns;
        query
    }

    fn limit(&mut self) -> String {
        match self.rng.below(8) {
            // No column: SQLite takes `LIMIT a IN ()`, which means nothing.
            0 => self
                .one(&["2.0", "1 + 1", "?1", "?3", "NULL", "'x'", "1.5", "- -3"])
                .to_owned(),
            1 => "-1".to_owned(),
            2 => "'2'".to_owned(),
            _ => self.rng.below(9).to_string(),
        }
    }
}

/// The instructions that SQLite may run for a query, in thousands. With more, the query
/// is given up.
const MOST: u64 = 5_000;
/// How many times as many SQLDB may.
const TIMES: u64 = 10;

/// The longest value for both, in bytes.
const LONGEST: usize = 1_000_000;

/// What was compared.
#[derive(Debug, Default)]
pub struct Summary {
    /// Queries asked.
    pub queries: u64,
    /// Those that both answered.
    pub answered: u64,
    /// The rows of their results.
    pub rows: u64,
    /// Those for which we looked rows up, by number or in an index.
    pub searched: u64,
    /// Those that SQLDB does not support yet.
    pub unsupported: u64,
    /// Those that take SQLite too long.
    pub given_up: u64,
    /// Those that take only SQLDB too long.
    pub slow: u64,
    /// Those that SQLite answers in our way only without its index.
    pub contradicted: u64,
    /// The table with the query, and what differs.
    pub findings: Vec<(String, String)>,
}

/// A row, each value written out with its type.
type Row = Vec<String>;

fn text(bytes: &[u8]) -> String {
    bytes.escape_ascii().to_string()
}

pub(crate) fn ours(value: &OwnedValue) -> String {
    match value {
        OwnedValue::Null => "NULL".to_owned(),
        OwnedValue::Integer(value) => value.to_string(),
        OwnedValue::Real(value) => format!("{value:?} real"),
        OwnedValue::Text(bytes) => format!("'{}'", text(bytes)),
        OwnedValue::Blob(bytes) => format!("x'{}'", text(bytes)),
    }
}

pub(crate) fn theirs(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_owned(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => format!("{value:?} real"),
        ValueRef::Text(bytes) => format!("'{}'", text(bytes)),
        ValueRef::Blob(bytes) => format!("x'{}'", text(bytes)),
    }
}

/// Alike for values that some collation takes for equal.
/// Whether an error comes from one of several conditions. Which of them are looked at
/// for a row that another one rules out is up to the plan.
fn is_by_plan(sql: &str, why: &str) -> bool {
    let filter = sql.split_once(" WHERE ").map(|(_, filter)| filter);
    why.contains("invalid Unicode escape")
        && filter.is_some_and(|filter| filter.contains(" AND ") && filter.contains("unistr"))
}

fn folded(value: &str) -> String {
    if let Some(real) = value.strip_suffix(" real") {
        let real: f64 = real.parse().unwrap_or(f64::NAN);
        return if real == 0.0 {
            "0".to_owned()
        } else if real.fract() == 0.0 && real.abs() < 9.3e18 {
            format!("{real:.0}")
        } else {
            value.to_owned()
        };
    }
    match value
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''))
    {
        Some(text) => format!("'{}'", text.trim_end_matches(' ').to_ascii_lowercase()),
        None => value.to_owned(),
    }
}

/// The parameters of all queries.
fn parameters() -> [(OwnedValue, Value); 4] {
    let of = |text: &str| (OwnedValue::text(text), Value::Text(text.to_owned()));
    [
        (OwnedValue::Integer(3), Value::Integer(3)),
        (OwnedValue::Real(2.0), Value::Real(2.0)),
        of("1.50"),
        of("aBc"),
    ]
}

/// A database, as both read it.
pub struct Table {
    connection: Connection,
    /// How many thousand instructions SQLite has run for a query.
    ran: Arc<AtomicU64>,
    reader: Reader<MemoryStorage>,
    schema: Schema,
}

/// The time never comes from here: SQLite would have another.
impl Host for Table {
    fn now(&self) -> Option<i64> {
        None
    }

    fn local_offset(&self, at: i64) -> Option<i64> {
        self.offset(at)
    }

    fn random(&self, _: &mut [u8]) -> bool {
        false
    }
}

impl Table {
    /// Makes a database in a directory with these statements, those that work.
    ///
    /// # Errors
    ///
    /// When either cannot read it.
    pub fn new(directory: &Path, made: &[String]) -> Result<Self, String> {
        let path = directory.join("results.db");
        let _ = std::fs::remove_file(&path);
        let mut connection = Connection::open(&path).map_err(|error| error.to_string())?;
        let ran = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&ran);
        let over = move || count.fetch_add(1, Ordering::Relaxed) > MOST;
        connection
            .progress_handler(1000, Some(over))
            .map_err(|error| error.to_string())?;
        let set = |sql: &str| {
            ran.store(0, Ordering::Relaxed);
            connection.execute_batch(sql)
        };
        set("PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; BEGIN")
            .map_err(|error| error.to_string())?;
        for sql in made {
            let _ = set(sql);
        }
        set("COMMIT").map_err(|error| error.to_string())?;
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
            .map_err(|error| error.to_string())?;
        connection
            .set_limit(Limit::SQLITE_LIMIT_LENGTH, i32::try_from(LONGEST).unwrap())
            .map_err(|error| error.to_string())?;
        let reader = schema::open(&path)?;
        let schema = schema::read(&reader)?;
        Ok(Self {
            connection,
            ran,
            reader,
            schema,
        })
    }

    /// How far local time is ahead, as SQLite knows it.
    fn offset(&self, at: i64) -> Option<i64> {
        let sql = "SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime') AS INTEGER) - ?1";
        let mut statement = self.connection.prepare_cached(sql).ok()?;
        statement.query_row([at], |row| row.get(0)).ok()
    }

    /// Our rows, and whether they were looked up.
    fn our_rows(
        &self,
        sql: &str,
        planner: Planner,
    ) -> Result<(Vec<Row>, bool), otf_sqldb_engine::Error> {
        let parsed = parse(sql, 0, &Options::default())?;
        let Some(parsed) = parsed else {
            return Ok((Vec::new(), false));
        };
        let limits = QueryLimits::default();
        let resolved = resolve(&parsed, sql, &self.schema, &AllowAll, &limits)?;
        let program = compile_with(&resolved, &limits, planner)?;
        let searched = program.plan().iter().any(|line| line.starts_with("SEARCH"));
        let given = parameters().map(|(ours, _)| ours);
        let limits = RunLimits {
            steps: Some(MOST * TIMES * 1000),
            length: LONGEST,
            ..RunLimits::default()
        };
        let session = Session {
            host: Some(self),
            ..Session::default()
        };
        let running = program.run(&self.reader, &given, limits, None);
        let mut running = running.within(session);
        let mut rows = Vec::new();
        while let Some(row) = running.next()? {
            rows.push(row.iter().map(ours).collect());
        }
        Ok((rows, searched))
    }

    /// How we find the rows of a query, and how SQLite does.
    ///
    /// # Errors
    ///
    /// When either refuses it.
    pub fn plans(&self, sql: &str) -> Result<(Vec<String>, Vec<String>), String> {
        let text = |error: otf_sqldb_engine::Error| error.to_string();
        let parsed = parse(sql, 0, &Options::default()).map_err(|error| error.to_string())?;
        let parsed = parsed.ok_or("no statement")?;
        let limits = QueryLimits::default();
        let resolved = resolve(&parsed, sql, &self.schema, &AllowAll, &limits).map_err(text)?;
        let program = compile_with(&resolved, &limits, Planner::default()).map_err(text)?;
        let theirs = (|| {
            let sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut statement = self.connection.prepare(&sql)?;
            let lines = statement.query_map([], |row| row.get(3))?;
            lines.collect::<rusqlite::Result<_>>()
        })();
        let theirs = theirs.map_err(|error| error.to_string())?;
        Ok((program.plan().to_vec(), theirs))
    }

    pub(crate) fn their_rows(&self, sql: &str) -> rusqlite::Result<Vec<Row>> {
        self.ran.store(0, Ordering::Relaxed);
        let mut statement = self.connection.prepare(sql)?;
        for (place, (_, value)) in parameters().iter().enumerate() {
            if place < statement.parameter_count() {
                statement.raw_bind_parameter(place + 1, value)?;
            }
        }
        let width = statement.column_count();
        let mut rows = statement.raw_query();
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            let row = (0..width).map(|column| row.get_ref(column).map(theirs));
            found.push(row.collect::<Result<_, _>>()?);
        }
        Ok(found)
    }

    /// Compares the results of a query, found with and without looking rows up.
    pub fn compare(
        &self,
        (sql, defined): (&str, Defined),
        summary: &mut Summary,
    ) -> Result<(), String> {
        summary.queries += 1;
        let theirs = self.their_rows(sql);
        if let Err(error) = &theirs
            && error.sqlite_error_code() == Some(ffi::ErrorCode::OperationInterrupted)
        {
            summary.given_up += 1;
            return Ok(());
        }
        // A fault or a limit of SQLite, whatever we say.
        if let Err(error) = &theirs
            && ["internal query planner error", "at most 64 tables"]
                .iter()
                .any(|why| error.to_string().contains(why))
        {
            summary.contradicted += 1;
            return Ok(());
        }
        // The last has each of what the planner can do by chance.
        let bits = sql.bytes().fold(7_u32, |bits, byte| {
            bits.wrapping_mul(31).wrapping_add(byte.into())
        });
        let bit = |place: u32| bits >> (place + 8) & 1 == 1;
        let some = Planner {
            lookups: true,
            covering: bit(0),
            grouping: bit(1),
            counting: bit(2),
            expressions: bit(3),
            either: bit(4),
            automatic: bit(5),
        };
        for (lookups, planner) in [
            (true, Planner::FULL),
            (false, Planner::PLAIN),
            (false, some),
        ] {
            // Of the equal values of a group the mix may show another than SQLite.
            if planner == some && defined == Defined::Order && sql.contains("GROUP BY") {
                continue;
            }
            let ours = self.our_rows(sql, planner);
            if let Err(error) = &ours
                && matches!(error.kind, ErrorKind::Unsupported(_))
            {
                summary.unsupported += 1;
                return Ok(());
            }
            if let Err(error) = &ours
                && theirs.is_ok()
                && matches!(error.kind, ErrorKind::Limit("instructions run"))
            {
                summary.slow += 1;
                return Ok(());
            }
            let ours = match (ours, &theirs) {
                (Ok(ours), Ok(_)) => ours,
                (Err(_), Err(_)) => return Ok(()),
                (Err(ours), Ok(_)) => {
                    let why = ours.to_string();
                    // What is `NULL` in SQLite because of an infinity that left the frame
                    // can be a sum that is too large.
                    let infinite = why.contains("integer overflow")
                        && sql.contains(" OVER ")
                        && self.has_infinity(sql);
                    if infinite || is_by_plan(sql, &why) {
                        summary.contradicted += 1;
                        return Ok(());
                    }
                    return Err(format!("we say: {why}"));
                }
                (Ok(_), Err(theirs)) => {
                    let why = theirs.to_string();
                    if is_by_plan(sql, &why) {
                        summary.contradicted += 1;
                        return Ok(());
                    }
                    return Err(format!("SQLite says: {why}"));
                }
            };
            if lookups {
                summary.answered += 1;
                summary.rows += ours.0.len() as u64;
                summary.searched += u64::from(ours.1);
            }
            let theirs = theirs.as_ref().map_err(ToString::to_string)?;
            let how = if ours.1 { "a lookup" } else { "a scan" };
            let Err(what) = self.same(sql, defined, ours.0.clone(), theirs) else {
                continue;
            };
            // From an index SQLite can read `-9223372036854775808`, where the table has
            // that as a real. If it agrees with us when it reads the table, it is at odds
            // with itself.
            let scan = sql.replacen(" FROM t", " FROM t NOT INDEXED", 1);
            if !sql.contains("INDEXED")
                && let Ok(theirs) = self.their_rows(&scan)
                && self.same(&scan, defined, ours.0.clone(), &theirs).is_ok()
            {
                summary.contradicted += 1;
                return Ok(());
            }
            // It may still know how a number was written in the JSON it has just made, and
            // `json_type` then differs from that of the same text.
            if sql.contains("json_type(json") && sql.contains("0xffffffffffffffff") {
                summary.contradicted += 1;
                return Ok(());
            }
            // The names of a view's columns can have a random number in them.
            let made_up = |value: &String| {
                let end = value
                    .rsplit_once(':')
                    .map(|(_, end)| end.trim_end_matches('\''));
                end.is_some_and(|end| {
                    end.len() > 3 && end.bytes().all(|byte| byte.is_ascii_digit())
                })
            };
            if sql.contains("pragma_table_") && theirs.iter().flatten().any(made_up) {
                summary.contradicted += 1;
                return Ok(());
            }
            // It takes a value that leaves a frame out of the sum again, which an infinity
            // does not survive. With this it adds each frame up anew. Neither need be what we
            // have: we add up anew only then, and what follows is rounded in another way.
            if sql.contains(" OVER ") {
                let mut anew = sql.to_owned();
                for end in ["PRECEDING", "FOLLOWING", "CURRENT ROW"] {
                    let whole = format!("{end} EXCLUDE NO OTHERS)");
                    anew = anew.replace(&format!("{end})"), &whole);
                }
                // That has another already.
                anew = anew.replace(
                    "EXCLUDE CURRENT ROW EXCLUDE NO OTHERS",
                    "EXCLUDE CURRENT ROW",
                );
                let other = match self.their_rows(&anew) {
                    Ok(again) => self.same(sql, defined, theirs.clone(), &again).is_err(),
                    Err(error) => error.to_string().contains("integer overflow"),
                };
                if other && self.has_infinity(sql) {
                    summary.contradicted += 1;
                    return Ok(());
                }
            }
            return Err(format!("by {how}: {what}"));
        }
        Ok(())
    }

    /// Whether a value in the table or the query counts as an infinity.
    fn has_infinity(&self, sql: &str) -> bool {
        let sql = sql.to_ascii_lowercase();
        // Numbers joined as text can be one too: `1.0e+17` and `99`.
        if ["9e999", "1e400", "inf", "||"]
            .iter()
            .any(|one| sql.contains(one))
        {
            return true;
        }
        let table = self.schema.table("t");
        table.is_some_and(|table| {
            table.columns.iter().any(|column| {
                let name = column.name.replace('"', "\"\"");
                let sql = format!("SELECT abs(total(\"{name}\")) FROM t GROUP BY \"{name}\"");
                let rows = self.their_rows(&format!("{sql} ORDER BY 1 DESC LIMIT 1"));
                rows.is_ok_and(|rows| rows.concat().concat().to_ascii_lowercase().contains("inf"))
            })
        })
    }

    /// Whether two results are the same, but for an order that nothing defines.
    fn same(
        &self,
        sql: &str,
        defined: Defined,
        mut ours: Vec<Row>,
        theirs: &[Row],
    ) -> Result<(), String> {
        if ours == theirs {
            return Ok(());
        }
        let mut theirs = theirs.to_vec();
        let count = (ours.len(), theirs.len());
        match defined {
            Defined::Order => {
                let mut both = ours.iter().zip(&theirs);
                let place = both.position(|(one, two)| one != two);
                let place = place.unwrap_or(count.0.min(count.1));
                return Err(format!(
                    "{count:?} rows; in place {place} we have {:?}, SQLite {:?}",
                    ours.get(place),
                    theirs.get(place)
                ));
            }
            Defined::Rows => {}
            Defined::Values => {
                for value in ours.iter_mut().chain(&mut theirs).flatten() {
                    *value = folded(value);
                }
            }
        }
        ours.sort();
        if let Some(limit) = sql.rfind(" LIMIT ")
            && !sql[limit..].contains(')')
            && count.0 == count.1
        {
            // Which rows it gives is not defined, only of what.
            theirs = self
                .their_rows(&sql[..limit])
                .map_err(|error| error.to_string())?;
            theirs.sort();
            let mut all = theirs.iter();
            return match ours.iter().find(|row| !all.any(|other| other == *row)) {
                Some(row) => Err(format!("{row:?} is not in the result without LIMIT")),
                None => Ok(()),
            };
        }
        theirs.sort();
        if ours == theirs {
            return Ok(());
        }
        let place = ours.iter().zip(&theirs).position(|(one, two)| one != two);
        let place = place.unwrap_or(count.0.min(count.1));
        Err(format!(
            "{count:?} rows; we have {:?}, SQLite {:?}",
            ours.get(place),
            theirs.get(place)
        ))
    }
}

/// Compares some random queries on a random table.
///
/// # Errors
///
/// When the table cannot be made.
pub fn round(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut writer = Writer {
        rng: Rng::new(seed),
        columns: Vec::new(),
        indexed: Vec::new(),
        filters: Vec::new(),
        indexes: Vec::new(),
        common: Vec::new(),
        unique: String::new(),
    };
    for _ in 0..writer.rng.below(3) * 6 {
        let value = writer.value();
        writer.common.push(value);
    }
    let made = writer.table();
    let table = Table::new(directory, &made).map_err(|error| format!("seed {seed}: {error}"))?;
    // A column whose default does not suit a `STRICT` table was refused.
    let own = table.schema.table("t");
    writer
        .columns
        .retain(|name| name == "rowid" || own.is_some_and(|table| table.column(name).is_some()));
    // Nor is every index made.
    writer.indexes.retain(|name| {
        own.is_some_and(|table| table.indexes.iter().any(|own| *own.name == **name))
    });
    let mut summary = Summary::default();
    let mut differ = Vec::new();
    for _ in 0..150 {
        let query = writer.query();
        if let Err(what) = table.compare((&query.0, query.1), &mut summary) {
            differ.push((query, what));
        }
    }
    drop(table);
    shrink(directory, &made, differ, &mut summary);
    Ok(summary)
}

/// Adds the differences to the summary, each with the statements that it needs.
fn shrink(
    directory: &Path,
    made: &[String],
    differ: Vec<((String, Defined), String)>,
    summary: &mut Summary,
) {
    for (query, mut what) in differ {
        // Without the rows that do not matter.
        let mut made = made.to_vec();
        for place in (1..made.len()).rev() {
            let left_out = made.remove(place);
            let again = Table::new(directory, &made)
                .map(|table| table.compare((&query.0, query.1), &mut Summary::default()));
            match again {
                // Not if that is only another error.
                Ok(Err(still)) if still.contains("no such") == what.contains("no such") => {
                    what = still;
                }
                _ => made.insert(place, left_out),
            }
        }
        let sql = format!("{};\n{}", made.join(";\n"), query.0);
        summary.findings.push((sql, what));
    }
}

/// Compares some random queries on several random tables.
///
/// # Errors
///
/// When the tables cannot be made.
pub fn joined(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut writer = Joined::new(seed);
    let made = writer.made();
    let table = Table::new(directory, &made).map_err(|error| format!("seed {seed}: {error}"))?;
    let mut summary = Summary::default();
    let mut differ = Vec::new();
    for _ in 0..100 {
        let query = writer.statement();
        if let Err(what) = table.compare((&query.0, query.1), &mut summary) {
            differ.push((query, what));
        }
    }
    drop(table);
    shrink(directory, &made, differ, &mut summary);
    Ok(summary)
}

/// Compares the queries of a script. Each statement ends with its line, and all but
/// queries make the database.
///
/// # Errors
///
/// When the database cannot be made.
pub fn these(directory: &Path, script: &str) -> Result<Summary, String> {
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let lines = script.lines().map(str::trim);
    let lines = lines.filter(|line| !line.is_empty() && !line.starts_with("--"));
    let (queries, made): (Vec<_>, Vec<_>) = lines.partition(|line| {
        ["SELECT", "VALUES", "WITH"]
            .iter()
            .any(|word| line.starts_with(word))
    });
    let made: Vec<_> = made.into_iter().map(str::to_owned).collect();
    let table = Table::new(directory, &made)?;
    let mut summary = Summary::default();
    for query in queries {
        let defined = if query.contains("ORDER BY") {
            Defined::Order
        } else {
            Defined::Rows
        };
        if let Err(what) = table.compare((query, defined), &mut summary) {
            summary.findings.push((query.to_owned(), what));
        }
    }
    Ok(summary)
}

/// Compares what the pragmas say about random tables, indexes and views that make sense.
///
/// # Errors
///
/// When the tables cannot be made.
pub fn listed(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut writer = Joined::new(seed);
    let mut made = writer.made();
    for view in 0..20 {
        made.push(format!("CREATE VIEW v{view} AS {}", writer.statement().0));
    }
    let mut rng = Rng::new(seed);
    made.extend(schema::definitions(&mut rng));
    // Keys are listed even if the tables do not exist.
    let does = ["", " ON DELETE CASCADE", " ON UPDATE SET NULL MATCH FULL"];
    let does = does[rng.index(does.len())];
    made.push(format!(
        "CREATE TABLE child(a REFERENCES n{does}, b, c DEFAULT (1 + 2), d AS (a) STORED, e AS (b),
         FOREIGN KEY (b, c) REFERENCES \"No One\"(x, y) ON UPDATE RESTRICT ON DELETE SET DEFAULT,
         UNIQUE (b) ON CONFLICT REPLACE, UNIQUE (c, a))"
    ));
    made.push("CREATE INDEX later ON child(b + c, a DESC)".to_owned());
    let told = |error| format!("seed {seed}: {error}");
    let mut table = Table::new(directory, &made).map_err(told)?;
    // SQLite can say that a view has no columns only because another makes no sense
    // (docs/RESEARCH.md, 1.9).
    let before = made.len();
    made.retain(|sql| {
        let view = sql
            .strip_prefix("CREATE VIEW ")
            .and_then(|sql| sql.split(' ').next());
        let view = view.map(|name| name.split('(').next().unwrap_or(name));
        view.is_none_or(|name| {
            let sql = format!("SELECT * FROM {name}");
            table.connection.prepare(&sql).is_ok()
        })
    });
    if made.len() < before {
        table = Table::new(directory, &made).map_err(told)?;
    }
    let mut summary = Summary::default();
    let mut differ = Vec::new();
    let objects = "(SELECT name AS n FROM sqlite_schema WHERE type <> 'trigger') s";
    for query in [
        "SELECT * FROM pragma_table_list WHERE schema = 'main'".to_owned(),
        format!("SELECT n, p.* FROM {objects}, pragma_table_list(n) p WHERE schema = 'main'"),
        format!("SELECT n, p.* FROM {objects}, pragma_table_info(n) p ORDER BY n, cid"),
        format!("SELECT n, p.* FROM {objects}, pragma_table_xinfo(n) p ORDER BY n, cid"),
        format!("SELECT n, p.* FROM {objects}, pragma_index_list(n) p ORDER BY n, seq"),
        format!("SELECT n, p.* FROM {objects}, pragma_index_info(n) p ORDER BY n, seqno"),
        format!("SELECT n, p.* FROM {objects}, pragma_index_xinfo(n) p ORDER BY n, seqno"),
        format!("SELECT n, p.* FROM {objects}, pragma_foreign_key_list(n) p ORDER BY n, id, seq"),
        "SELECT * FROM pragma_foreign_key_list('CHILD')".to_owned(),
        "SELECT * FROM pragma_index_list('child')".to_owned(),
        "SELECT * FROM pragma_table_xinfo('n')".to_owned(),
    ] {
        let defined = if query.contains("list WHERE") || query.contains("schema = ") {
            Defined::Rows
        } else {
            Defined::Order
        };
        if let Err(what) = table.compare((&query, defined), &mut summary) {
            differ.push(((query, defined), what));
        }
    }
    drop(table);
    shrink(directory, &made, differ, &mut summary);
    Ok(summary)
}

/// Compares random calls of functions, without a table.
///
/// # Errors
///
/// When the empty database cannot be made.
pub fn called(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut rng = Rng::new(seed);
    let table = Table::new(directory, &["CREATE TABLE t(a)".to_owned()])?;
    let mut summary = Summary::default();
    let mut other = |rng: &mut Rng| VALUES[rng.index(VALUES.len())].to_owned();
    for _ in 0..1000 {
        let query = format!("SELECT {}", functions::call(&mut rng, &mut other));
        if let Err(what) = table.compare((&query, Defined::Order), &mut summary) {
            summary.findings.push((query, what));
        }
    }
    Ok(summary)
}

/// Compares random queries for a while.
///
/// # Errors
///
/// When a round cannot start.
pub fn many(directory: &Path, first: u64, time: Duration, jobs: usize) -> Result<Summary, String> {
    let until = Instant::now() + time;
    let next = AtomicU64::new(first);
    let all = Mutex::new(Summary::default());
    let work = |job: usize| -> Result<(), String> {
        let directory = directory.join(job.to_string());
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        while Instant::now() < until && all.lock().unwrap().findings.len() < 50 {
            let seed = next.fetch_add(1, Ordering::Relaxed);
            // Listings, functions alone, one table and several take turns.
            let found = match seed % 10 {
                0 => listed(&directory, seed)?,
                5 if seed % 40 == 5 => crate::json::walked(&directory, seed)?,
                5 if seed % 40 == 25 => crate::json::called(&directory, seed)?,
                5 => called(&directory, seed)?,
                1 | 2 | 6 | 7 => round(&directory, seed)?,
                _ => joined(&directory, seed)?,
            };
            let mut all = all.lock().unwrap();
            all.queries += found.queries;
            all.answered += found.answered;
            all.rows += found.rows;
            all.searched += found.searched;
            all.unsupported += found.unsupported;
            all.contradicted += found.contradicted;
            all.given_up += found.given_up;
            all.slow += found.slow;
            all.findings.extend(found.findings);
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..jobs.max(1))
            .map(|job| {
                scope.spawn({
                    let work = &work;
                    move || work(job)
                })
            })
            .collect();
        jobs.into_iter()
            .try_for_each(|job| job.join().map_err(|_| "a round panicked".to_owned())?)
    })?;
    Ok(all.into_inner().unwrap())
}

/// The summary as text, the shortest findings first.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut text = format!(
        "{} queries compared with SQLite, {} answered by both with {} rows, {} with a \
         lookup, {} not supported yet, {} given up, {} too slow only here, \
         {} that SQLite answers in two ways, \
         {} differences.",
        summary.queries,
        summary.answered,
        summary.rows,
        summary.searched,
        summary.unsupported,
        summary.given_up,
        summary.slow,
        summary.contradicted,
        summary.findings.len()
    );
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(sql, _)| sql.lines().last().map_or(0, str::len));
    for (sql, what) in findings.iter().take(20) {
        text += &format!("\n\n{sql}\n  {what}");
    }
    text
}
