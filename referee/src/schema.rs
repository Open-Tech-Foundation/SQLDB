//! Our reading of a schema beside what SQLite's pragmas say about it.

use std::path::Path;

use otf_sqldb_engine::{Affinity, Indexed, Limits, Origin, Schema, Table, TableKind};
use otf_sqldb_format::PageNumber;
use otf_sqldb_sim::Rng;
use otf_sqldb_storage::{MemoryStorage, Reader, Role, Storage};
use otf_sqldb_syntax::{Action, Options};
use rusqlite::types::Value;
use rusqlite::{Connection, params};

type Row = Vec<Value>;

fn select(connection: &Connection, sql: &str, name: &str) -> Result<Vec<Row>, String> {
    let read = || {
        let mut statement = connection.prepare(sql)?;
        let columns = statement.column_count();
        let given = [name];
        let parameters = &given[..statement.parameter_count()];
        let rows = statement.query_map(rusqlite::params_from_iter(parameters), |row| {
            (0..columns).map(|column| row.get(column)).collect()
        })?;
        rows.collect::<rusqlite::Result<_>>()
    };
    read().map_err(|error| format!("{sql}: {error}"))
}

fn same(what: &str, mut ours: Vec<Row>, mut theirs: Vec<Row>) -> Result<(), String> {
    for rows in [&mut ours, &mut theirs] {
        rows.sort_by_cached_key(|row| format!("{row:?}"));
    }
    if ours == theirs {
        return Ok(());
    }
    let only = |some: &[Row], others: &[Row]| {
        let rows = some.iter().filter(|row| !others.contains(row));
        rows.map(|row| format!("{row:?}")).collect::<Vec<_>>()
    };
    Err(format!(
        "{what}: only we have {:?}, only SQLite {:?}",
        only(&ours, &theirs),
        only(&theirs, &ours)
    ))
}

fn text(text: impl AsRef<str>) -> Value {
    Value::Text(text.as_ref().to_owned())
}

fn number(number: usize) -> Value {
    Value::Integer(i64::try_from(number).unwrap_or(i64::MAX))
}

/// Compares all that SQLite tells about a schema.
///
/// # Errors
///
/// What differs.
pub fn compare(connection: &Connection, schema: &Schema) -> Result<(), String> {
    let ours = schema
        .tables()
        .map(|table| {
            let kind = match table.kind {
                TableKind::Stored { .. } => "table",
                TableKind::Virtual { .. } => "virtual",
            };
            let flags = [table.without_rowid(), table.strict()].map(usize::from);
            vec![
                text(&table.name),
                text(kind),
                number(flags[0]),
                number(flags[1]),
            ]
        })
        .chain(
            schema
                .views()
                .map(|view| vec![text(&view.name), text("view"), number(0), number(0)]),
        );
    let sql = "SELECT name, replace(type, 'shadow', 'table'), wr, strict
               FROM pragma_table_list WHERE schema = 'main'";
    same("tables", ours.collect(), select(connection, sql, "")?)?;
    // Turso writes this column in lower case, whatever the SQL says, and no
    // pragma tells what the SQL says.
    let ours = schema.triggers();
    let ours = ours.map(|trigger| vec![text(trigger.name.to_ascii_lowercase())]);
    let sql = "SELECT lower(name) FROM sqlite_schema WHERE type = 'trigger'";
    same("triggers", ours.collect(), select(connection, sql, "")?)?;
    for table in schema.tables() {
        if matches!(table.kind, TableKind::Stored { .. }) {
            stored(connection, table)?;
        }
    }
    Ok(())
}

fn stored(connection: &Connection, table: &Table) -> Result<(), String> {
    let name = &*table.name;
    let key = table.primary_key();
    let columns = table.columns.iter().enumerate().map(|(place, column)| {
        let hidden = column
            .generated
            .as_ref()
            .map_or(0, |how| 2 + usize::from(how.stored));
        let default = column.default.as_ref();
        let default = default.map(|value| text(table.definition.text(value)));
        let in_key = key.iter().position(|column| *column == place);
        vec![
            number(place),
            text(&column.name),
            text(&column.type_name),
            number(usize::from(column.not_null)),
            default.unwrap_or(Value::Null),
            number(in_key.map_or(0, |at| at + 1)),
            number(hidden),
        ]
    });
    let sql = "SELECT * FROM pragma_table_xinfo(?1)";
    let what = format!("columns of {name}");
    same(&what, columns.collect(), select(connection, sql, name)?)?;

    for (place, column) in table.columns.iter().enumerate() {
        let theirs = connection
            .column_metadata(None::<&str>, name, &*column.name)
            .map_err(|error| error.to_string())?;
        let collation = theirs
            .1
            .as_ref()
            .map(|name| name.to_string_lossy().into_owned());
        let ours = column.collation.as_deref().unwrap_or("BINARY");
        let autoincrement = table.autoincrement && table.rowid_column == Some(place);
        if collation.as_deref() != Some(ours) || theirs.4 != autoincrement {
            return Err(format!("{name}.{}: {ours}, {theirs:?}", column.name));
        }
    }

    let indexes = table.indexes.iter().map(|index| {
        let origin = match index.origin {
            Origin::CreateIndex => "c",
            Origin::Unique => "u",
            Origin::PrimaryKey => "pk",
        };
        vec![
            text(&index.name),
            number(usize::from(index.unique)),
            text(origin),
            number(usize::from(index.filter.is_some())),
        ]
    });
    let sql = "SELECT name, \"unique\", origin, partial FROM pragma_index_list(?1)";
    let what = format!("indexes of {name}");
    same(&what, indexes.collect(), select(connection, sql, name)?)?;
    for index in &table.indexes {
        let parts = index.parts.iter().enumerate().map(|(place, part)| {
            let column = match part.value {
                Indexed::Column(column) => number(column),
                Indexed::Rowid => Value::Integer(-1),
                Indexed::Expr(_) => Value::Integer(-2),
            };
            vec![
                number(place),
                column,
                number(usize::from(part.descending)),
                text(part.collation.as_deref().unwrap_or("BINARY")),
                number(usize::from(place < index.key)),
            ]
        });
        let sql = "SELECT seqno, cid, \"desc\", coll, key FROM pragma_index_xinfo(?1)";
        let theirs = select(connection, sql, &index.name)?;
        same(&format!("parts of {}", index.name), parts.collect(), theirs)?;
    }

    let mut keys = Vec::new();
    // SQLite counts from the last.
    for (id, key) in table.foreign_keys.iter().rev().enumerate() {
        for (place, column) in key.columns.iter().enumerate() {
            keys.push(vec![
                number(id),
                number(place),
                text(&key.table),
                text(&table.columns[*column].name),
                key.references.get(place).map_or(Value::Null, text),
                text(action(key.on_update)),
                text(action(key.on_delete)),
            ]);
        }
    }
    let sql = "SELECT id, seq, \"table\", \"from\", \"to\", on_update, on_delete
               FROM pragma_foreign_key_list(?1)";
    let what = format!("foreign keys of {name}");
    same(&what, keys, select(connection, sql, name)?)
}

fn action(action: Action) -> &'static str {
    match action {
        Action::SetNull => "SET NULL",
        Action::SetDefault => "SET DEFAULT",
        Action::Cascade => "CASCADE",
        Action::Restrict => "RESTRICT",
        Action::NoAction => "NO ACTION",
    }
}

/// Reads the schema of a database in memory. `None` when it is empty.
///
/// # Errors
///
/// Those of the reader and the schema, as text.
pub fn read(reader: &Reader<MemoryStorage>) -> Result<Schema, String> {
    let format = reader.header().schema_format;
    Schema::read(reader, format, Limits::default(), &Options::default())
        .map_err(|error| error.to_string())
}

/// A random table called `n` with its indexes.
#[must_use]
pub fn definitions(rng: &mut Rng) -> Vec<String> {
    let one = |rng: &mut Rng, of: &[&str]| of[rng.index(of.len())].to_owned();
    let names = ["a", "b", "\"c d\"", "[e]", "Ab"];
    let columns = 1 + rng.index(names.len());
    let conflict = |rng: &mut Rng| {
        if rng.percent(80) {
            return String::new();
        }
        let of = ["ABORT", "FAIL", "IGNORE", "REPLACE", "ROLLBACK"];
        format!(" ON CONFLICT {}", one(rng, &of))
    };
    let collate = |rng: &mut Rng| {
        let of = ["NOCASE", "rtrim", "binary", "\"NoCase\""];
        format!(" COLLATE {}", one(rng, &of))
    };
    let column_name = |rng: &mut Rng| {
        if rng.percent(3) {
            one(rng, &["zz", "rowid", "\"x y\"", "'a'", "B", "true"])
        } else {
            names[rng.index(columns)].to_owned()
        }
    };
    let reference = |rng: &mut Rng, columns: usize| {
        let mut sql = format!(" REFERENCES {}", one(rng, &["n", "other", "\"O t\""]));
        if rng.percent(60) {
            let count = if rng.percent(5) { columns + 1 } else { columns };
            let list: Vec<_> = (0..count).map(|_| column_name(rng)).collect();
            sql += &format!("({})", list.join(", "));
        }
        for event in ["DELETE", "UPDATE"] {
            if rng.percent(30) {
                let of = [
                    "SET NULL",
                    "SET DEFAULT",
                    "CASCADE",
                    "RESTRICT",
                    "NO ACTION",
                ];
                sql += &format!(" ON {event} {}", one(rng, &of));
            }
        }
        if rng.percent(20) {
            let of = ["", "NOT "];
            let when = one(rng, &["", " INITIALLY DEFERRED", " INITIALLY IMMEDIATE"]);
            sql += &format!(" {}DEFERRABLE{when}", one(rng, &of));
        }
        sql
    };
    let list = |rng: &mut Rng, expressions: bool| {
        let count = 1 + rng.index(3);
        let terms = (0..count).map(|_| {
            let mut term = if expressions && rng.percent(20) {
                one(rng, &["a + 1", "abs(a)", "(a)", "a || 'x'", "1"])
            } else {
                column_name(rng)
            };
            while rng.percent(20) {
                term += &collate(rng);
            }
            let order = one(rng, &["", "", "", " ASC", " DESC", " DESC"]);
            let nulls = ["", " NULLS FIRST", " NULLS LAST"];
            let nulls = nulls[rng.index(60).saturating_sub(57)];
            term + &order + nulls
        });
        format!("({})", terms.collect::<Vec<_>>().join(", "))
    };
    let mut parts = Vec::new();
    for name in names.iter().take(columns) {
        let mut sql = (*name).to_owned();
        sql += &one(
            rng,
            &[
                "",
                " INT",
                " INTEGER",
                " integer",
                " INTEGER",
                " TEXT",
                " BLOB",
                " REAL",
                " any",
                " varchar(10)",
                " \"INTEGER\"",
                " \"my\" type",
                " 'text'",
                " double  precision",
                " [in t] x",
                " decimal(10, 5)",
                " \"a\"\"b\"",
                " blob clob",
                " floating point",
            ],
        );
        while rng.percent(35) {
            sql += &match rng.index(12) {
                0 | 1 => {
                    let order = one(rng, &["", "", " ASC", " DESC"]);
                    let conflict = conflict(rng);
                    let auto = if rng.percent(20) {
                        " AUTOINCREMENT"
                    } else {
                        ""
                    };
                    format!(" PRIMARY KEY{order}{conflict}{auto}")
                }
                2 => format!(" NOT NULL{}", conflict(rng)),
                3 | 4 => format!(" UNIQUE{}", conflict(rng)),
                5 | 6 => collate(rng),
                7 => {
                    let of = [
                        "1",
                        "-1.50",
                        "+2",
                        "'x'",
                        "word",
                        "\"q\"",
                        "true",
                        "(1 + 2)",
                        "NULL",
                        "( 'a' || abs(-3) )",
                        "current_time",
                        "(a)",
                        "x'00'",
                        "(\"q\")",
                        "(true)",
                        "(CASE WHEN 1 THEN 2 END)",
                        "(1 IN (1, 2))",
                        "(SELECT 1)",
                    ];
                    format!(" DEFAULT {}", one(rng, &of))
                }
                8 => reference(rng, 1),
                9 => {
                    let of = ["", " STORED", " virtual", " \"stored\"", " other"];
                    format!(" AS (1 + 2){}", one(rng, &of))
                }
                10 => " NULL".to_owned(),
                _ => " CONSTRAINT x CHECK (1)".to_owned(),
            };
        }
        parts.push(sql);
    }
    while rng.percent(35) {
        parts.push(match rng.index(6) {
            0 | 1 => format!("PRIMARY KEY {}{}", list(rng, false), conflict(rng)),
            2 | 3 => format!("UNIQUE {}{}", list(rng, false), conflict(rng)),
            4 => "CHECK (a > 1)".to_owned(),
            _ => {
                let count = 1 + rng.index(2);
                let from: Vec<_> = (0..count).map(|_| column_name(rng)).collect();
                format!("FOREIGN KEY ({}){}", from.join(", "), reference(rng, count))
            }
        });
    }
    let end = one(
        rng,
        &[
            "",
            "",
            "",
            " STRICT",
            " WITHOUT ROWID",
            " STRICT, WITHOUT ROWID",
        ],
    );
    let mut all = vec![format!("CREATE TABLE n({}){end}", parts.join(", "))];
    for name in ["i", "\"J k\""] {
        if rng.percent(50) {
            let unique = one(rng, &["", "UNIQUE "]);
            let filter = one(rng, &["", "", " WHERE a > 1"]);
            let list = list(rng, true);
            all.push(format!("CREATE {unique}INDEX {name} ON n{list}{filter}"));
        }
    }
    all
}

/// A database file, as SQLDB reads it.
pub(crate) fn open(path: &Path) -> Result<Reader<MemoryStorage>, String> {
    let storage = MemoryStorage::new();
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let written = storage.write(Role::Database, 0, &bytes);
    written.map_err(|error| error.to_string())?;
    let reader = Reader::open(storage).map_err(|error| error.to_string())?;
    reader.ok_or_else(|| "an empty file".to_owned())
}

pub(crate) fn load(path: &Path) -> Result<Schema, String> {
    read(&open(path)?)
}

/// Makes random tables on SQLite and compares how they are read. What SQLite
/// refuses to make is written into a schema all the same, and we must refuse to
/// read it. Returns how many were made, and refused.
///
/// # Errors
///
/// The first difference, with the statements.
pub fn random(directory: &Path, seeds: std::ops::Range<u64>) -> Result<[usize; 2], String> {
    let mut counts = [0, 0];
    let path = directory.join("schema.db");
    for seed in seeds {
        let mut rng = Rng::new(seed);
        let _ = std::fs::remove_file(&path);
        let told = |error: rusqlite::Error| error.to_string();
        let connection = Connection::open(&path).map_err(told)?;
        let old = rng.percent(15);
        connection
            .set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_LEGACY_FILE_FORMAT,
                old,
            )
            .map_err(told)?;
        connection
            .execute_batch(
                "PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; CREATE TABLE spare(x)",
            )
            .map_err(told)?;
        let statements = definitions(&mut rng);
        let context = |what: String| format!("seed {seed}: {}\n{what}", statements.join(";\n"));
        for (place, sql) in statements.iter().enumerate() {
            let Err(error) = connection.execute_batch(sql) else {
                counts[0] += 1;
                continue;
            };
            counts[1] += 1;
            if place > 0 {
                // An index: the table it is of was made, or there is none.
                if connection
                    .query_row("SELECT 1 FROM n", [], |_| Ok(()))
                    .is_err()
                {
                    break;
                }
            }
            let kind = if place > 0 { "index" } else { "table" };
            let name = ["n", "i", "J k"][if place == 0 {
                0
            } else if sql.contains("J k") {
                2
            } else {
                1
            }];
            connection
                .execute_batch("PRAGMA writable_schema = ON")
                .map_err(told)?;
            connection
                .execute(
                    "INSERT INTO sqlite_schema SELECT ?1, ?2, 'n', rootpage, ?3
                     FROM sqlite_schema WHERE name = 'spare'",
                    params![kind, name, sql],
                )
                .map_err(told)?;
            let refused = load(&path);
            // Of what comes with a table that was not made: no findings.
            let beside = ["missing from the schema", "shares its root page"];
            let why = refused.as_ref().err();
            if why.is_none_or(|why| beside.iter().any(|text| why.contains(text))) {
                return Err(context(format!(
                    "SQLite refuses {sql}: {error}; we: {why:?}"
                )));
            }
            connection
                .execute_batch(
                    "DELETE FROM sqlite_schema WHERE rowid = (SELECT max(rowid) FROM sqlite_schema);
                     PRAGMA writable_schema = OFF",
                )
                .map_err(told)?;
        }
        let schema = load(&path).map_err(context)?;
        compare(&connection, &schema).map_err(context)?;
        affinities(&connection, &schema).map_err(context)?;
    }
    Ok(counts)
}

/// SQLite tells the affinity of a column by the type it has in a copy.
fn affinities(connection: &Connection, schema: &Schema) -> Result<(), String> {
    let Some(table) = schema.table("n") else {
        return Ok(());
    };
    let made = connection.execute_batch("CREATE TEMP TABLE copy AS SELECT * FROM main.n");
    made.map_err(|error| error.to_string())?;
    let sql = "SELECT type FROM pragma_table_info('copy')";
    let theirs = select(connection, sql, "")?;
    let ours = table.columns.iter().map(|column| {
        vec![text(match column.affinity {
            Affinity::Blob => "",
            Affinity::Text => "TEXT",
            Affinity::Numeric => "NUM",
            Affinity::Integer => "INT",
            Affinity::Real => "REAL",
        })]
    });
    let ours: Vec<Row> = ours.collect();
    if ours == theirs {
        Ok(())
    } else {
        Err(format!("affinities: ours {ours:?}, SQLite {theirs:?}"))
    }
}

/// Where the tables and indexes start, by name.
#[must_use]
pub fn roots(schema: &Schema) -> Vec<(String, PageNumber)> {
    let mut roots = Vec::new();
    for table in schema.tables() {
        roots.extend(table.root.map(|root| (table.name.to_string(), root)));
        for index in &table.indexes {
            if !(table.without_rowid() && index.origin == Origin::PrimaryKey) {
                roots.extend(index.root.map(|root| (index.name.to_string(), root)));
            }
        }
    }
    roots
}
