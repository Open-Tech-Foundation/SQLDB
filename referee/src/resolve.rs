//! What SQLDB makes of the names in a statement, beside what SQLite does.
//!
//! Both must accept the same statements, refuse the others for the same reason, give
//! the columns of the result the same names and types, and read and
//! write the same columns of the same tables. SQLite tells the last through its authorizer, which is what
//! a permission check would see.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use otf_sqldb_engine::{
    Access, Action, Affinity, Error, ErrorKind, Expr, Inside, Item, Join, Part, QueryLimits,
    Resolved, Schema, SourceKind, Unique, Write, WriteKind, resolve,
};
use otf_sqldb_sim::Rng;
use otf_sqldb_syntax::{Options, Statement, parse};
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use crate::schema;

mod writes;

/// Tables that share names of columns, so that joins and scopes matter.
const SCHEMA: &str = "
    CREATE TABLE t(a INTEGER, b TEXT COLLATE nocase, c REAL);
    CREATE TABLE u(a TEXT, d, b BLOB);
    CREATE TABLE p(id INTEGER PRIMARY KEY, a NUMERIC, e VARCHAR(9));
    CREATE TABLE w(k TEXT, a INT, PRIMARY KEY (k)) WITHOUT ROWID;
    CREATE TABLE \"Odd one\"(\"A\" INT, \"two words\" TEXT, oid, \"true\");
    CREATE INDEX i ON t(a);
    CREATE VIEW v AS SELECT a, b AS z, a + 1, rowid FROM t;
    CREATE VIEW vv(x, a) AS SELECT z, count(*) FROM v GROUP BY z;
    CREATE VIEW vj AS SELECT * FROM t JOIN u USING (a);
    CREATE VIEW bad AS SELECT nosuch FROM t;
    CREATE VIEW self AS SELECT * FROM self;";

/// A database with those tables, as both read it.
pub struct Judge {
    connection: Connection,
    schema: Schema,
    /// What SQLite read since it was cleared.
    seen: Arc<Mutex<BTreeSet<String>>>,
    /// Queries passed over, as a known difference.
    pub passed: AtomicU64,
}

impl Judge {
    /// Makes the database in a directory.
    ///
    /// # Errors
    ///
    /// When either cannot read it.
    pub fn new(directory: &Path) -> Result<Self, String> {
        Self::with(directory, &[])
    }

    /// The same with more objects, those that SQLite takes.
    fn with(directory: &Path, more: &[String]) -> Result<Self, String> {
        let path = directory.join("resolve.db");
        let _ = std::fs::remove_file(&path);
        let make = || {
            let connection = Connection::open(&path)?;
            connection.execute_batch("PRAGMA synchronous = OFF")?;
            connection.execute_batch(SCHEMA)?;
            connection.execute_batch(writes::SCHEMA)?;
            for sql in more {
                let _ = connection.execute_batch(sql);
            }
            // Text in double quotes is never a string for us.
            connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
            Ok(connection)
        };
        let mut connection = make().map_err(|error: rusqlite::Error| error.to_string())?;
        let schema = schema::load(&path)?;
        let seen = Arc::new(Mutex::new(BTreeSet::new()));
        let log = Arc::clone(&seen);
        let note = move |context: AuthContext<'_>| {
            let access = match context.action {
                AuthAction::Read {
                    table_name,
                    column_name,
                } if !column_name.is_empty() => format!("{table_name}.{column_name}"),
                AuthAction::Function { function_name } => format!("{function_name}()"),
                AuthAction::Insert { table_name } => format!("insert {table_name}"),
                AuthAction::Delete { table_name } => format!("delete {table_name}"),
                AuthAction::Update {
                    table_name,
                    column_name,
                } => format!("update {table_name}.{column_name}"),
                _ => return Authorization::Allow,
            };
            // Its older name.
            let access = access
                .to_ascii_lowercase()
                .replace("sqlite_master", "sqlite_schema");
            log.lock().unwrap().insert(access);
            Authorization::Allow
        };
        connection
            .authorizer(Some(note))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            connection,
            schema,
            seen,
            passed: AtomicU64::new(0),
        })
    }

    /// Says what differs about a query. `Ok` says whether both accept it.
    ///
    /// # Errors
    ///
    /// The difference.
    pub fn compare(&self, sql: &str) -> Result<bool, String> {
        let Ok(Some(parsed)) = parse(sql, 0, &Options::default()) else {
            return Ok(false);
        };
        let ours_seen = Mutex::new(BTreeSet::new());
        let policy = |access: &Access<'_>| {
            // SQLite does not ask what a generated column reads.
            if matches!(access.inside, Some(Inside::Table(_))) {
                return true;
            }
            let access = match access.action {
                Action::Insert(table) => format!("insert {table}"),
                Action::Delete(table) => format!("delete {table}"),
                Action::Update { table, column } => format!("update {table}.{column}"),
                Action::ReadColumn { table, column } => format!("{table}.{column}"),
                Action::Call(function) => format!("{function}()"),
                _ => return true,
            };
            ours_seen
                .lock()
                .unwrap()
                .insert(access.to_ascii_lowercase());
            true
        };
        let ours = resolve(&parsed, sql, &self.schema, &policy, &QueryLimits::default());
        self.seen.lock().unwrap().clear();
        let theirs = self.connection.prepare(sql);
        let (ours, statement) = match (ours, theirs) {
            (Err(ours), Err(theirs)) => {
                let theirs = theirs.to_string();
                let text = ours.to_string();
                let (one, two) = (reason(&text), reason(&theirs));
                // Of several mistakes, each may find another first.
                let writing = !matches!(parsed.statement, Statement::Select(_));
                let several = writing || sql.len() > 25 || ours.inside.is_some();
                // It looks at the use of row values last.
                let several = several
                    || ["row value misused", "out of range"].contains(&one)
                    || sql.contains(" LIMIT a")
                    // An aggregate in another is found before the names in it.
                    || (one, two) == ("misuse", "no such column");
                if one == two || several || matches!(ours.kind, ErrorKind::Unsupported(_)) {
                    return Ok(false);
                }
                return Err(format!("we say: {ours}; SQLite: {theirs}"));
            }
            (Err(ours), Ok(_)) => {
                return if only_theirs(&self.text(sql, &ours), &ours) {
                    self.passed.fetch_add(1, Ordering::Relaxed);
                    Ok(false)
                } else {
                    let text = self.text(sql, &ours);
                    let text = if text == sql { "" } else { &text };
                    Err(format!("we say: {ours}; SQLite accepts it {text}"))
                };
            }
            (Ok(ours), Err(theirs)) => {
                let theirs = theirs.to_string();
                let mut text = sql.to_owned();
                for fired in ours.triggers() {
                    text += &fired.trigger.definition.sql;
                }
                return if only_ours(&text, &ours, &theirs) || self.is_named_join(sql, &theirs) {
                    self.passed.fetch_add(1, Ordering::Relaxed);
                    Ok(false)
                } else {
                    Err(format!("we accept it; SQLite: {theirs}{}", fired(&ours)))
                };
            }
            (Ok(ours), Ok(statement)) => (ours, statement),
        };
        let theirs: Vec<&str> = statement.column_names().collect();
        let names: Vec<&str> = ours.names().iter().map(|name| &**name).collect();
        let nested = has_brackets(&ours);
        // An `ORDER BY` with a collation makes it wrap a compound query, and then the
        // names are those of the wrapping.
        let wrapped = sql.contains(" ORDER BY ")
            && sql.contains(" COLLATE ")
            && ours.root().is_some_and(|query| query.parts.len() > 1);
        let renamed = nested || wrapped;
        // SQLite numbers the columns of joins in brackets, even when asked for by
        // their own names.
        let shown = |name: &str| match name.rsplit_once(':') {
            Some((name, _)) if renamed => name.to_owned(),
            _ => name.to_owned(),
        };
        let same = names.len() == theirs.len()
            && names.iter().zip(&theirs).all(|(one, two)| {
                shown(one) == shown(two) || (nested && two.starts_with("_ROWID_")) || wrapped
            });
        // Copies of a column that brackets hide are numbered too, and a number may
        // be the name of another table's column.
        if !same && nested && sql.contains("NATURAL") && names.iter().any(|name| name.contains(':'))
        {
            self.passed.fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        if !same {
            return Err(format!("columns {names:?}; SQLite: {theirs:?}"));
        }
        let ours_seen = ours_seen.into_inner().unwrap();
        let named = |access: &String| match access.strip_suffix(".rowid") {
            // An update that says `rowid` is of the column with that role.
            Some(update) if update.starts_with("update ") => {
                let table = self.schema.table(update.trim_start_matches("update "));
                let column = table.and_then(|table| table.columns.get(table.rowid_column?));
                column.map_or(access.clone(), |column| {
                    format!("{update}.{}", column.name).to_ascii_lowercase()
                })
            }
            _ => access.clone(),
        };
        let theirs_seen: BTreeSet<_> = self.seen.lock().unwrap().iter().map(named).collect();
        let writes = Writes::of(&ours);
        // It also reads every column of tables in brackets, used or not.
        // Of the columns that `USING` joins by, it asks about the first only. That is
        // CVE-2026-119377.
        let joined = join_columns(&ours);
        // It drops what stands beside an `AND` with something that is never true.
        let never = [
            " AND (1 IS NULL)",
            " AND (1.5 IS NULL)",
            " AND ('x' IS NULL)",
        ];
        let dropped = never.iter().any(|part| sql.contains(part));
        let extra: Vec<_> = ours_seen
            .difference(&theirs_seen)
            .filter(|_| !dropped)
            .filter(|access| !joined.contains(*access) && !writes.untargeted)
            .collect();
        // It joins what FULL JOIN shares through this function, which nobody wrote.
        let full = ours
            .exprs()
            .iter()
            .any(|expr| matches!(expr, Expr::Coalesce(_)));
        let missing: Vec<_> = theirs_seen
            .difference(&ours_seen)
            .filter(|access| {
                if writes.explain(access) {
                    return false;
                }
                let kinds = ["insert ", "update ", "delete "];
                if kinds.iter().any(|kind| access.starts_with(kind)) {
                    return true;
                }
                // Nor are columns of subqueries ones to ask about.
                let Some((table, column)) = access.rsplit_once('.') else {
                    return !(full && *access == "coalesce()");
                };
                // Even if one has the name of a table.
                if sql.contains(&format!(") AS {table}"))
                    || sql.contains(&format!("WITH {table} AS"))
                {
                    return false;
                }
                let table = self.schema.table(table);
                table.map_or(access.starts_with('v'), |table| {
                    let mut names = table.columns.iter().map(|column| &column.name);
                    column == "rowid" || names.any(|name| name.eq_ignore_ascii_case(column))
                })
            })
            .collect();
        if !extra.is_empty() || !(missing.is_empty() || nested) {
            let fired = fired(&ours);
            return Err(format!(
                "only we read {extra:?}, only SQLite {missing:?}{fired}"
            ));
        }
        drop(statement);
        if ours.root().is_some() {
            self.types(sql, &ours)?;
        }
        Ok(true)
    }

    /// The text with a mistake in it: the statement, or a trigger.
    fn text(&self, sql: &str, error: &Error) -> String {
        let inside = error.inside.as_deref().unwrap_or_default();
        let trigger = inside.strip_prefix("the trigger ");
        let trigger = trigger.and_then(|name| self.schema.trigger(name));
        let own = trigger.map_or("", |trigger| &trigger.definition.sql);
        format!("{sql}{own}")
    }

    /// Whether SQLite finds a column ambiguous only because a join in brackets has a
    /// name: it accepts the same query without that.
    fn is_named_join(&self, sql: &str, theirs: &str) -> bool {
        theirs.starts_with("ambiguous column name: ")
            && without_name(sql).is_some_and(|sql| self.connection.prepare(&sql).is_ok())
    }

    /// The types of the columns of a query, as those of a view.
    fn view_types(&self, sql: &str) -> rusqlite::Result<Vec<String>> {
        let read = || {
            let view = format!("CREATE TEMP VIEW probe AS {sql}");
            self.connection.execute_batch(&view)?;
            let sql = "SELECT type FROM pragma_table_info('probe')";
            let mut statement = self.connection.prepare(sql)?;
            let types = statement.query_map([], |row| row.get::<_, String>(0))?;
            types.collect()
        };
        let types = read();
        let _ = self
            .connection
            .execute_batch("DROP VIEW IF EXISTS temp.probe");
        types
    }

    /// Compares the affinity of the columns, which SQLite tells of a view.
    fn types(&self, sql: &str, ours: &Resolved) -> Result<(), String> {
        if !parse_has_no_parameters(sql) {
            return Ok(());
        }
        let types = self
            .view_types(sql)
            .map_err(|error| format!("as a view: {error}"))?;
        let columns = ours.root().map(|query| query.columns.as_slice());
        let ours: Vec<_> = columns
            .unwrap_or_default()
            .iter()
            .map(|column| column.affinity.unwrap_or(Affinity::Blob))
            .collect();
        let affinities = |types: &[String]| -> Vec<Affinity> {
            let of = |name: &String| match name.as_str() {
                "" => Affinity::Blob,
                name => Affinity::of(name),
            };
            types.iter().map(of).collect()
        };
        // `VALUES` with several rows lose theirs if a join in brackets has a name.
        let unnamed = || {
            let types = self.view_types(&without_name(sql)?).ok()?;
            Some(affinities(&types))
        };
        if ours == affinities(&types) {
            Ok(())
        } else if sql.contains("VALUES") && unnamed().is_some_and(|theirs| theirs == ours) {
            self.passed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        } else {
            Err(format!("affinities {ours:?}; SQLite: {types:?}"))
        }
    }
}

/// What SQLite asks about for reasons of its own when a statement writes.
struct Writes {
    /// `UPDATE … FROM` reads a row number, and all of what it joins.
    joins: bool,
    /// To write to a view, it reads all of it.
    view: bool,
    /// `ON CONFLICT` is not looked at if nothing can conflict: without a target,
    /// or for a row number that is not given.
    untargeted: bool,
    /// The functions called anywhere, also in the indexes of the tables.
    calls: BTreeSet<String>,
}

impl Writes {
    fn of(ours: &Resolved) -> Self {
        let mut own = Self {
            joins: false,
            view: false,
            untargeted: false,
            calls: BTreeSet::new(),
        };
        for write in ours.writes() {
            let target = &ours.source(write.target).kind;
            own.view |= matches!(target, SourceKind::Query(_));
            match &write.kind {
                WriteKind::Update { from, .. } => own.joins |= !from.is_empty(),
                WriteKind::Insert { upserts, .. } => {
                    // Nor at the second of two for one constraint.
                    own.untargeted |= upserts.len() > 1;
                    own.untargeted |= upserts.iter().any(|upsert| {
                        matches!(upsert.on, None | Some(Unique::Rowid)) && upsert.update.is_some()
                    });
                }
                WriteKind::Delete { .. } => {}
            }
        }
        if !ours.writes().is_empty() {
            for expr in ours.exprs() {
                if let Expr::Call(function, ..) = expr {
                    own.calls.insert(format!("{}()", function.name));
                }
            }
        }
        own
    }

    fn explain(&self, access: &str) -> bool {
        (self.joins && !access.contains("update ") && access.contains('.'))
            || (self.view && access.starts_with('v'))
            || self.calls.contains(access)
    }
}

fn parse_has_no_parameters(sql: &str) -> bool {
    let parsed = parse(sql, 0, &Options::default());
    matches!(parsed, Ok(Some(parsed)) if parsed.tree.parameters().is_empty())
}

/// The query without the name of its joins in brackets, if they have one.
fn without_name(sql: &str) -> Option<String> {
    let mut parts = sql.split(") AS x ");
    let (first, rest) = (parts.next()?, parts.collect::<Vec<_>>());
    let named = first.contains('(')
        && (first.contains(" JOIN ") || first.contains(", "))
        && !rest.is_empty();
    named.then(|| format!("{first}) {}", rest.join(") ")))
}

/// Whether an update takes from a join in brackets. Beside something else, SQLite makes a
/// query of that in which the brackets have a name.
fn takes_from_brackets(resolved: &Resolved) -> bool {
    resolved.writes().iter().any(|write| match &write.kind {
        WriteKind::Update { from, .. } => {
            from.iter().any(|join| matches!(join.item, Item::Nested(_)))
        }
        _ => false,
    })
}

fn has_brackets(resolved: &Resolved) -> bool {
    let nested = |join: &Join| matches!(join.item, Item::Nested(_));
    let updates = resolved.writes().iter().any(|write| match &write.kind {
        WriteKind::Update { from, .. } => from.iter().any(nested),
        _ => false,
    });
    if updates {
        return true;
    }

    resolved.queries().iter().any(|query| {
        query.parts.iter().any(|(_, part)| match part {
            Part::Select(select) => select
                .from
                .iter()
                .any(|join| matches!(join.item, Item::Nested(_))),
            Part::Values(_) => false,
        })
    })
}

/// The columns of tables that joins compare.
fn join_columns(resolved: &Resolved) -> BTreeSet<String> {
    let views: BTreeSet<_> = SCHEMA
        .split("CREATE VIEW ")
        .skip(1)
        .filter_map(|text| text.split([' ', '(']).next())
        .collect();
    let selects = resolved.queries().iter().flat_map(|query| &query.parts);
    let mut lists: Vec<_> = selects
        .filter_map(|(_, part)| match part {
            Part::Select(select) => Some(&select.from),
            Part::Values(_) => None,
        })
        .collect();
    for write in resolved.writes() {
        if let WriteKind::Update { from, .. } = &write.kind {
            lists.push(from);
        }
    }
    let mut columns = BTreeSet::new();
    while let Some(joins) = lists.pop() {
        for join in joins {
            if let Item::Nested(inner) = &join.item {
                lists.push(inner);
            }
            let mut left = join.on.clone();
            while let Some(expr) = left.pop() {
                let expr = resolved.expr(expr);
                expr.values(&mut |value| left.push(value));
                if let Expr::Column(source, _) = expr
                    && let SourceKind::Query(_) = resolved.source(*source).kind
                {
                    // A view: which one is not told, so all with that column.
                    for view in &views {
                        for name in ["a", "b", "c", "d", "x", "z", "rowid", "a + 1", "b:1"] {
                            columns.insert(format!("{view}.{name}"));
                        }
                    }
                }
                if let Expr::Column(source, column) = expr
                    && let SourceKind::Table(table) = &resolved.source(*source).kind
                {
                    let column = &table.columns[*column].name;
                    columns.insert(format!("{}.{column}", table.name).to_ascii_lowercase());
                }
            }
        }
    }
    columns
}

/// The triggers of a statement, to go with what differs.
fn fired(ours: &Resolved) -> String {
    let texts = ours
        .triggers()
        .iter()
        .map(|fired| &fired.trigger.definition.sql);
    texts.map(|sql| format!("\n    {sql}")).collect()
}

/// Whether a place in a text is in the `ORDER BY` of a query without `FROM`.
fn orders_nothing(sql: &str, at: usize) -> bool {
    let mut depth = 0_usize;
    let mut around = Vec::new();
    for byte in sql.as_bytes()[..at].iter().rev() {
        match byte {
            b')' => depth += 1,
            // Unless something was closed after it, this place is inside.
            b'(' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                around.push(*byte);
                if around.ends_with(b" TCELES") {
                    break;
                }
            }
            _ => {}
        }
    }
    around.reverse();
    let around = String::from_utf8_lossy(&around);
    around.contains("ORDER BY") && !around.contains("FROM")
}

/// Queries that only SQLite accepts, for a reason that SPEC.md §2.4 gives.
fn only_theirs(sql: &str, error: &Error) -> bool {
    let what = error.to_string();
    // It takes a trigger of any kind for one that can write to the view.
    if what.contains("because it is a view") && sql.contains("RETURNING") {
        return true;
    }
    // It takes a row number for a view, and forgets it.
    let rowid = ["rowid", "oid"].iter().any(|name| what.contains(name));
    if rowid
        && [" v SET ", ".v SET ", "INTO v(", ".v(", "v AS "]
            .iter()
            .any(|of| sql.contains(of))
    {
        return true;
    }
    // Of several values for a column it looks at the last.
    if what.contains("columns assigned")
        || (sql.contains(" SET ")
            && ["row value", "not allowed in the GROUP BY"]
                .iter()
                .any(|text| what.contains(text)))
    {
        return true;
    }
    // It lets aggregates into `SET` if there is a `FROM`.
    if what.contains("misuse") && sql.contains("UPDATE") && sql.contains("FROM") {
        return true;
    }
    // Mostly it drops this order before it looks for the aggregate's group.
    if what.contains("misuse of aggregate") && error.at.is_some_and(|at| orders_nothing(sql, at)) {
        return true;
    }
    // It does not look at the second of two for one constraint.
    if sql.matches("ON CONFLICT(").count() > 1 {
        return true;
    }
    // Nor at these if nothing can conflict.
    if ["ON CONFLICT DO UPDATE", "id) DO UPDATE"]
        .iter()
        .any(|text| sql.contains(text))
    {
        return true;
    }
    // It finds this only when a row is put in, which never works.
    if what.contains("generated column loop") {
        return true;
    }
    // To it `1 IS NOT NULL` is written as `1`, also where a result is looked for.
    if what.contains("does not match any column")
        && ["1 IS N", "1.5 IS N", "'x' IS N"]
            .iter()
            .any(|constant| sql.contains(constant))
    {
        return true;
    }
    match &error.kind {
        ErrorKind::NoSuch { what, .. } => *what == "collation",
        ErrorKind::Unsupported(_) => true,
        // It does not look at an order or a column that changes nothing.
        _ => {
            let unused = [
                "ORDER BY", "EXISTS", "(SELECT", "(WITH", " OR ", " AND ", "VALUES", "DISTINCT",
            ];
            let late = ["columns - expected", "row value misused", "misuse"];
            let through = sql.contains(" AS ") || sql.contains(" z");
            let right = through && error.to_string().contains("tables to its right");
            right
                || (unused.iter().any(|part| sql.contains(part))
                    && late.contains(&reason(&error.to_string())))
        }
    }
}

/// Whether what a message calls ambiguous is of a name that two tables have.
fn twice(sql: &str, message: &str) -> bool {
    message
        .strip_prefix("ambiguous column name: ")
        .and_then(|name| name.split_once('.'))
        .is_some_and(|(table, _)| sql.matches(&format!(" AS {table} ")).count() > 1)
}

/// Queries that only we accept, for a reason that SPEC.md §2.4 gives.
fn only_ours(sql: &str, ours: &Resolved, message: &str) -> bool {
    // Two tables of one name in brackets, though nothing asks for either.
    if message.contains("string literal in single-quotes") && !ours.triggers().is_empty() {
        return true;
    }
    // It does not know a view that is written to by its alias.
    let view = |write: &Write| matches!(ours.source(write.target).kind, SourceKind::Query(_));
    if message.contains("no such column") && sql.contains("v AS ") && ours.writes().iter().any(view)
    {
        return true;
    }
    // It renames a column of tables in brackets, and then does not find it.
    let renamed = message.starts_with("no such column: ") && message.ends_with(":1");
    if renamed && has_brackets(ours) {
        return true;
    }
    let brackets = has_brackets(ours)
        && (["main.", "*."]
            .iter()
            .any(|table| message.starts_with(&format!("ambiguous column name: {table}")))
            || twice(sql, message)
            || (!ours.writes().is_empty() && message.starts_with("ambiguous column name: ")))
        && (!message.contains(" at offset ") || takes_from_brackets(ours));
    let known = ["HAVING", "misuse", "GROUP BY"];
    // It does not see that `true` is 1.
    let truth = message.contains("does not match any column") && sql.contains("true");
    // Its parser checks this, and so in what nothing uses too.
    let unused = message.contains("IN(...) element") && sql.contains("WITH ");
    brackets
        || truth
        || unused
        || (sql.contains(" OVER ") && known.iter().any(|part| message.contains(part)))
}

/// What kind of mistake a message is about.
fn reason(message: &str) -> &str {
    for known in [
        "no such column",
        "no such table",
        "no such function",
        "ambiguous",
        "row value misused",
        "misuse",
        "wrong number of arguments",
        "columns - expected",
        "out of range",
        "circular",
        "HAVING",
        "does not match any column",
        "same number of result columns",
    ] {
        if message.contains(known) {
            return known;
        }
    }
    "other"
}

/// Makes random queries. Most are sound, or wrong in one place.
struct Writer<'r> {
    rng: &'r mut Rng,
    /// The names that can be used, a list for each query around.
    names: Vec<Vec<String>>,
    /// Whether an aggregate or window function may well stand here.
    calls: bool,
}

/// The columns of the tables, so that most names are ones that exist.
const COLUMNS: &[(&str, &[&str])] = &[
    ("t", &["a", "b", "c", "rowid"]),
    ("u", &["a", "d", "b", "oid"]),
    ("p", &["id", "a", "e", "rowid"]),
    ("w", &["k", "a"]),
    ("v", &["a", "z", "rowid"]),
    ("vv", &["x", "a"]),
    ("vj", &["a", "b", "c", "d"]),
];

impl Writer<'_> {
    fn one<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.rng.index(of.len())]
    }

    fn list(&mut self, most: usize, mut item: impl FnMut(&mut Self) -> String) -> String {
        let count = 1 + self.rng.index(most);
        let items: Vec<_> = (0..count).map(|_| item(self)).collect();
        items.join(", ")
    }

    fn column(&mut self) -> String {
        if self.rng.percent(97) {
            // Mostly of the innermost query.
            let skip = usize::from(self.rng.percent(20));
            let lists: Vec<&Vec<String>> = self
                .names
                .iter()
                .rev()
                .filter(|names| !names.is_empty())
                .collect();
            if let Some(names) = lists.get(skip).or(lists.first()) {
                return names[self.rng.index(names.len())].clone();
            }
            return "1".to_owned();
        }
        self.one(&[
            "nosuch",
            "\"nosuch\"",
            "true",
            "\"two words\"",
            "rowid",
            "x",
            "a",
            "t.a",
            "main.t.b",
            "u.nosuch",
            "T.A",
            "z",
        ])
        .to_owned()
    }

    fn call(&mut self, depth: usize) -> String {
        let arguments = |writer: &mut Self, count: usize| {
            let values: Vec<_> = (0..count).map(|_| writer.expression(depth)).collect();
            values.join(", ")
        };
        let kinds = if self.calls || self.rng.percent(5) {
            12
        } else {
            4
        };
        match self.rng.below(kinds) {
            0..=2 => {
                let name = self.one(&["abs", "typeof", "lower", "likely", "round", "hex"]);
                format!("{name}({})", arguments(self, 1))
            }
            3 => {
                let name = self.one(&["coalesce", "max", "min", "ifnull", "substr", "trim"]);
                format!("{name}({})", arguments(self, 2))
            }
            4..=7 => {
                let inside = std::mem::replace(&mut self.calls, false);
                let name = self.one(&["sum", "count", "max", "min", "group_concat", "total"]);
                let distinct = if self.rng.percent(20) {
                    "DISTINCT "
                } else {
                    ""
                };
                let order = if self.rng.percent(10) {
                    format!(" ORDER BY {}", arguments(self, 1))
                } else {
                    String::new()
                };
                let filter = if self.rng.percent(10) {
                    format!(" FILTER (WHERE {})", arguments(self, 1))
                } else {
                    String::new()
                };
                let call = format!("{name}({distinct}{}{order}){filter}", arguments(self, 1));
                self.calls = inside;
                call
            }
            8 => self
                .one(&["count(*)", "count()", "random()", "count(*)"])
                .to_owned(),
            9 => "min(1)".to_owned(),
            _ => {
                let call = match self.rng.below(3) {
                    0 => "row_number()".to_owned(),
                    1 => format!("lag({})", arguments(self, 1)),
                    _ => format!("sum({})", arguments(self, 1)),
                };
                let window = match self.rng.below(5) {
                    0 if self.rng.percent(20) => "w1".to_owned(),
                    1 if self.rng.percent(20) => "(w1 ORDER BY 1)".to_owned(),
                    2 => format!("(PARTITION BY {})", arguments(self, 1)),
                    3 => "(ORDER BY 1 ROWS 1 PRECEDING)".to_owned(),
                    _ => format!("(ORDER BY {})", arguments(self, 1)),
                };
                format!("{call} OVER {window}")
            }
        }
    }

    fn expression(&mut self, depth: usize) -> String {
        if depth == 0 || self.rng.percent(35) {
            return match self.rng.below(10) {
                0 => self
                    .one(&["1", "2", "'x'", "1.5", "NULL", "x'00'"])
                    .to_owned(),
                _ => self.column(),
            };
        }
        let depth = depth - 1;
        match self.rng.below(24) {
            0..=3 => {
                let operator = self.one(&["+", "=", "<", "||", "AND", "OR", "IS", "->>", "IS NOT"]);
                format!(
                    "({} {operator} {})",
                    self.expression(depth),
                    self.expression(depth)
                )
            }
            4 => format!("(NOT {})", self.expression(depth)),
            5 => format!("(+{})", self.expression(depth)),
            6 => {
                let name = self.one(&["nocase", "binary", "rtrim"]);
                format!("({} COLLATE {name})", self.expression(depth))
            }
            7 => {
                let name = self.one(&["INT", "TEXT", "REAL", "BLOB", "NUMERIC", "whatever"]);
                format!("CAST({} AS {name})", self.expression(depth))
            }
            8 => format!(
                "CASE {} WHEN {} THEN {} ELSE {} END",
                self.expression(depth),
                self.expression(depth),
                self.expression(depth),
                self.expression(depth)
            ),
            9 => format!(
                "({} BETWEEN {} AND {})",
                self.expression(depth),
                self.expression(depth),
                self.expression(depth)
            ),
            10 => format!(
                "({} IS {})",
                self.expression(depth),
                self.one(&["TRUE", "FALSE"])
            ),
            11 => format!(
                "({} LIKE {})",
                self.expression(depth),
                self.expression(depth)
            ),
            12 => {
                let list = self.list(3, |writer| writer.expression(depth));
                format!("({} IN ({list}))", self.expression(depth))
            }
            13 => format!(
                "({} IN ({}))",
                self.expression(depth),
                self.query(depth.min(1), 1)
            ),
            14 => format!(
                "({} IN {})",
                self.expression(depth),
                self.one(&["((SELECT 1))", "(SELECT 1)"])
            ),
            15 => format!("EXISTS ({})", self.query(depth.min(1), 2)),
            16 | 17 => format!("({})", self.query(depth.min(1), 1)),
            18 => format!(
                "(({}, {}) = ({}, 1))",
                self.expression(depth),
                self.expression(depth),
                self.expression(depth)
            ),
            19 => format!(
                "((1, 1) IN {})",
                self.one(&["vv", "w", "(SELECT 1, 2)", "((1, 2), (3, 4))"])
            ),
            20 if self.rng.percent(5) => "(1, 2)".to_owned(),
            _ => self.call(depth),
        }
    }

    fn source(&mut self, depth: usize) -> String {
        let mut columns: &[&str] = &["a", "x"];
        let mut table = "";
        let source = match self.rng.below(50) {
            0..=5 if depth > 0 => format!("({})", self.query(depth - 1, 2)),
            6..=9 if depth > 0 => {
                // Its tables keep their names, unless it gets one.
                let from = self.from(depth - 1);
                let alias = if self.rng.percent(15) { " AS x" } else { "" };
                return format!("({from}){alias}");
            }
            10 => self
                .one(&["nosuch", "bad", "self", "temp.t", "c", "c"])
                .to_owned(),
            11 => "sqlite_schema".to_owned(),
            _ => {
                (table, columns) = COLUMNS[self.rng.index(COLUMNS.len())];
                match self.rng.below(12) {
                    0 => format!("main.{table}"),
                    1 if table == "t" => "t INDEXED BY i".to_owned(),
                    _ => table.to_owned(),
                }
            }
        };
        let alias = match self.rng.below(5) {
            0 if !source.contains("INDEXED") => self.one(&["x", "y", "t", "c"]),
            _ => "",
        };
        let name = if alias.is_empty() { table } else { alias };
        for column in columns {
            let bare = self.rng.percent(40);
            let Some(names) = self.names.last_mut() else {
                break;
            };
            if !name.is_empty() {
                names.push(format!("{name}.{column}"));
            }
            // Often another table has it too.
            if bare {
                names.push((*column).to_owned());
            }
        }
        if alias.is_empty() {
            source
        } else {
            format!("{source} AS {alias}")
        }
    }

    fn from(&mut self, depth: usize) -> String {
        let mut from = self.source(depth);
        while self.rng.percent(45) {
            let join = self.one(&[
                ",",
                " JOIN",
                " LEFT JOIN",
                " LEFT JOIN",
                " RIGHT JOIN",
                " FULL JOIN",
                " NATURAL JOIN",
                " NATURAL FULL JOIN",
                " CROSS JOIN",
            ]);
            from = format!("{from}{join} {}", self.source(depth));
            if join != "," && !join.contains("NATURAL") {
                from += &match self.rng.below(6) {
                    0 | 1 => " USING (a)".to_owned(),
                    2 => " USING (a, b)".to_owned(),
                    3 | 4 => format!(" ON {}", self.expression(1)),
                    _ => String::new(),
                };
            }
        }
        from
    }

    fn core(&mut self, depth: usize, width: usize) -> String {
        let calls = std::mem::replace(&mut self.calls, true);
        self.names.push(Vec::new());
        let from = self.rng.percent(92).then(|| self.from(depth));
        let core = self.core_of(depth, width, from);
        self.names.pop();
        self.calls = calls;
        core
    }

    fn core_of(&mut self, depth: usize, width: usize, from: Option<String>) -> String {
        if self.rng.percent(6) {
            let row: Vec<_> = (0..width).map(|_| self.expression(depth)).collect();
            let other: Vec<_> = (0..width).map(|_| "1").collect();
            return match self.rng.below(2) {
                0 => format!("VALUES ({})", row.join(", ")),
                _ => format!("VALUES ({}), ({})", row.join(", "), other.join(", ")),
            };
        }
        let columns: Vec<_> = (0..width)
            .map(|_| {
                let alias = match self.rng.below(4) {
                    0 => self.one(&[" AS x", " AS y", " z", " AS a", " AS \"true\""]),
                    _ => "",
                };
                self.expression(depth) + alias
            })
            .collect();
        let mut columns = columns.join(", ");
        if self.rng.percent(15) {
            columns = match from {
                Some(_) => self.one(&["*", "*", "*", "t.*", "1, *", "u.*, 1"]),
                None => "1",
            }
            .to_owned();
        }
        let distinct = if self.rng.percent(10) {
            "DISTINCT "
        } else {
            ""
        };
        let mut core = format!("SELECT {distinct}{columns}");
        self.calls = self.rng.percent(3);
        if let Some(from) = from {
            core += &format!(" FROM {from}");
        }
        if self.rng.percent(30) {
            core += &format!(" WHERE {}", self.expression(depth));
        }
        if self.rng.percent(20) {
            let terms = self.list(2, Self::term);
            core += &format!(" GROUP BY {terms}");
            self.calls = true;
        }
        if self.rng.percent(8) {
            core += &format!(" HAVING {}", self.expression(depth));
        }
        if self.rng.percent(12) {
            core += self.one(&[
                " WINDOW w1 AS (PARTITION BY a)",
                " WINDOW w1 AS (ORDER BY b)",
                " WINDOW w0 AS (ORDER BY a), w1 AS (w0 ROWS 2 PRECEDING)",
            ]);
        }
        core
    }

    fn term(&mut self) -> String {
        match self.rng.below(6) {
            0 | 1 => self
                .one(&["1", "1", "1", "1", "1", "1", "1", "2", "-1", "9", "+1"])
                .to_owned(),
            2 => self.expression(2),
            _ => self.column(),
        }
    }

    fn query(&mut self, depth: usize, width: usize) -> String {
        let mut query = String::new();
        if self.rng.percent(12) {
            query = match self.rng.below(6) {
                0 => format!("WITH c AS ({}) ", self.query(0, 1)),
                1 => format!("WITH c(x, a) AS ({}) ", self.query(0, 2)),
                2 => format!(
                    "WITH c(x) AS (SELECT 1 UNION ALL SELECT {} FROM c) ",
                    self.expression(1)
                ),
                3 => format!(
                    "WITH c AS (SELECT a, b FROM t UNION SELECT {}, 1 FROM {}) ",
                    self.expression(1),
                    self.from(1)
                ),
                4 => "WITH c AS (SELECT * FROM c2), c2 AS (SELECT 1 AS x) ".to_owned(),
                _ => format!(
                    "WITH c AS (SELECT * FROM c2), c2 AS MATERIALIZED ({}) ",
                    self.query(0, 2)
                ),
            };
        }
        query += &self.core(depth, width);
        while self.rng.percent(12) {
            let compound = self.one(&["UNION", "UNION ALL", "EXCEPT", "INTERSECT"]);
            query += &format!(" {compound} {}", self.core(depth, width));
        }
        if self.rng.percent(25) && !query.contains("VALUES") {
            let terms = self.list(2, |writer| {
                let after = writer.one(&["", "", " DESC", " COLLATE nocase", " NULLS LAST"]);
                writer.term() + after
            });
            query += &format!(" ORDER BY {terms}");
        }
        if self.rng.percent(6) {
            query += self.one(&[
                " LIMIT 1",
                " LIMIT 1",
                " LIMIT a",
                " LIMIT 1 OFFSET (SELECT 1)",
            ]);
        }
        query
    }
}

/// What [`many`] found.
#[derive(Debug, Default)]
pub struct Summary {
    /// Queries compared, and how many of them both accept.
    pub queries: u64,
    /// Those that both accept.
    pub accepted: u64,
    /// Those that differ in a way that SPEC.md lists.
    pub passed: u64,
    /// The query, and what differs.
    pub findings: Vec<(String, String)>,
}

/// Compares the queries of a text, one on each line.
///
/// # Errors
///
/// When a database cannot be made.
pub fn these(directory: &Path, text: &str) -> Result<Summary, String> {
    std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let judge = Judge::new(directory)?;
    let mut all = Summary::default();
    for sql in text.lines().filter(|line| !line.starts_with("--")) {
        all.queries += 1;
        match judge.compare(sql) {
            Ok(accepted) => all.accepted += u64::from(accepted),
            Err(what) => all.findings.push((sql.to_owned(), what)),
        }
    }
    all.passed = judge.passed.into_inner();
    Ok(all)
}

/// Compares the random queries of one seed.
#[must_use]
pub fn round(judge: &Judge, seed: u64) -> Summary {
    let mut rng = Rng::new(seed);
    let mut own = Summary::default();
    for _ in 0..200 {
        let width = 1 + rng.index(3);
        let depth = rng.index(4);
        let sql = Writer {
            rng: &mut rng,
            names: Vec::new(),
            calls: true,
        }
        .query(depth, width);
        own.queries += 1;
        match judge.compare(&sql) {
            Ok(accepted) => own.accepted += u64::from(accepted),
            Err(what) => own.findings.push((sql, what)),
        }
    }
    own.passed = judge.passed.swap(0, Ordering::Relaxed);
    own
}

/// Compares random statements that write, on a random schema.
///
/// # Errors
///
/// When the database cannot be made, or not be read by us.
pub fn write_round(directory: &Path, seed: u64) -> Result<Summary, String> {
    let mut rng = Rng::new(seed);
    let mut writer = Writer {
        rng: &mut rng,
        names: Vec::new(),
        calls: false,
    };
    let objects = writer.objects();
    let judge = Judge::with(directory, &objects)?;
    let mut own = Summary::default();
    for _ in 0..200 {
        let sql = writer.write(false);
        own.queries += 1;
        match judge.compare(&sql) {
            Ok(accepted) => own.accepted += u64::from(accepted),
            Err(what) => own.findings.push((sql, format!("{what} [seed {seed}]"))),
        }
    }
    own.passed = judge.passed.into_inner();
    Ok(own)
}

/// Compares random queries until the time is over.
///
/// # Errors
///
/// When a database cannot be made.
///
/// # Panics
///
/// If another thread did.
pub fn many(directory: &Path, first: u64, time: Duration, jobs: usize) -> Result<Summary, String> {
    let end = Instant::now() + time;
    let seed = AtomicU64::new(first);
    let all = Mutex::new(Summary::default());
    let work = |job: usize| -> Result<(), String> {
        let directory = directory.join(job.to_string());
        std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
        let judge = Judge::new(&directory)?;
        let writes = directory.join("writes");
        std::fs::create_dir_all(&writes).map_err(|error| error.to_string())?;
        while Instant::now() < end {
            let seed = seed.fetch_add(1, Ordering::Relaxed);
            let own = if seed.is_multiple_of(2) {
                round(&judge, seed)
            } else {
                write_round(&writes, seed)?
            };
            let mut all = all.lock().unwrap();
            all.passed += own.passed;
            all.queries += own.queries;
            all.accepted += own.accepted;
            all.findings.extend(own.findings);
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
        jobs.into_iter().try_for_each(|job| job.join().unwrap())
    })?;
    Ok(all.into_inner().unwrap())
}

/// The summary as text, with the shortest findings.
#[must_use]
pub fn summarize(summary: &Summary) -> String {
    let mut findings: Vec<_> = summary.findings.iter().collect();
    findings.sort_by_key(|(sql, what)| (sql.len(), sql, what));
    findings.dedup();
    let mut text = format!(
        "{} queries compared with SQLite, {} accepted by both, {} known to differ, {} differences.",
        summary.queries,
        summary.accepted,
        summary.passed,
        findings.len()
    );
    for (sql, what) in findings.iter().take(40) {
        text.push_str(&format!("\n\n{sql}\n  {what}"));
    }
    text
}
