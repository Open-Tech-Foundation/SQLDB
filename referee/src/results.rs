//! The results of queries, beside SQLite's: random tables with awkward values, and
//! random queries of one of them.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use otf_sqldb_engine::{
    AllowAll, ErrorKind, OwnedValue, Planner, QueryLimits, RunLimits, Schema, compile_with, resolve,
};
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{MemoryStorage, Reader};
use otf_sqldb_syntax::{Options, parse};
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use rusqlite::types::{Value, ValueRef};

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

struct Writer {
    rng: Rng,
    /// The columns that a query can name.
    columns: Vec<String>,
    /// The indexes that `INDEXED BY` can name.
    indexes: Vec<String>,
    /// A few values that it uses more than others, so that conditions meet rows.
    common: Vec<String>,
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
        match self.rng.below(28) {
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
        if !keyed {
            self.columns.push("rowid".to_owned());
        }
        made
    }

    fn index(&mut self, number: u64, strict: bool) -> String {
        let mut parts = Vec::new();
        for _ in 0..=self.rng.below(3) {
            let part = if self.rng.percent(6) {
                self.expression(1).replace('?', "1")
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
        let filter = if self.rng.percent(8) {
            format!(" WHERE {}", self.expression(1).replace('?', "1"))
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
        let all: Vec<_> = (0..count).map(|_| self.condition()).collect();
        all.join(" AND ")
    }

    fn condition(&mut self) -> String {
        let mut column = self.column();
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

    fn query(&mut self) -> String {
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
                core += &format!("VALUES ({}), ({})", row(self), row(self));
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
            0 => self.expression(1),
            1 => "-1".to_owned(),
            2 => "'2'".to_owned(),
            _ => self.rng.below(9).to_string(),
        }
    }
}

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
    /// The table with the query, and what differs.
    pub findings: Vec<(String, String)>,
}

/// A row, each value written out with its type.
type Row = Vec<String>;

fn text(bytes: &[u8]) -> String {
    bytes.escape_ascii().to_string()
}

fn ours(value: &OwnedValue) -> String {
    match value {
        OwnedValue::Null => "NULL".to_owned(),
        OwnedValue::Integer(value) => value.to_string(),
        OwnedValue::Real(value) => format!("{value:?} real"),
        OwnedValue::Text(bytes) => format!("'{}'", text(bytes)),
        OwnedValue::Blob(bytes) => format!("x'{}'", text(bytes)),
    }
}

fn theirs(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => "NULL".to_owned(),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => format!("{value:?} real"),
        ValueRef::Text(bytes) => format!("'{}'", text(bytes)),
        ValueRef::Blob(bytes) => format!("x'{}'", text(bytes)),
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
    reader: Reader<MemoryStorage>,
    schema: Schema,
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
        let connection = Connection::open(&path).map_err(|error| error.to_string())?;
        let set = |sql: &str| connection.execute_batch(sql);
        set("PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY; BEGIN")
            .map_err(|error| error.to_string())?;
        for sql in made {
            let _ = set(sql);
        }
        set("COMMIT").map_err(|error| error.to_string())?;
        connection
            .set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)
            .map_err(|error| error.to_string())?;
        let reader = schema::open(&path)?;
        let schema = schema::read(&reader)?;
        Ok(Self {
            connection,
            reader,
            schema,
        })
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
        let mut running = program.run(&self.reader, &given, RunLimits::default(), None);
        let mut rows = Vec::new();
        while let Some(row) = running.next()? {
            rows.push(row.map(ours).collect());
        }
        Ok((rows, searched))
    }

    fn their_rows(&self, sql: &str) -> rusqlite::Result<Vec<Row>> {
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
    pub fn compare(&self, sql: &str, summary: &mut Summary) -> Result<(), String> {
        summary.queries += 1;
        let theirs = self.their_rows(sql);
        for lookups in [true, false] {
            let ours = self.our_rows(sql, Planner { lookups });
            if let Err(error) = &ours
                && matches!(error.kind, ErrorKind::Unsupported(_))
            {
                summary.unsupported += 1;
                return Ok(());
            }
            let ours = match (ours, &theirs) {
                (Ok(ours), Ok(_)) => ours,
                (Err(_), Err(_)) => return Ok(()),
                (Err(ours), Ok(_)) => return Err(format!("we say: {ours}")),
                (Ok(_), Err(theirs)) => return Err(format!("SQLite says: {theirs}")),
            };
            if lookups {
                summary.answered += 1;
                summary.rows += ours.0.len() as u64;
                summary.searched += u64::from(ours.1);
            }
            let theirs = theirs.as_ref().map_err(ToString::to_string)?;
            let how = if ours.1 { "a lookup" } else { "a scan" };
            self.same(sql, ours.0, theirs)
                .map_err(|what| format!("by {how}: {what}"))?;
        }
        Ok(())
    }

    /// Whether two results are the same, but for an order that nothing defines.
    fn same(&self, sql: &str, mut ours: Vec<Row>, theirs: &[Row]) -> Result<(), String> {
        if ours == theirs {
            return Ok(());
        }
        let mut theirs = theirs.to_vec();
        let count = (ours.len(), theirs.len());
        ours.sort();
        if let Some(limit) = sql.rfind(" LIMIT ")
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
        indexes: Vec::new(),
        common: Vec::new(),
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
        if let Err(what) = table.compare(&query, &mut summary) {
            differ.push((query, what));
        }
    }
    drop(table);
    for (query, mut what) in differ {
        // Without the rows that do not matter.
        let mut made = made.clone();
        for place in (1..made.len()).rev() {
            let left_out = made.remove(place);
            let again = Table::new(directory, &made)
                .map(|table| table.compare(&query, &mut Summary::default()));
            match again {
                Ok(Err(still)) => what = still,
                _ => made.insert(place, left_out),
            }
        }
        let sql = format!("{};\n{query}", made.join(";\n"));
        summary.findings.push((sql, what));
    }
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
    let (queries, made): (Vec<_>, Vec<_>) =
        lines.partition(|line| line.starts_with("SELECT") || line.starts_with("VALUES"));
    let made: Vec<_> = made.into_iter().map(str::to_owned).collect();
    let table = Table::new(directory, &made)?;
    let mut summary = Summary::default();
    for query in queries {
        if let Err(what) = table.compare(query, &mut summary) {
            summary.findings.push((query.to_owned(), what));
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
            let found = round(&directory, next.fetch_add(1, Ordering::Relaxed))?;
            let mut all = all.lock().unwrap();
            all.queries += found.queries;
            all.answered += found.answered;
            all.rows += found.rows;
            all.searched += found.searched;
            all.unsupported += found.unsupported;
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
         lookup, {} not supported \
         yet, {} differences.",
        summary.queries,
        summary.answered,
        summary.rows,
        summary.searched,
        summary.unsupported,
        summary.findings.len()
    );
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(sql, _)| sql.lines().last().map_or(0, str::len));
    for (sql, what) in findings.iter().take(20) {
        text += &format!("\n\n{sql}\n  {what}");
    }
    text
}
