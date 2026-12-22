//! Random schemas, data and queries. The same seed always gives the same case.
//!
//! Nothing here needs to be valid: a statement both engines refuse is a
//! comparison too. What it must avoid is SQL whose answer SQLite leaves open;
//! [`diff`](crate::diff) drops what slips through.

use otf_sqldb_sim::Rng;

struct Column {
    name: String,
    /// The type as declared, empty for none.
    declared: &'static str,
}

struct Table {
    name: String,
    columns: Vec<Column>,
}

struct Generator {
    rng: Rng,
    tables: Vec<Table>,
    out: Vec<String>,
}

/// The statements of one case.
#[must_use]
pub fn case(seed: u64) -> Vec<String> {
    let mut generator = Generator {
        rng: Rng::new(seed),
        tables: Vec::new(),
        out: Vec::new(),
    };
    generator.schema();
    for _ in 0..5 + generator.rng.index(10) {
        generator.insert();
    }
    for _ in 0..25 {
        match generator.rng.below(20) {
            0..=2 => generator.insert(),
            3 | 4 => generator.update(),
            5 => generator.delete(),
            6 => generator.transaction(),
            7 => generator.alter(),
            _ => {
                let query = generator.query();
                generator.out.push(query);
            }
        }
    }
    for index in 0..generator.tables.len() {
        let name = generator.tables[index].name.clone();
        generator.out.push(format!("SELECT * FROM {name}"));
    }
    generator.out
}

impl Generator {
    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.rng.index(from.len())]
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.rng.percent(percent)
    }

    fn list(&mut self, count: usize, mut item: impl FnMut(&mut Self) -> String) -> String {
        let items: Vec<String> = (0..count).map(|_| item(self)).collect();
        items.join(", ")
    }

    // --- schema -------------------------------------------------------------

    fn schema(&mut self) {
        for index in 0..1 + self.rng.index(3) {
            self.table(index);
        }
        for index in 0..self.rng.index(4) {
            let table = self.rng.index(self.tables.len());
            let unique = if self.chance(15) { "UNIQUE " } else { "" };
            let count = 1 + self.rng.index(2);
            let columns = self.list(count, |g| {
                let mut column = if g.chance(12) {
                    format!("({})", g.expression(&[table], 1))
                } else {
                    g.column(table)
                };
                if g.chance(20) {
                    column.push_str(" COLLATE NOCASE");
                }
                if g.chance(25) {
                    column.push_str(" DESC");
                }
                column
            });
            let filter = if self.chance(15) {
                format!(" WHERE {}", self.condition(&[table], 1))
            } else {
                String::new()
            };
            let name = &self.tables[table].name;
            self.out.push(format!(
                "CREATE {unique}INDEX i{index} ON {name}({columns}){filter}"
            ));
        }
        if self.chance(20) {
            let query = self.query();
            self.out.push(format!("CREATE VIEW v0 AS {query}"));
            self.out.push("SELECT * FROM v0".into());
        }
        if self.chance(20) {
            self.trigger();
        }
    }

    fn table(&mut self, index: usize) {
        let name = self.pick(&["t", "t", "T", "\"my table\""]).to_owned();
        let name = match name.strip_suffix('"') {
            Some(open) => format!("{open}{index}\""),
            None => format!("{name}{index}"),
        };
        let mut columns = Vec::new();
        let mut parts = Vec::new();
        let strict = self.chance(12);
        let mut keyed = false;
        for number in 0..2 + self.rng.index(4) {
            let column = format!("{}{number}", self.pick(&["c", "c", "c", "Col"]));
            let declared = if strict {
                self.pick(&["INTEGER", "TEXT", "REAL", "BLOB", "ANY"])
            } else {
                self.pick(&[
                    "INTEGER",
                    "INTEGER",
                    "TEXT",
                    "TEXT",
                    "REAL",
                    "BLOB",
                    "NUMERIC",
                    "VARCHAR(9)",
                    "",
                ])
            };
            let mut part = format!("{column} {declared}");
            if number == 0 && self.chance(60) {
                part.push_str(" PRIMARY KEY");
                keyed = true;
                if declared == "INTEGER" && self.chance(15) {
                    part.push_str(" AUTOINCREMENT");
                }
            } else {
                if self.chance(10) {
                    part.push_str(" UNIQUE");
                }
                if self.chance(15) {
                    part.push_str(" NOT NULL");
                }
                if self.chance(15) {
                    let value = self.literal();
                    part.push_str(&format!(" DEFAULT {value}"));
                }
                if self.chance(8) {
                    part.push_str(&format!(" CHECK ({column} <> 7)"));
                }
                if self.chance(10) {
                    part.push_str(" COLLATE NOCASE");
                }
                if index > 0 && self.chance(12) {
                    let parent = &self.tables[0];
                    part.push_str(&format!(
                        " REFERENCES {}({}) ON DELETE {}",
                        parent.name,
                        parent.columns[0].name,
                        ["CASCADE", "SET NULL", "NO ACTION"][self.rng.index(3)]
                    ));
                }
            }
            parts.push(part);
            columns.push(Column {
                name: column,
                declared,
            });
        }
        if !strict && self.chance(5) {
            parts.push("g AS (c1 || 'x')".into());
        }
        if !keyed && self.chance(30) {
            parts.push(format!(
                "PRIMARY KEY ({}, {})",
                columns[0].name, columns[1].name
            ));
            keyed = true;
        }
        let mut options = Vec::new();
        if strict {
            options.push("STRICT");
        }
        if keyed && self.chance(8) {
            options.push("WITHOUT ROWID");
        }
        self.out.push(format!(
            "CREATE TABLE {name}({}) {}",
            parts.join(", "),
            options.join(", ")
        ));
        self.tables.push(Table { name, columns });
    }

    fn trigger(&mut self) {
        let from = self.rng.index(self.tables.len());
        self.out.push("CREATE TABLE audit(what, value)".into());
        let time = self.pick(&["BEFORE", "AFTER"]);
        let event = self.pick(&["INSERT", "UPDATE", "DELETE"]);
        let row = if event == "INSERT" { "NEW" } else { "OLD" };
        let column = self.column(from);
        let when = if self.chance(30) {
            format!(" WHEN {row}.{column} IS NOT NULL")
        } else {
            String::new()
        };
        let name = self.tables[from].name.clone();
        self.out.push(format!(
            "CREATE TRIGGER r0 {time} {event} ON {name}{when} BEGIN \
             INSERT INTO audit VALUES ('{event}', {row}.{column}); END"
        ));
    }

    fn alter(&mut self) {
        let table = self.rng.index(self.tables.len());
        let name = self.tables[table].name.clone();
        let number = self.out.len();
        match self.rng.below(3) {
            0 => {
                let value = self.literal();
                self.out.push(format!(
                    "ALTER TABLE {name} ADD COLUMN n{number} DEFAULT {value}"
                ));
                self.tables[table].columns.push(Column {
                    name: format!("n{number}"),
                    declared: "",
                });
            }
            1 => {
                let column = self.rng.index(self.tables[table].columns.len());
                let new = format!("n{number}");
                let old = std::mem::replace(&mut self.tables[table].columns[column].name, new);
                self.out.push(format!(
                    "ALTER TABLE {name} RENAME COLUMN {old} TO n{number}"
                ));
            }
            _ => {
                self.out
                    .push(format!("ALTER TABLE {name} RENAME TO n{number}"));
                self.tables[table].name = format!("n{number}");
            }
        }
    }

    // --- changes --------------------------------------------------------------

    fn value_for(&mut self, declared: &str) -> String {
        if self.chance(15) {
            return self.literal();
        }
        match declared {
            "INTEGER" | "NUMERIC" => self.rng.below(12).to_string(),
            "REAL" => format!("{}.{}", self.rng.below(9), self.pick(&["0", "5", "25"])),
            "BLOB" => format!("x'{:02x}'", self.rng.below(4)),
            _ => self.text(),
        }
    }

    fn insert(&mut self) {
        let table = self.rng.index(self.tables.len());
        let name = self.tables[table].name.clone();
        let count = self.tables[table].columns.len();
        let declared: Vec<_> = self.tables[table]
            .columns
            .iter()
            .map(|c| c.declared)
            .collect();
        let columns: Vec<_> = self.tables[table]
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let or = if self.chance(25) {
            self.pick(&[" OR IGNORE", " OR REPLACE", " OR ABORT", " OR FAIL"])
        } else {
            ""
        };
        let source = if self.chance(8) {
            let from = self.rng.index(self.tables.len());
            let list = self.list(count, |g| g.expression(&[from], 1));
            format!("SELECT {list} FROM {} WHERE true", self.tables[from].name)
        } else {
            let rows = 1 + self.rng.index(5);
            let rows = self.list(rows, |g| {
                let values: Vec<_> = declared.iter().map(|of| g.value_for(of)).collect();
                format!("({})", values.join(", "))
            });
            format!("VALUES {rows}")
        };
        let mut sql = format!("INSERT{or} INTO {name}({}) {source}", columns.join(", "));
        if or.is_empty() && self.chance(20) {
            let target = &columns[0];
            let change = if self.chance(40) {
                "NOTHING".to_owned()
            } else {
                format!("UPDATE SET {0} = excluded.{0}", columns[1])
            };
            sql.push_str(&format!(" ON CONFLICT({target}) DO {change}"));
        }
        if self.chance(15) {
            sql.push_str(" RETURNING *");
        }
        self.out.push(sql);
        if self.chance(15) {
            self.out
                .push("SELECT changes(), last_insert_rowid()".into());
        }
    }

    fn update(&mut self) {
        let table = self.rng.index(self.tables.len());
        let column = self.column(table);
        let value = self.expression(&[table], 1);
        let filter = self.condition(&[table], 2);
        let name = self.tables[table].name.clone();
        let returning = if self.chance(15) { " RETURNING *" } else { "" };
        self.out.push(format!(
            "UPDATE {name} SET {column} = {value} WHERE {filter}{returning}"
        ));
        self.out.push("SELECT changes()".into());
        self.out.push(format!("SELECT * FROM {name}"));
    }

    fn delete(&mut self) {
        let table = self.rng.index(self.tables.len());
        let filter = self.condition(&[table], 2);
        let name = self.tables[table].name.clone();
        self.out.push(format!("DELETE FROM {name} WHERE {filter}"));
        self.out.push(format!("SELECT count(*) FROM {name}"));
    }

    fn transaction(&mut self) {
        let (open, undo, keep) = if self.chance(50) {
            ("BEGIN", "ROLLBACK", "COMMIT")
        } else {
            ("SAVEPOINT s", "ROLLBACK TO s", "RELEASE s")
        };
        self.out.push(open.into());
        self.insert();
        self.update();
        let undone = self.chance(50);
        if undone {
            self.out.push(undo.into());
        }
        if !undone || open != "BEGIN" {
            self.out.push(keep.into());
        }
    }

    // --- expressions ----------------------------------------------------------

    fn text(&mut self) -> String {
        self.pick(&[
            "''",
            "'a'",
            "'A'",
            "'b'",
            "'abc'",
            "'ABC'",
            "'1'",
            "'10'",
            "'2.5'",
            "' 3'",
            "'x y'",
            "'é'",
            "'%'",
            "'it''s'",
            "'2024-02-29'",
        ])
        .to_owned()
    }

    fn literal(&mut self) -> String {
        match self.rng.below(12) {
            0 | 1 => "NULL".into(),
            2..=4 => self.rng.below(12).to_string(),
            5 => self
                .pick(&[
                    "-1",
                    "9223372036854775807",
                    "-9223372036854775808",
                    "4294967296",
                ])
                .into(),
            6 | 7 => self
                .pick(&["0.5", "2.0", "-1.5", "1e3", "1e300", "0.1"])
                .into(),
            8 => self.pick(&["x''", "x'00'", "x'61'", "x'7f01'"]).into(),
            _ => self.text(),
        }
    }

    fn column(&mut self, table: usize) -> String {
        let index = self.rng.index(self.tables[table].columns.len());
        self.tables[table].columns[index].name.clone()
    }

    /// A column of one of the tables in scope, which are named `a`, `b`, … when
    /// there are several.
    fn reference(&mut self, scope: &[usize]) -> String {
        let which = self.rng.index(scope.len());
        let column = self.column(scope[which]);
        if scope.len() > 1 {
            format!("{}.{column}", ["a", "b", "c"][which])
        } else {
            column
        }
    }

    fn expression(&mut self, scope: &[usize], depth: usize) -> String {
        if depth == 0 || self.chance(35) {
            return if self.chance(75) {
                self.reference(scope)
            } else {
                self.literal()
            };
        }
        let sub = |g: &mut Self| g.expression(scope, depth - 1);
        match self.rng.below(12) {
            0..=2 => {
                let operator = self.pick(&["+", "-", "*", "/", "%", "||", "&", "|", "<<", ">>"]);
                format!("({} {operator} {})", sub(self), sub(self))
            }
            3 => format!("({}{})", self.pick(&["-", "~", "NOT ", "+"]), sub(self)),
            4 => format!(
                "CAST({} AS {})",
                sub(self),
                self.pick(&["INTEGER", "TEXT", "REAL", "BLOB", "NUMERIC"])
            ),
            5 => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                self.condition(scope, depth - 1),
                self.expression(scope, depth - 1),
                self.expression(scope, depth - 1)
            ),
            6 => format!("({})", self.condition(scope, depth - 1)),
            _ => self.function(scope, depth - 1),
        }
    }

    fn function(&mut self, scope: &[usize], depth: usize) -> String {
        let a = self.expression(scope, depth);
        let b = self.expression(scope, depth);
        let n = self.rng.below(5);
        match self.rng.below(24) {
            0 => format!("abs({a})"),
            1 => format!("length({a})"),
            2 => format!("upper({a})"),
            3 => format!("lower({a})"),
            4 => format!("substr({a}, {n}, 2)"),
            5 => format!("coalesce({a}, {b})"),
            6 => format!("nullif({a}, {b})"),
            7 => format!("typeof({a})"),
            8 => format!("hex({a})"),
            9 => format!("quote({a})"),
            10 => format!("round({a}, {n})"),
            11 => format!("instr({a}, {b})"),
            12 => format!("replace({a}, 'a', {b})"),
            13 => format!("trim({a})"),
            14 => format!("min({a}, {b})"),
            15 => format!("max({a}, {b})"),
            16 => format!("iif({a}, {b}, {n})"),
            17 => format!("unicode({a})"),
            18 => format!("sign({a})"),
            19 => format!("printf('%d|%.2f|%5s', {n}, {n}.5, {a})"),
            20 => format!("date({a}, '+{n} days')"),
            21 => format!("strftime('%Y-%j %H', {a})"),
            22 => format!("json_array({n}, {})", self.text()),
            _ => format!("json_extract('{{\"a\":[1,{n},\"x\"]}}', '$.a[{n}]')"),
        }
    }

    fn condition(&mut self, scope: &[usize], depth: usize) -> String {
        if depth > 0 && self.chance(30) {
            let word = self.pick(&["AND", "OR"]);
            let left = self.condition(scope, depth - 1);
            let right = self.condition(scope, depth - 1);
            return format!("({left} {word} {right})");
        }
        let a = self.expression(scope, depth.min(1));
        match self.rng.below(12) {
            0 => format!("{a} IS NULL"),
            1 => format!("{a} IS NOT NULL"),
            2 => format!("{a} BETWEEN {} AND {}", self.literal(), self.literal()),
            3 => {
                let count = self.rng.index(4);
                let list = self.list(count, Self::literal);
                format!("{a} {} ({list})", self.pick(&["IN", "NOT IN"]))
            }
            4 => {
                let table = self.rng.index(self.tables.len());
                let column = self.column(table);
                let name = self.tables[table].name.clone();
                format!("{a} IN (SELECT {column} FROM {name})")
            }
            5 => format!(
                "{a} LIKE {}",
                self.pick(&["'a%'", "'%b%'", "'_'", "'1%'", "''"])
            ),
            6 => format!("{a} GLOB {}", self.pick(&["'a*'", "'[a-c]*'", "'?'"])),
            7 => {
                let table = self.rng.index(self.tables.len());
                let inner = self.condition(&[table], 0);
                let name = self.tables[table].name.clone();
                format!(
                    "{}EXISTS (SELECT 1 FROM {name} WHERE {inner})",
                    self.pick(&["", "NOT "])
                )
            }
            _ => {
                let operator = self.pick(&["=", "=", "<>", "<", "<=", ">", ">=", "IS", "IS NOT"]);
                let b = self.expression(scope, 0);
                let collate = if self.chance(8) {
                    " COLLATE NOCASE"
                } else {
                    ""
                };
                format!("{a} {operator} {b}{collate}")
            }
        }
    }

    // --- queries --------------------------------------------------------------

    fn query(&mut self) -> String {
        match self.rng.below(12) {
            0 | 1 => self.grouped(),
            2 => {
                let word = self.pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
                let (left, right) = (self.plain(2), self.plain(2));
                self.finish(format!("{left} {word} {right}"), 2)
            }
            3 => self.window(),
            4 => {
                let inner = self.plain(2);
                self.finish(
                    format!("WITH q(x, y) AS ({inner}) SELECT x, y FROM q WHERE x IS NOT NULL"),
                    2,
                )
            }
            5 => {
                let inner = self.plain(2);
                self.finish(format!("SELECT * FROM ({inner}) AS q"), 2)
            }
            6 => {
                let limit = self.rng.below(8);
                self.finish(format!(
                    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < {limit}) SELECT n, n * n FROM c"
                ), 2)
            }
            _ => {
                let width = 1 + self.rng.index(3);
                let query = self.plain(width);
                self.finish(query, width)
            }
        }
    }

    /// Orders by every column, so the order and any limit are settled.
    fn finish(&mut self, mut query: String, width: usize) -> String {
        if self.chance(60) {
            let terms: Vec<_> = (1..=width)
                .map(|column| {
                    let order = self.pick(&["", " DESC", " NULLS LAST", " DESC NULLS FIRST"]);
                    format!("{column}{order}")
                })
                .collect();
            query.push_str(&format!(" ORDER BY {}", terms.join(", ")));
            if self.chance(35) {
                query.push_str(&format!(" LIMIT {}", self.rng.below(6)));
                if self.chance(40) {
                    query.push_str(&format!(" OFFSET {}", self.rng.below(3)));
                }
            }
        }
        query
    }

    fn from(&mut self) -> (String, Vec<usize>) {
        let first = self.rng.index(self.tables.len());
        if self.chance(60) {
            return (self.tables[first].name.clone(), vec![first]);
        }
        let mut scope = vec![first];
        let mut text = format!("{} AS a", self.tables[first].name);
        for alias in ["b", "c"]
            .into_iter()
            .take(1 + usize::from(self.chance(20)))
        {
            let next = self.rng.index(self.tables.len());
            scope.push(next);
            let join = self.pick(&[
                "JOIN",
                "JOIN",
                "LEFT JOIN",
                "LEFT JOIN",
                "RIGHT JOIN",
                "FULL JOIN",
                "CROSS JOIN",
            ]);
            text.push_str(&format!(" {join} {} AS {alias}", self.tables[next].name));
            if join != "CROSS JOIN" {
                let left = self.reference(&scope[..scope.len() - 1]);
                let left = if left.contains('.') {
                    left
                } else {
                    format!("a.{left}")
                };
                let right = self.column(next);
                text.push_str(&format!(" ON {left} = {alias}.{right}"));
            }
        }
        (text, scope)
    }

    fn plain(&mut self, width: usize) -> String {
        let (from, scope) = self.from();
        let distinct = if self.chance(15) { "DISTINCT " } else { "" };
        let columns = self.list(width, |g| g.expression(&scope, 2));
        let filter = if self.chance(65) {
            format!(" WHERE {}", self.condition(&scope, 2))
        } else {
            String::new()
        };
        format!("SELECT {distinct}{columns} FROM {from}{filter}")
    }

    fn aggregate(&mut self, scope: &[usize]) -> String {
        let argument = self.expression(scope, 1);
        let distinct = if self.chance(20) { "DISTINCT " } else { "" };
        match self.rng.below(7) {
            0 => "count(*)".into(),
            1 => format!("count({distinct}{argument})"),
            2 => format!("sum({distinct}{argument})"),
            3 => format!("avg({argument})"),
            4 => format!("min({argument})"),
            5 => format!("total({argument})"),
            _ => format!("max({argument})"),
        }
    }

    fn grouped(&mut self) -> String {
        let (from, scope) = self.from();
        let key = self.expression(&scope, 1);
        let value = self.aggregate(&scope);
        let filter = if self.chance(40) {
            format!(" WHERE {}", self.condition(&scope, 1))
        } else {
            String::new()
        };
        if self.chance(30) {
            return format!(
                "SELECT {value}, {} FROM {from}{filter}",
                self.aggregate(&scope)
            );
        }
        let having = if self.chance(25) {
            format!(" HAVING {} > 1", self.aggregate(&scope))
        } else {
            String::new()
        };
        // A bare number would be a column position.
        self.finish(
            format!("SELECT {key} AS k, {value} FROM {from}{filter} GROUP BY ({key}){having}"),
            2,
        )
    }

    fn window(&mut self) -> String {
        let table = self.rng.index(self.tables.len());
        let columns = self.tables[table].columns.iter().map(|c| c.name.clone());
        // Ordered by every column, so that ties are between equal rows.
        let order = columns.collect::<Vec<_>>().join(", ");
        let column = self.column(table);
        let part = self.column(table);
        let function = match self.rng.below(8) {
            0 => "row_number()".to_owned(),
            1 => "rank()".to_owned(),
            2 => "dense_rank()".to_owned(),
            3 => format!("lag({column})"),
            4 => format!("lead({column}, 2, 'none')"),
            5 => format!("first_value({column})"),
            6 => format!("sum({column})"),
            _ => format!("count({column})"),
        };
        let partition = if self.chance(40) {
            format!("PARTITION BY {part} ")
        } else {
            String::new()
        };
        let name = self.tables[table].name.clone();
        self.finish(
            format!("SELECT {column}, {function} OVER ({partition}ORDER BY {order}) FROM {name}"),
            2,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, Sqlite};

    #[test]
    fn a_seed_gives_one_case() {
        assert_eq!(case(7), case(7));
        assert_ne!(case(7), case(8));
    }

    #[test]
    fn most_statements_are_valid_and_most_queries_find_rows() {
        let (mut all, mut valid, mut queries, mut rows) = (0, 0, 0, 0);
        for seed in 0..100 {
            let mut engine = Sqlite::open(std::path::Path::new(":memory:")).unwrap();
            for sql in case(seed) {
                all += 1;
                let outcome = engine.run(&sql);
                valid += usize::from(outcome.is_ok());
                if sql.starts_with("SELECT") {
                    queries += 1;
                    rows += usize::from(outcome.is_ok_and(|rows| !rows.is_empty()));
                }
            }
        }
        assert!(valid * 100 > all * 75, "{valid} of {all} valid");
        assert!(rows * 100 > queries * 55, "{rows} of {queries} found rows");
    }
}
