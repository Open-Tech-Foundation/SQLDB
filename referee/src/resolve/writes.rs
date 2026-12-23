//! Random statements that write, and random schemas for them: triggers, checks,
//! defaults, generated columns and indexes.

use super::Writer;

/// What only statements that write need, for the chosen ones.
pub(super) const SCHEMA: &str = "
    CREATE TABLE g(id INTEGER PRIMARY KEY, a INT DEFAULT 5 CHECK (a > 0),
        b TEXT DEFAULT (lower('X')) UNIQUE, c AS (a + 1), d TEXT AS (c || b) STORED,
        UNIQUE (id, a), CHECK (g.a < id OR rowid IS NULL));
    CREATE UNIQUE INDEX gab ON g(a, b COLLATE nocase);
    CREATE UNIQUE INDEX gl ON g(lower(b)) WHERE a > 1;
    CREATE UNIQUE INDEX tb ON t(b, c);
    CREATE TABLE log(what, n);
    CREATE TABLE f(a, b, c);
    CREATE TRIGGER fi AFTER INSERT ON f WHEN new.a > 1 BEGIN
        INSERT INTO log VALUES (new.a, new.rowid);
        UPDATE f SET b = new.c FROM log WHERE f.a = n AND log.what = new.b;
    END;
    CREATE TRIGGER fu BEFORE UPDATE OF a, c ON f BEGIN
        SELECT RAISE(ABORT, 'no') FROM u WHERE u.a = old.a AND new.b = d;
        DELETE FROM f WHERE a = old.a;
    END;
    CREATE TRIGGER fd AFTER DELETE ON f BEGIN
        INSERT INTO f(a) SELECT old.a FROM v WHERE 1 ON CONFLICT DO NOTHING;
    END;
    CREATE TRIGGER vi INSTEAD OF INSERT ON v BEGIN
        INSERT INTO t(a, b) VALUES (new.a, new.z);
    END;
    CREATE TRIGGER vu INSTEAD OF UPDATE ON v BEGIN
        UPDATE t SET b = new.z WHERE a = old.a;
    END;
    CREATE TABLE q(a, b);
    CREATE TRIGGER qi AFTER INSERT ON q BEGIN SELECT old.a; END;
    CREATE TRIGGER qu AFTER UPDATE OF b ON q BEGIN SELECT nosuch FROM t; END;
    CREATE TRIGGER qd AFTER DELETE ON q BEGIN SELECT new.a; END;";

/// The tables, the columns that can be given values, and the others.
const TABLES: &[(&str, &[&str], &[&str])] = &[
    ("t", &["a", "b", "c"], &["rowid"]),
    ("u", &["a", "d", "b"], &["oid"]),
    ("p", &["id", "a", "e"], &["rowid"]),
    ("w", &["k", "a"], &[]),
    ("g", &["id", "a", "b"], &["c", "d", "rowid"]),
    ("f", &["a", "b", "c"], &["rowid"]),
    ("log", &["what", "n"], &["rowid"]),
    ("v", &["a", "z", "a + 1"], &[]),
    ("r", &["a", "b"], &["c", "d", "rowid"]),
    ("r", &["a", "b"], &["c", "d", "rowid"]),
];

impl Writer<'_> {
    /// Objects to add to a schema. SQLite says which of them make sense.
    pub(super) fn objects(&mut self) -> Vec<String> {
        let mut all = Vec::new();
        self.names
            .push(vec!["a".into(), "b".into(), "c".into(), "r.a".into()]);
        self.calls = false;
        let generated = self.expression(2);
        self.names = vec![vec!["a".into(), "b".into(), "d".into(), "rowid".into()]];
        let (other, check) = (self.expression(2), self.expression(2));
        let mut text = format!("CREATE TABLE r(a INT, b TEXT, c AS ({other}), d AS ({generated})");
        if self.rng.percent(50) {
            text += &format!(", CHECK ({check})");
        }
        all.push(text + ")");
        // If that one was refused.
        all.push("CREATE TABLE r(a INT UNIQUE, b TEXT DEFAULT 'x', c AS (a), d AS (c))".into());
        for name in ["r1", "r2"] {
            self.names = vec![vec!["a".into(), "b".into(), "c".into()]];
            let one = self.expression(1);
            let filter = if self.rng.percent(30) {
                format!(" WHERE {}", self.expression(1))
            } else {
                String::new()
            };
            let two = self.one(&["", ", b", ", a DESC", ", b COLLATE nocase"]);
            all.push(format!(
                "CREATE UNIQUE INDEX {name} ON r({one}{two}){filter}"
            ));
        }
        for number in 0..4 {
            all.push(self.trigger(number));
        }
        self.names.clear();
        all
    }

    fn trigger(&mut self, number: usize) -> String {
        let (table, given, others) = TABLES[self.rng.index(TABLES.len())];
        let event = self.one(&["INSERT", "UPDATE", "DELETE"]);
        let mut rows = Vec::new();
        for column in given
            .iter()
            .chain(others)
            .filter(|name| !name.contains(' '))
        {
            for (row, not) in [("new", "DELETE"), ("old", "INSERT")] {
                if event != not || self.rng.percent(2) {
                    rows.push(format!("{row}.{column}"));
                }
            }
        }
        self.names = vec![rows];
        self.calls = false;
        let of = if event == "UPDATE" && self.rng.percent(40) {
            format!(" OF {}", self.one(&["a", "b", "rowid", "id"]))
        } else {
            String::new()
        };
        let time = match table {
            "v" => "INSTEAD OF",
            _ => self.one(&["BEFORE", "AFTER", ""]),
        };
        let when = if self.rng.percent(30) {
            format!(" WHEN {}", self.expression(1))
        } else {
            String::new()
        };
        let mut steps = String::new();
        for _ in 0..=self.rng.index(2) {
            steps += &match self.rng.below(4) {
                // Without an order, which SQLite does not look at here.
                0 => format!("{}; ", self.core(1, 1)),
                1 => format!("SELECT RAISE(ABORT, 'x') WHERE {}; ", self.expression(1)),
                _ => format!("{}; ", self.write(true)),
            };
        }
        format!("CREATE TRIGGER x{number} {time} {event}{of} ON {table}{when} BEGIN {steps}END")
    }

    /// `INSERT`, `UPDATE` or `DELETE`. Those in a trigger cannot say as much.
    pub(super) fn write(&mut self, inside: bool) -> String {
        let (mut table, given, others) = TABLES[self.rng.index(TABLES.len())];
        if self.rng.percent(2) {
            table = self.one(&["nosuch", "sqlite_schema", "vv", "log", "q", "q"]);
        }
        let alias = if !inside && self.rng.percent(20) {
            self.one(&["x", "y", "excluded", "u"])
        } else {
            ""
        };
        let with = if !inside && self.rng.percent(8) {
            let query = self.query(0, 1);
            format!("WITH {} AS ({query}) ", self.one(&["c", "c", "t"]))
        } else {
            String::new()
        };
        let calls = std::mem::replace(&mut self.calls, false);
        let mut text = with;
        let main = if !inside && self.rng.percent(5) {
            "main."
        } else {
            ""
        };
        let name = if alias.is_empty() { table } else { alias };
        let mut own = Vec::new();
        for column in given
            .iter()
            .chain(others)
            .filter(|name| !name.contains(' '))
        {
            own.push(format!("{name}.{column}"));
            own.push((*column).to_owned());
        }
        let called = if alias.is_empty() {
            String::new()
        } else {
            format!(" AS {alias}")
        };
        match self.rng.below(3) {
            0 => {
                let or = self.one(&["", "", "", "OR REPLACE ", "OR IGNORE "]);
                text += &format!("INSERT {or}INTO {main}{table}{called}");
                text += &self.rows(given, inside);
                if table != "v" || self.rng.percent(5) {
                    // SQLite does not look at all of those in a trigger.
                    for _ in 0..if inside { 1 } else { 2 } {
                        if self.rng.percent(35) {
                            text += &self.upsert(given, &own, inside);
                        }
                    }
                }
            }
            1 => {
                let or = self.one(&["", "", "", "OR REPLACE ", "OR FAIL "]);
                self.names.push(own);
                let from = self.rng.percent(20).then(|| self.from(1));
                text += &format!("UPDATE {or}{main}{table}{called} SET {}", self.set(given));
                if let Some(from) = from {
                    text += &format!(" FROM {from}");
                }
                if self.rng.percent(60) {
                    text += &format!(" WHERE {}", self.expression(2));
                }
                self.names.pop();
            }
            _ => {
                text += &format!("DELETE FROM {main}{table}{called}");
                self.names.push(own);
                if self.rng.percent(80) {
                    text += &format!(" WHERE {}", self.expression(2));
                }
                self.names.pop();
            }
        }
        if !inside && self.rng.percent(30) {
            // Its columns go by the name of the table only.
            let columns = given
                .iter()
                .chain(others)
                .filter(|name| !name.contains(' '));
            let names = columns.flat_map(|one| [(*one).to_owned(), format!("{table}.{one}")]);
            self.names.push(names.collect());
            let columns = self.list(2, |writer| match writer.rng.below(20) {
                0..=3 => "*".to_owned(),
                4 => format!("{table}.*"),
                _ => {
                    let name = writer.one(&["", "", "", " AS x"]);
                    writer.expression(1) + name
                }
            });
            self.names.pop();
            text += &format!(" RETURNING {columns}");
        }
        self.calls = calls;
        text
    }

    fn rows(&mut self, given: &[&str], inside: bool) -> String {
        if !inside && self.rng.percent(4) {
            return " DEFAULT VALUES".into();
        }
        let mut width = given.len();
        let mut text = String::new();
        if self.rng.percent(50) {
            width = 1 + self.rng.index(3);
            let names: Vec<_> = (0..width).map(|_| self.target(given)).collect();
            text = format!("({})", names.join(", "));
        }
        if self.rng.percent(3) {
            width += 1;
        }
        if self.rng.percent(40) {
            // So that `ON` after it is not taken for that of a join.
            let query = self.query(1, width);
            let open = query.contains("FROM") && !query.contains(" WHERE ");
            return text + " " + &query + if open { " LIMIT 1" } else { "" };
        }
        let row: Vec<_> = (0..width).map(|_| self.expression(1)).collect();
        let row = row.join(", ");
        text + &match self.rng.below(4) {
            0 => format!(" VALUES ({row}), ({row})"),
            _ => format!(" VALUES ({row})"),
        }
    }

    fn target(&mut self, given: &[&str]) -> String {
        if self.rng.percent(6) {
            return self.one(&["rowid", "nosuch", "c", "oid", "d"]).to_owned();
        }
        let name = given[self.rng.index(given.len())];
        if name.contains(' ') {
            format!("\"{name}\"")
        } else {
            name.to_owned()
        }
    }

    fn set(&mut self, given: &[&str]) -> String {
        self.list(3, |writer| match writer.rng.below(8) {
            0 => format!(
                "({}, {}) = ({}, {})",
                writer.target(given),
                writer.target(given),
                writer.expression(1),
                writer.expression(1)
            ),
            1 => format!(
                "({}, {}) = ({})",
                writer.target(given),
                writer.target(given),
                writer.query(1, 2)
            ),
            2 => format!("({}) = {}", writer.target(given), writer.expression(1)),
            _ => format!("{} = {}", writer.target(given), writer.expression(2)),
        })
    }

    fn upsert(&mut self, given: &[&str], own: &[String], inside: bool) -> String {
        self.names.push(own.to_vec());
        let target = match self.rng.below(10) {
            0..=2 => String::new(),
            3 => "(a, b)".into(),
            4 => "(id)".into(),
            5 => "(b, c)".into(),
            6 => "(lower(b)) WHERE a > 1".into(),
            7 => "(b)".into(),
            8 => "(b COLLATE nocase, a)".into(),
            _ => format!("({})", self.expression(1)),
        };
        let unseen = inside && (target.is_empty() || target.ends_with("id)"));
        let text = if unseen || self.rng.percent(30) {
            format!(" ON CONFLICT{target} DO NOTHING")
        } else {
            let columns = given.iter().filter(|name| !name.contains(' '));
            let excluded: Vec<_> = columns.map(|name| format!("excluded.{name}")).collect();
            if let Some(names) = self.names.last_mut() {
                names.extend(excluded);
            }
            let filter = if self.rng.percent(30) {
                format!(" WHERE {}", self.expression(1))
            } else {
                String::new()
            };
            format!(
                " ON CONFLICT{target} DO UPDATE SET {}{filter}",
                self.set(given)
            )
        };
        self.names.pop();
        text
    }
}
