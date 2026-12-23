//! Random queries of several tables: joins, subqueries, views, common table expressions
//! and `UNION`, for [`crate::results`].
//!
//! What a query in a query finds must not depend on what SQL leaves open. So a database
//! either has values that are equal and yet differ, such as `a` and `A`, and then no
//! inner query picks one of them, or it has none.

use otf_sqldb_sim::Rng;

use crate::results::Defined;

const PLAIN: &[&str] = &[
    "NULL", "NULL", "0", "1", "1", "2", "2", "3", "'a'", "'b'", "'1'", "'2'", "''", "x'61'",
];
const LOOSE: &[&str] = &[
    "NULL", "0", "1", "1.0", "2", "2.5", "'a'", "'A'", "'a '", "'b'", "'1'", "'1.0'", "x'61'",
];

/// A name in `FROM`, and its columns.
#[derive(Debug, Clone)]
struct Source {
    name: String,
    columns: Vec<String>,
}

/// Writes several tables and queries of them.
pub struct Joined {
    rng: Rng,
    /// Whether equal values can differ.
    loose: bool,
    tables: Vec<Source>,
    /// What the queries around this one can see, and then what it can.
    seen: Vec<Source>,
    /// For names that were not used before.
    names: u32,
}

impl Joined {
    /// The same seed always gives the same.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let loose = rng.percent(35);
        Self {
            rng,
            loose,
            tables: Vec::new(),
            seen: Vec::new(),
            names: 0,
        }
    }

    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.rng.index(of.len())]
    }

    fn name(&mut self) -> String {
        self.names += 1;
        format!("n{}", self.names)
    }

    fn value(&mut self) -> String {
        self.one(if self.loose { LOOSE } else { PLAIN }).to_owned()
    }

    /// Statements that make the tables, their rows, indexes and views.
    pub fn made(&mut self) -> Vec<String> {
        let mut made = Vec::new();
        let strict: &[&str] = &["", "INT", "TEXT", "NUMERIC"];
        let loose: &[&str] = &[
            "",
            "INT",
            "TEXT",
            "REAL",
            "TEXT COLLATE nocase",
            "COLLATE rtrim",
        ];
        let kinds = if self.loose { loose } else { strict };
        for name in ["p", "q", "r", "s"] {
            let mut columns = Vec::new();
            let mut own = Vec::new();
            for column in ["a", "b", "c", "d"] {
                if columns.len() < 2 || self.rng.percent(50) {
                    own.push(format!("{column} {}", self.one(kinds)));
                    columns.push(column.to_owned());
                }
            }
            let given = columns.join(", ");
            let count = columns.len();
            let shape = self.rng.below(6);
            let mut options = "";
            if shape == 0 {
                own.push("PRIMARY KEY (b, a)".to_owned());
                options = " WITHOUT ROWID";
            } else if shape < 3 {
                own.push("id INTEGER PRIMARY KEY".to_owned());
                columns.push("id".to_owned());
            } else if shape == 3 {
                own.push("g AS (a || b)".to_owned());
                columns.push("g".to_owned());
            }
            made.push(format!("CREATE TABLE {name}({}){options}", own.join(", ")));
            let most = self.one(&["1", "4", "8"]).parse().unwrap_or(1);
            for _ in 0..self.rng.below(most + 1) {
                let values: Vec<_> = (0..count).map(|_| self.value()).collect();
                let values = values.join(", ");
                made.push(format!(
                    "INSERT OR IGNORE INTO {name}({given}) VALUES ({values})"
                ));
            }
            for number in 0..self.rng.below(3) {
                let first = columns[self.rng.index(columns.len())].clone();
                let second = columns[self.rng.index(columns.len())].clone();
                let way = self.one(&["", " DESC"]);
                made.push(format!(
                    "CREATE INDEX {name}{number} ON {name}({first}{way}, {second})"
                ));
            }
            self.tables.push(Source {
                name: name.to_owned(),
                columns,
            });
        }
        for name in ["v", "w"] {
            let (query, columns) = self.query(1);
            made.push(format!(
                "CREATE VIEW {name}({}) AS {query}",
                columns.join(", ")
            ));
            self.tables.push(Source {
                name: name.to_owned(),
                columns,
            });
        }
        made
    }

    fn column(&mut self) -> String {
        // Mostly one of the query itself.
        let count = self.seen.len();
        if count == 0 {
            return self.value();
        }
        let last = self.rng.index(count).max(self.rng.index(count));
        let source = &self.seen[last];
        let column = self.rng.index(source.columns.len());
        format!("{}.{}", source.name, source.columns[column])
    }

    fn simple(&mut self) -> String {
        if self.rng.percent(75) {
            self.column()
        } else {
            self.value()
        }
    }

    /// A condition, or another value.
    fn expression(&mut self, depth: usize) -> String {
        let one = self.simple();
        let two = self.simple();
        match self.rng.below(if depth == 0 { 13 } else { 20 }) {
            0..=4 => format!("{one} = {two}"),
            5 | 6 => {
                let operator = self.one(&["<", "<=", ">", ">=", "<>", "IS", "IS NOT"]);
                format!("{one} {operator} {two}")
            }
            7 => format!("{one} {}", self.one(&["IS NULL", "NOT NULL"])),
            8 => format!("{one} IN ({two}, {}, {})", self.value(), self.simple()),
            9 => {
                let operator = self.one(&["=", "<", "<=", ">", ">=", "<>", "IS", "IS NOT"]);
                let (three, four) = (self.simple(), self.simple());
                format!("({one}, {two}) {operator} ({three}, {four})")
            }
            10 => {
                let (left, right) = (self.expression(0), self.expression(0));
                format!("({left} {} {right})", self.one(&["OR", "OR", "AND"]))
            }
            11 => format!("coalesce({one}, {two}) = {}", self.simple()),
            12 => format!("NOT ({})", self.expression(0)),
            13 | 14 => {
                let not = self.one(&["", "", "NOT "]);
                let (query, _) = self.inner(depth, Some(1));
                format!("{one} {not}IN ({query})")
            }
            15 => {
                let not = self.one(&["", "NOT "]);
                let (query, _) = self.inner(depth, Some(2));
                format!("({one}, {two}) {not}IN ({query})")
            }
            16 | 17 => {
                let not = self.one(&["", "", "NOT "]);
                let (query, _) = self.inner(depth, None);
                format!("{not}EXISTS ({query})")
            }
            18 => {
                let operator = self.one(&["=", "<", ">", "IS"]);
                format!("{one} {operator} {}", self.scalar(depth))
            }
            _ => {
                let (query, _) = self.inner(depth, Some(2));
                // Which row is the first must be clear.
                let first = if self.loose || query.contains(" ORDER BY ") {
                    let (one, two) = (self.simple(), self.simple());
                    format!("SELECT count(*), {two} WHERE {one} = {two}")
                } else {
                    format!("{query} ORDER BY 1, 2 LIMIT 1")
                };
                let operator = self.one(&["=", "<", "IS"]);
                format!("({one}, {two}) {operator} ({first})")
            }
        }
    }

    /// A query that gives one value.
    fn scalar(&mut self, depth: usize) -> String {
        let outside = self.seen.len();
        let from = self.from(depth - 1);
        // One of a column further out would belong to the query there, and what that says
        // without a row is not defined.
        let hidden: Vec<_> = self.seen.drain(..outside).collect();
        let column = self.column();
        self.seen.splice(0..0, hidden);
        let calls: &[&str] = if self.loose {
            &["count"]
        } else {
            &["count", "min", "max", "sum"]
        };
        let call = self.one(calls);
        let filter = self.filter(depth - 1);
        self.seen.truncate(outside);
        format!("(SELECT {call}({column}) FROM {from}{filter})")
    }

    fn filter(&mut self, depth: usize) -> String {
        let count = self.rng.below(3);
        if count == 0 {
            return String::new();
        }
        let all: Vec<_> = (0..count).map(|_| self.expression(depth)).collect();
        format!(" WHERE {}", all.join(" AND "))
    }

    /// Something to read from. It can be seen from then on.
    fn item(&mut self, depth: usize) -> String {
        let name = self.name();
        if depth > 0 && self.rng.percent(20) {
            let seen = std::mem::take(&mut self.seen);
            let (query, columns) = self.query(depth - 1);
            self.seen = seen;
            self.seen.push(Source {
                name: name.clone(),
                columns,
            });
            return format!("({query}) AS {name}");
        }
        self.table(name)
    }

    fn table(&mut self, name: String) -> String {
        let table = self.tables[self.rng.index(self.tables.len())].clone();
        self.seen.push(Source {
            name: name.clone(),
            columns: table.columns,
        });
        format!("{} AS {name}", table.name)
    }

    fn from(&mut self, depth: usize) -> String {
        let outside = self.seen.len();
        let mut from = self.item(depth);
        let more = [0, 0, 1, 1, 1, 2, 2, 3][self.rng.index(8)];
        for _ in 0..more {
            let join = self.one(&[
                ", ",
                " JOIN ",
                " JOIN ",
                " CROSS JOIN ",
                " LEFT JOIN ",
                " LEFT JOIN ",
                " LEFT JOIN ",
                " RIGHT JOIN ",
                " FULL JOIN ",
            ]);
            let before = self.seen.len();
            let item = if self.rng.percent(12) {
                let one = self.item(depth);
                let inner = self.one(&["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]);
                let two = self.item(depth);
                // It sees only what is in the brackets.
                let on = self.on(before, depth);
                format!("({one} {inner} {two} ON {on})")
            } else {
                self.item(depth)
            };
            let shared = self.shared(outside, before);
            from = match shared {
                Some(column) if self.rng.percent(20) && join != ", " => {
                    format!("{from}{join}{item} USING ({column})")
                }
                // Only what is there once can be shared.
                _ if before - outside == 1
                    && self.rng.percent(6)
                    && join != ", "
                    && join != " CROSS JOIN " =>
                {
                    format!("{from} NATURAL{join}{item}")
                }
                _ if join == ", " || self.rng.percent(8) => format!("{from}{join}{item}"),
                _ => format!("{from}{join}{item} ON {}", self.on(outside, depth)),
            };
        }
        from
    }

    /// A column that the item just added has, and exactly one before it.
    fn shared(&mut self, outside: usize, before: usize) -> Option<String> {
        let (left, right) = self.seen[outside..].split_at(before - outside);
        let [right] = right else { return None };
        let mut found = right.columns.iter().filter(|column| {
            let has = left.iter().filter(|source| source.columns.contains(column));
            has.count() == 1
        });
        found.next().cloned()
    }

    fn on(&mut self, from: usize, depth: usize) -> String {
        let hidden: Vec<_> = self.seen.drain(..from).collect();
        let depth = if self.rng.percent(15) { depth } else { 0 };
        let mut on = self.expression(depth);
        if self.rng.percent(30) {
            on += &format!(" AND {}", self.expression(0));
        }
        self.seen.splice(0..0, hidden);
        on
    }

    /// A query that sees what is around it.
    fn inner(&mut self, depth: usize, width: Option<usize>) -> (String, usize) {
        let outside = self.seen.len();
        let from = self.from(depth - 1);
        let width = width.unwrap_or(1);
        let columns: Vec<_> = (0..width).map(|_| self.simple()).collect();
        let filter = self.filter(depth - 1);
        self.seen.truncate(outside);
        let columns = columns.join(", ");
        let mut query = format!("SELECT {columns} FROM {from}{filter}");
        if !self.loose && self.rng.percent(12) {
            let order = if width == 1 { "1" } else { "1, 2" };
            query += &format!(" ORDER BY {order} LIMIT {}", self.rng.below(4));
        } else if !self.loose && self.rng.percent(10) {
            let table = self.tables[self.rng.index(4)].clone();
            let way = self.one(&["UNION", "UNION ALL", "EXCEPT", "INTERSECT"]);
            let columns = table.columns[..width].join(", ");
            query += &format!(" {way} SELECT {columns} FROM {}", table.name);
        }
        (query, width)
    }

    /// A query with nothing around it, and the names of its columns.
    fn query(&mut self, depth: usize) -> (String, Vec<String>) {
        let width = 1 + self.rng.index(3);
        let names: Vec<_> = (0..width).map(|place| format!("x{place}")).collect();
        let compound = !self.loose && self.rng.percent(15);
        let mut query = self.core(depth, &names, compound);
        if compound {
            for _ in 0..=self.rng.below(2) {
                let way = self.one(&["UNION", "UNION ALL", "EXCEPT", "INTERSECT"]);
                let other = if self.rng.percent(20) {
                    let row: Vec<_> = (0..width).map(|_| self.value()).collect();
                    format!("VALUES ({})", row.join(", "))
                } else {
                    self.core(depth, &names, compound)
                };
                query += &format!(" {way} {other}");
            }
        }
        (query, names)
    }

    /// One part of a query. If it is one of several, its columns have no affinity: which
    /// one the whole has is not defined if they differ.
    fn core(&mut self, depth: usize, names: &[String], compound: bool) -> String {
        let from = self.from(depth);
        let filter = self.filter(depth);
        let kind = self.rng.below(10);
        let mut keys = Vec::new();
        let mut columns = Vec::new();
        for name in names {
            let column = if kind == 0 && !self.loose {
                if self.rng.percent(50) || depth == 0 {
                    keys.push(self.column());
                    keys[keys.len() - 1].clone()
                } else {
                    let column = self.column();
                    format!("{}({column})", self.one(&["count", "min", "max", "sum"]))
                }
            } else {
                match self.rng.below(10) {
                    0 if depth > 0 => self.scalar(depth),
                    1 => self.expression(depth),
                    2 => {
                        let (one, two) = (self.simple(), self.simple());
                        format!("coalesce({one}, {two})")
                    }
                    _ => self.simple(),
                }
            };
            columns.push(if compound {
                format!("+({column}) AS {name}")
            } else {
                format!("{column} AS {name}")
            });
        }
        self.seen.clear();
        let distinct = if kind == 1 && !self.loose {
            "DISTINCT "
        } else {
            ""
        };
        let mut query = format!(
            "SELECT {distinct}{} FROM {from}{filter}",
            columns.join(", ")
        );
        if !keys.is_empty() {
            query += &format!(" GROUP BY {}", keys.join(", "));
        }
        query
    }

    /// A query, and what is defined about its result.
    pub fn statement(&mut self) -> (String, Defined) {
        let tables = self.tables.len();
        let mut with = Vec::new();
        if self.rng.percent(20) {
            let name = self.name();
            let (query, columns) = self.query(1);
            let how = self.one(&["", "", "MATERIALIZED ", "NOT MATERIALIZED "]);
            with.push(format!("{name}({}) AS {how}({query})", columns.join(", ")));
            self.tables.push(Source { name, columns });
        }
        if self.rng.percent(12) {
            let name = self.name();
            let table = self.tables[self.rng.index(4)].clone();
            let (first, second) = (&table.columns[0], &table.columns[1]);
            let table = &table.name;
            // Of equal values that differ, `UNION` keeps the first it comes to, and columns
            // of different affinities are read as either.
            let (all, plus) = if self.loose {
                ("UNION ALL", "+")
            } else {
                (self.one(&["UNION ALL", "UNION"]), "")
            };
            let join = self.one(&[",", "JOIN", "LEFT JOIN"]);
            let order = self.one(&["", "", " ORDER BY 1, 2", " ORDER BY 2 DESC, 1 LIMIT 7"]);
            let order = if self.loose { "" } else { order };
            with.push(format!(
                "{name}(x, y) AS (SELECT {plus}{first}, 0 FROM {table} {all} \
                 SELECT {plus}z.{second}, y + 1 FROM {name} {join} {table} AS z \
                 WHERE x = z.{first} AND y < 3{order})"
            ));
            self.tables.push(Source {
                name,
                columns: vec!["x".to_owned(), "y".to_owned()],
            });
        }
        let (mut query, columns) = self.query(2);
        let mut defined = Defined::Rows;
        if !self.loose && self.rng.percent(35) {
            let order: Vec<_> = (1..=columns.len())
                .map(|place| place.to_string() + self.one(&["", " DESC"]))
                .collect();
            query += &format!(" ORDER BY {}", order.join(", "));
            if self.rng.percent(50) {
                query += &format!(" LIMIT {} OFFSET {}", self.rng.below(9), self.rng.below(3));
            }
            defined = Defined::Order;
        } else if self.rng.percent(4) {
            let from = self.from(1);
            self.seen.clear();
            query = format!("SELECT * FROM {from}");
        }
        self.tables.truncate(tables);
        if !with.is_empty() {
            query = format!("WITH {} {query}", with.join(", "));
        }
        (query, defined)
    }
}
