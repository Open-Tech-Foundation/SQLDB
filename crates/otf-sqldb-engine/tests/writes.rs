//! Statements that write, triggers, and what tables calculate. That they mean what
//! SQLite says is checked in `referee/tests/resolve.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::cell::RefCell;

use otf_sqldb_engine::{
    Access, Action, Affinity, AllowAll, ErrorKind, Expr, Field, Item, NoSchemaChanges, Policy,
    QueryLimits, ReadOnly, Resolved, Schema, SourceKind, Step, Unique, Write, WriteKind,
};

mod common;
use common::with;

const TABLES: &[&str] = &[
    "CREATE TABLE t(a INTEGER, b TEXT COLLATE nocase, c REAL, UNIQUE (a, b))",
    "AUTOINDEX t 1",
    "CREATE TABLE g(id INTEGER PRIMARY KEY, a DEFAULT (1 + 1) CHECK (a > 0), \
     b AS (abs(a)), d AS (b || 'x') STORED)",
    "CREATE TABLE log(what, n)",
    "CREATE TABLE w(k PRIMARY KEY, a) WITHOUT ROWID",
    "CREATE TABLE sqlite_sequence(name, seq)",
    "CREATE VIEW v AS SELECT a, b FROM t",
    "CREATE VIEW fixed AS SELECT a FROM t",
];

fn schema(more: &[&str]) -> Schema {
    let all = TABLES.iter().chain(more).map(|sql| (*sql).to_owned());
    common::schema(all)
}

fn resolve(more: &[&str], sql: &str) -> Resolved {
    with(&schema(more), sql, &AllowAll, &QueryLimits::default())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn refused(more: &[&str], sql: &str, why: &str) {
    match with(&schema(more), sql, &AllowAll, &QueryLimits::default()) {
        Ok(_) => panic!("{sql} was accepted"),
        Err(error) => assert!(error.to_string().contains(why), "{sql}: {error}"),
    }
}

fn fields(sql: &str) -> Vec<Option<Field>> {
    let resolved = resolve(&[], sql);
    match &resolved.root_write().unwrap().kind {
        WriteKind::Insert { fields, .. } => fields.clone(),
        WriteKind::Update { set, .. } => set.iter().flat_map(|set| set.fields.clone()).collect(),
        WriteKind::Delete { .. } => Vec::new(),
    }
}

/// What the host is asked, in order.
fn asked(more: &[&str], sql: &str) -> Vec<String> {
    let all = RefCell::new(Vec::new());
    let policy = |access: &Access<'_>| {
        let what = match access.action {
            Action::ReadTable(table) => table.to_owned(),
            Action::ReadColumn { table, column } => format!("{table}.{column}"),
            Action::Call(function) => format!("{function}()"),
            Action::Insert(table) => format!("insert {table}"),
            Action::Update { table, column } => format!("update {table}.{column}"),
            Action::Delete(table) => format!("delete {table}"),
            other => panic!("{other:?}"),
        };
        all.borrow_mut().push(match access.inside {
            Some(inside) => format!("{what} in {inside}"),
            None => what,
        });
        true
    };
    with(&schema(more), sql, &policy, &QueryLimits::default()).unwrap();
    all.into_inner()
}

const ROWID: Option<Field> = Some(Field::Rowid);

const fn column(place: usize) -> Option<Field> {
    Some(Field::Column(place))
}

#[test]
fn values_go_to_their_columns() {
    let all = fields("INSERT INTO t VALUES (1, 2, 3)");
    assert_eq!(all, [column(0), column(1), column(2)]);
    // Without those that are calculated, and by the row number.
    assert_eq!(fields("INSERT INTO g VALUES (1, 2)"), [ROWID, column(1)]);
    assert_eq!(fields("INSERT INTO t DEFAULT VALUES").len(), 3);
    let all = fields("INSERT INTO t(C, _rowid_, a) VALUES (1, 2, 3)");
    assert_eq!(all, [column(2), ROWID, column(0)]);
    // Of two values the first counts, but for the row number the last.
    let all = fields("INSERT INTO g(a, id, a, rowid) VALUES (1, 2, 3, 4)");
    assert_eq!(all, [column(1), None, None, ROWID]);
    // After `SET` the last counts.
    let all = fields("UPDATE g SET a = 1, (rowid, a) = (2, 3), id = 4");
    assert_eq!(all, [None, None, column(1), ROWID]);
}

#[test]
fn values_that_do_not_fit_are_refused() {
    let cases = [
        ("INSERT INTO t VALUES (1)", "has 3 columns but 1 values"),
        ("INSERT INTO t(a, b) VALUES (1)", "1 values for 2 columns"),
        ("INSERT INTO t SELECT 1", "has 3 columns but 1 values"),
        ("INSERT INTO t(x) VALUES (1)", "no column named x"),
        ("INSERT INTO w(rowid) VALUES (1)", "no column named rowid"),
        ("INSERT INTO g(b) VALUES (1)", "generated column \"b\""),
        ("INSERT INTO t VALUES (sum(1), 1, 1)", "misuse"),
        ("UPDATE t SET x = 1", "no such column: x (at byte 13)"),
        ("UPDATE w SET rowid = 1", "no such column: rowid"),
        ("UPDATE g SET d = 1", "generated column \"d\""),
        ("UPDATE t SET a = sum(b)", "misuse"),
        ("UPDATE t SET (a, b) = (1, 2, 3)", "2 columns assigned 3"),
        ("UPDATE t SET (a, b) = 1", "2 columns assigned 1"),
        ("UPDATE t SET a = (1, 2)", "row value misused"),
        ("UPDATE t SET a = 1 FROM t", "may not appear in FROM"),
        ("UPDATE t SET a = 1 FROM w, (g, t)", "may not appear"),
        ("DELETE FROM t RETURNING t.*", "wildcards"),
        ("UPDATE t AS x SET a = 1 RETURNING x.a", "no such column"),
        ("DELETE FROM nosuch", "no such table: nosuch"),
        ("DELETE FROM temp.t", "no such table: temp.t"),
        ("DELETE FROM t INDEXED BY i", "no such index: i"),
    ];
    for (sql, why) in cases {
        refused(&[], sql, why);
    }
    resolve(&[], "UPDATE t SET a = 1 FROM t AS x");
    resolve(&[], "UPDATE t AS x SET a = 1 FROM t");
    resolve(&[], "UPDATE t SET a = 1 FROM (t) AS x");
    resolve(&[], "WITH t AS (SELECT 1 AS q) UPDATE t SET a = q FROM t");
}

#[test]
fn tables_beside_an_update_are_joined_first() {
    let from = |sql: &str| match resolve(&[], sql).root_write().unwrap().kind.clone() {
        WriteKind::Update { from, .. } => from,
        _ => panic!("{sql}"),
    };
    assert_eq!(from("UPDATE t SET a = 1").len(), 0);
    let one = from("UPDATE t SET a = n FROM log WHERE what = t.a");
    assert!(matches!(&one[..], [join] if matches!(join.item, Item::Source(_))));
    let two = from("UPDATE t SET a = n + k FROM log, w");
    assert!(
        matches!(&two[..], [join] if matches!(&join.item, Item::Nested(inner) if inner.len() == 2))
    );
    refused(&[], "UPDATE t SET a = 1 FROM log JOIN w ON k = t.a", "t.a");
}

#[test]
fn what_a_dump_fills_can_be_written() {
    let stat = "CREATE TABLE sqlite_stat1(tbl, idx, stat)";
    for sql in [
        "DELETE FROM sqlite_sequence",
        "INSERT INTO sqlite_sequence VALUES ('t', 1)",
        "UPDATE SQLite_Sequence SET seq = 0 WHERE name = 't'",
        "INSERT INTO sqlite_stat1 VALUES ('t', 'i', '2 1')",
    ] {
        resolve(&[stat], sql);
    }
}

#[test]
fn system_tables_are_protected() {
    let other = "CREATE TABLE sqlite_stat4(tbl, idx)";
    refused(&[other], "DELETE FROM sqlite_stat4", "may not be modified");
    for sql in [
        "DELETE FROM sqlite_schema",
        "UPDATE sqlite_master SET sql = 1",
        "INSERT INTO sqlite_schema VALUES (1, 2, 3, 4, 5)",
    ] {
        refused(&[], sql, "may not be modified");
    }
    let hidden = "CREATE TRIGGER r AFTER DELETE ON t BEGIN DELETE FROM sqlite_schema; END";
    refused(&[hidden], "DELETE FROM t", "in the trigger r");
}

#[test]
fn upserts_find_their_constraint() {
    let on = |sql: &str| {
        let resolved = resolve(&[], sql);
        match &resolved.root_write().unwrap().kind {
            WriteKind::Insert { upserts, .. } => {
                upserts.iter().map(|upsert| upsert.on).collect::<Vec<_>>()
            }
            _ => panic!("{sql}"),
        }
    };
    let insert = "INSERT INTO t VALUES (1, 2, 3) ON CONFLICT";
    assert_eq!(on(&format!("{insert} DO NOTHING")), [None]);
    for target in [
        "(a, b)",
        "(b, a)",
        "(a, b COLLATE nocase)",
        "(a, B) WHERE c",
    ] {
        let found = on(&format!("{insert}{target} DO NOTHING"));
        assert_eq!(found, [Some(Unique::Index(0))], "{target}");
    }
    let found = on(&format!(
        "{insert}(rowid) DO NOTHING ON CONFLICT DO NOTHING"
    ));
    assert_eq!(found, [Some(Unique::Rowid), None]);
    let found = on("INSERT INTO g VALUES (1, 2) ON CONFLICT(id) DO NOTHING");
    assert_eq!(found, [Some(Unique::Rowid)]);
    let found = on("INSERT INTO w VALUES (1, 2) ON CONFLICT(k) DO NOTHING");
    assert_eq!(found, [Some(Unique::Index(0))]);
    for target in ["(a)", "(a, a)", "(a, c)", "(a, b COLLATE rtrim)", "(+a, b)"] {
        let sql = format!("{insert}{target} DO NOTHING");
        refused(&[], &sql, "does not match any PRIMARY KEY or UNIQUE");
    }
    refused(&[], &format!("{insert}(x) DO NOTHING"), "no such column: x");
    let sql = "INSERT INTO v VALUES (1, 2) ON CONFLICT DO NOTHING";
    let instead = "CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN SELECT 1; END";
    refused(&[instead], sql, "cannot UPSERT a view");
}

#[test]
fn upserts_do_not_take_what_only_looks_alike() {
    let more = [
        "CREATE TABLE k(id INTEGER PRIMARY KEY, a, b, UNIQUE (id, a))",
        "AUTOINDEX k 1",
        "CREATE UNIQUE INDEX i ON k(b) WHERE a > 1",
    ];
    let insert = "INSERT INTO k(a) VALUES (1) ON CONFLICT";
    let none = "does not match any PRIMARY KEY or UNIQUE";
    resolve(&more, &format!("{insert}(b) WHERE a > 1 DO NOTHING"));
    refused(&more, &format!("{insert}(b) WHERE a > 2 DO NOTHING"), none);
    refused(&more, &format!("{insert}(b) DO NOTHING"), none);
    // SQLite finds no key that holds the row number and more.
    refused(&more, &format!("{insert}(id, a) DO NOTHING"), none);
    let what = "no such column: excluded.a";
    refused(&more, &format!("{insert}(excluded.a) DO NOTHING"), what);
}

#[test]
fn excluded_is_the_row_that_was_refused() {
    let sql = "INSERT INTO t AS o VALUES (1, 2, 3) ON CONFLICT(a, b) \
               DO UPDATE SET c = excluded.b || (SELECT excluded.a + o.a) WHERE o.c";
    let resolved = resolve(&[], sql);
    let Write { target, kind, .. } = resolved.root_write().unwrap();
    let WriteKind::Insert { row, upserts, .. } = kind else {
        panic!("no INSERT");
    };
    assert_eq!(resolved.source(*row).kind, SourceKind::Row(*target));
    let (set, filter) = upserts[0].update.as_ref().unwrap();
    let Expr::Binary(_, left, _) = resolved.expr(set[0].value) else {
        panic!("no ||");
    };
    assert_eq!(resolved.expr(*left), &Expr::Column(*row, 1));
    // It is a value of that column in every way.
    assert_eq!(resolved.affinity(*left), Some(Affinity::Text));
    assert!(resolved.collation(*left).unwrap().is_some());
    let filter = resolved.expr(filter.unwrap());
    assert_eq!(filter, &Expr::Column(*target, 2));
    // It is known there only.
    refused(&[], "INSERT INTO t VALUES (excluded.a, 1, 1)", "excluded.a");
    refused(&[], "UPDATE t SET a = excluded.a", "excluded.a");
    let sql = "INSERT INTO t VALUES (1, 2, 3) ON CONFLICT(a, b) DO UPDATE SET c = 1 \
               RETURNING excluded.a";
    refused(&[], sql, "excluded.a");
}

#[test]
fn returning_shows_the_row() {
    let names = |sql: &str| {
        let resolved = resolve(&[], sql);
        let columns = &resolved
            .root_write()
            .unwrap()
            .returning
            .as_ref()
            .unwrap()
            .columns;
        assert_eq!(columns.len(), resolved.names().len());
        resolved.names().join(",")
    };
    assert_eq!(names("DELETE FROM g RETURNING *"), "id,a,b,d");
    let sql = "UPDATE t AS x SET a = 1 RETURNING t.A, b AS y, c + 1, rowid";
    assert_eq!(names(sql), "a,y,c + 1,rowid");
    assert!(resolve(&[], "DELETE FROM g").names().is_empty());
}

const SET_OFF: &[&str] = &[
    "CREATE TRIGGER one AFTER INSERT ON t WHEN new.a > 1 BEGIN \
     UPDATE t SET b = new.b WHERE rowid = new.rowid; SELECT * FROM log; END",
    "CREATE TRIGGER two BEFORE UPDATE OF b, c ON t BEGIN \
     INSERT INTO t(a) VALUES (old.a + new.a); SELECT RAISE(IGNORE); END",
    "CREATE TRIGGER three AFTER UPDATE OF a ON t BEGIN DELETE FROM log; END",
    "CREATE TRIGGER four AFTER INSERT ON t BEGIN SELECT RAISE(ABORT, 'no'); END",
    "CREATE TRIGGER five INSTEAD OF DELETE ON v BEGIN DELETE FROM t WHERE a = old.a; END",
];

fn set_off(resolved: &Resolved, write: &Write) -> Vec<String> {
    names(resolved, &write.triggers)
}

fn names(resolved: &Resolved, triggers: &[otf_sqldb_engine::FiredId]) -> Vec<String> {
    let triggers = triggers.iter();
    triggers
        .map(|id| resolved.trigger(*id).trigger.name.to_string())
        .collect()
}

#[test]
fn triggers_come_with_what_sets_them_off() {
    let resolved = resolve(SET_OFF, "INSERT INTO t VALUES (1, 2, 3)");
    let write = resolved.root_write().unwrap();
    // The newest first, as in SQLite.
    assert_eq!(set_off(&resolved, write), ["four", "one"]);
    // Those that these set off, each once though they go round in a circle.
    assert_eq!(resolved.triggers().len(), 3);
    let one = resolved.trigger(write.triggers[1]);
    assert!(one.old.is_none() && one.new.is_some() && one.when.is_some());
    let [Step::Write(update), Step::Query(_)] = one.steps[..] else {
        panic!("{:?}", one.steps);
    };
    let update = resolved.write(update);
    assert_eq!(set_off(&resolved, update), ["two"]);
    let two = resolved.trigger(update.triggers[0]);
    let [Step::Write(insert), Step::Query(_)] = two.steps[..] else {
        panic!("{:?}", two.steps);
    };
    assert_eq!(set_off(&resolved, resolved.write(insert)), ["four", "one"]);

    let of = |sql: &str| {
        let resolved = resolve(SET_OFF, sql);
        set_off(&resolved, resolved.root_write().unwrap())
    };
    assert_eq!(of("UPDATE t SET a = 1"), ["three"]);
    assert_eq!(of("UPDATE t SET c = 1, A = 2"), ["three", "two"]);
    assert_eq!(of("UPDATE t SET rowid = 1"), [""; 0]);
    assert_eq!(of("DELETE FROM t"), [""; 0]);
    let upsert = "INSERT INTO t VALUES (1, 2, 3) ON CONFLICT(a, b) DO UPDATE SET a = 3";
    // Those of the update are with its clause.
    let twice = format!("{upsert} ON CONFLICT DO UPDATE SET b = 4, a = 4");
    assert_eq!(of(&twice), ["four", "one"]);
    let resolved = resolve(SET_OFF, &twice);
    let WriteKind::Insert { upserts, .. } = &resolved.root_write().unwrap().kind else {
        panic!("no insert");
    };
    let own = upserts.iter();
    let own: Vec<_> = own.map(|own| names(&resolved, &own.triggers)).collect();
    assert_eq!(own, [vec!["three"], vec!["three", "two"]]);
}

#[test]
fn a_view_is_written_to_by_its_triggers() {
    let resolved = resolve(SET_OFF, "DELETE FROM v AS x WHERE x.b = 1");
    let write = resolved.root_write().unwrap();
    assert!(matches!(
        resolved.source(write.target).kind,
        SourceKind::Query(_)
    ));
    assert_eq!(set_off(&resolved, write), ["five"]);
    for sql in [
        "INSERT INTO v VALUES (1, 2)",
        "UPDATE v SET a = 1",
        "DELETE FROM fixed",
        "DELETE FROM fixed RETURNING a",
    ] {
        refused(SET_OFF, sql, "because it is a view");
    }
    // It has no row numbers to write to.
    let update = "CREATE TRIGGER r INSTEAD OF UPDATE ON v BEGIN SELECT 1; END";
    refused(&[update], "UPDATE v SET rowid = 1", "no such column");
}

#[test]
fn mistakes_in_triggers_name_them() {
    let trigger = |body: &str| format!("CREATE TRIGGER r AFTER INSERT ON log BEGIN {body}; END");
    let insert = "INSERT INTO log VALUES (1, 2)";
    for (body, why) in [
        ("SELECT old.n", "no such column: old.n"),
        ("SELECT new.x", "no such column: new.x"),
        ("SELECT n", "no such column: n"),
        ("SELECT main.new.n", "no such column"),
        ("DELETE FROM nosuch", "no such table: nosuch"),
        ("SELECT ?", "parameters cannot stand in the schema"),
        ("INSERT INTO log VALUES (1)", "has 2 columns but 1"),
    ] {
        let trigger = trigger(body);
        refused(&[&trigger], insert, why);
        refused(&[&trigger], insert, ", in the trigger r");
        // What does not set it off does not see it.
        resolve(&[&trigger], "DELETE FROM log");
    }
    refused(&[], "SELECT RAISE(ABORT, 'x')", "trigger");
    refused(&[], "SELECT new.a FROM t", "no such column: new.a");
    // Views and subqueries in it: only the second is a part of it.
    resolve(&[&trigger("SELECT (SELECT new.n FROM t)")], insert);
    resolve(&[&trigger("SELECT 1 LIMIT new.n")], insert);
    let view = "CREATE VIEW sees AS SELECT new.n FROM t";
    let uses = trigger("SELECT * FROM sees");
    refused(&[view, &uses], insert, "in the view sees");
}

#[test]
fn tables_bring_their_expressions() {
    let resolved = resolve(&[], "INSERT INTO g(id) VALUES (1)");
    let [table] = resolved.tables() else {
        panic!("{} tables", resolved.tables().len());
    };
    let calculated: Vec<_> = table.generated.iter().map(Option::is_some).collect();
    assert_eq!(calculated, [false, false, true, true]);
    let values = table.values.as_ref().unwrap();
    assert!(values.defaults[0].is_none() && values.defaults[1].is_some());
    assert_eq!(values.checks.len(), 1);
    assert_eq!(table.indexes.as_ref().unwrap().len(), 0);

    // Reading needs only what is read, and what that needs.
    let count = |sql: &str| {
        let resolved = resolve(&[], sql);
        let tables = resolved.tables();
        assert!(tables.iter().all(|table| table.values.is_none()));
        let all = tables.iter().flat_map(|table| &table.generated);
        all.filter(|value| value.is_some()).count()
    };
    assert_eq!(count("SELECT a FROM g"), 0);
    assert_eq!(count("SELECT b FROM g"), 1);
    assert_eq!(count("SELECT d FROM g"), 2);
    assert_eq!(count("DELETE FROM g"), 0);
    assert_eq!(count("DELETE FROM g RETURNING a"), 2);

    let resolved = resolve(&[], "DELETE FROM t");
    let indexes = resolved.tables()[0].indexes.as_ref().unwrap();
    // The key, and the row number.
    assert_eq!(indexes[0].parts.len(), 3);
}

#[test]
fn definitions_have_rules_of_their_own() {
    let table = |rest: &str| format!("CREATE TABLE x(id INTEGER PRIMARY KEY, a, {rest})");
    let insert = "INSERT INTO x(a) VALUES (1)";
    for (rest, why) in [
        ("b AS (c), c AS (b)", "generated column loop on \"b\""),
        ("b AS (b)", "generated column loop on \"b\""),
        ("b AS (b + c), c AS (a)", "generated column loop on \"b\""),
        (
            "b AS (random())",
            "non-deterministic functions prohibited in generated",
        ),
        ("b AS (CURRENT_TIME)", "non-deterministic"),
        (
            "b AS (x.a)",
            "\".\" operator prohibited in generated columns",
        ),
        ("b AS (rowid)", "no such column: rowid"),
        (
            "b AS ((SELECT 1))",
            "subqueries prohibited in generated columns",
        ),
        ("b AS (a IN t)", "subqueries prohibited"),
        ("b AS (max(a))", "misuse"),
        ("CHECK (nosuch)", "no such column: nosuch"),
        (
            "CHECK (EXISTS (SELECT 1))",
            "subqueries prohibited in CHECK",
        ),
        ("CHECK (a = ?)", "parameters"),
    ] {
        refused(&[&table(rest)], insert, why);
    }
    for rest in [
        "b AS (id + a)",
        "CHECK (x.a < rowid AND random())",
        "b DEFAULT (random()), c DEFAULT CURRENT_TIME, d DEFAULT word",
        "CHECK (a <> \"old\")",
    ] {
        resolve(&[&table(rest)], insert);
    }
    // One that is not read does no harm to a query.
    let loops = table("b AS (c), c AS (b), d AS (a)");
    resolve(&[&loops], "SELECT a, d FROM x");
    refused(&[&loops], "SELECT c FROM x", "loop");
    refused(
        &[&loops],
        "SELECT c FROM x",
        "the definition of x is damaged",
    );
}

#[test]
fn the_host_is_asked_about_what_is_written() {
    assert_eq!(
        asked(&[], "INSERT INTO t(a) SELECT n FROM log"),
        ["insert t", "log", "log.n"]
    );
    assert_eq!(
        asked(&[], "UPDATE g SET rowid = a, a = 1 WHERE id"),
        ["update g.id", "g.a", "update g.a", "g.id"]
    );
    assert_eq!(asked(&[], "DELETE FROM t RETURNING b"), ["delete t", "t.b"]);
    let upsert = "INSERT INTO t(a) VALUES (1) ON CONFLICT(a, b) DO UPDATE SET c = excluded.c";
    assert_eq!(asked(&[], upsert), ["insert t", "t.a", "t.b", "update t.c"]);
    // What a calculated column reads is read by who reads it.
    assert_eq!(
        asked(&[], "SELECT d FROM g"),
        [
            "g",
            "g.d",
            "g.b in the table g",
            "abs() in the table g",
            "g.a in the table g"
        ]
    );
    // Even if the statement also has to keep it up, which is not asked about.
    assert_eq!(asked(&[], "INSERT INTO g(id) VALUES (1)"), ["insert g"]);
    let insert = "INSERT INTO g(id) VALUES (1) RETURNING b";
    assert!(asked(&[], insert).contains(&"g.a in the table g".to_owned()));
    // An insert into a view does not read it.
    let instead = "CREATE TRIGGER r INSTEAD OF INSERT ON v BEGIN \
                   INSERT INTO log VALUES (new.a, 1); END";
    assert_eq!(
        asked(&[instead], "INSERT INTO v VALUES (1, 2)"),
        [
            "insert v",
            "insert log in the trigger r",
            "v.a in the trigger r",
        ]
    );
}

#[test]
fn a_refusal_anywhere_refuses_the_statement() {
    let trigger = "CREATE TRIGGER r AFTER DELETE ON t BEGIN UPDATE w SET a = old.c; END";
    let no = |action: Action<'static>| {
        let policy = move |access: &Access<'_>| access.action != action;
        let result = with(
            &schema(&[trigger]),
            "DELETE FROM t",
            &policy,
            &QueryLimits::default(),
        );
        let error = result.unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Denied(_)), "{error}");
        error.to_string()
    };
    assert_eq!(no(Action::Delete("t")), "not allowed: deleting from t");
    assert_eq!(
        no(Action::Update {
            table: "w",
            column: "a"
        }),
        "not allowed: updating w.a, in the trigger r"
    );
    no(Action::ReadColumn {
        table: "t",
        column: "c",
    });
}

#[test]
fn ready_made_policies() {
    let kinds = |policy: &dyn Policy, sql: &str| {
        let instead = "CREATE TRIGGER r AFTER INSERT ON log BEGIN SELECT 1; END";
        match with(&schema(&[instead]), sql, policy, &QueryLimits::default()) {
            Ok(_) => "yes",
            Err(error) => match error.kind {
                ErrorKind::Denied(_) => "no",
                // Allowed, and then not there yet.
                ErrorKind::Unsupported(_) => "yes",
                _ => panic!("{sql}: {error}"),
            },
        }
    };
    for (sql, read_only, no_schema_changes) in [
        ("SELECT max(a) FROM v", "yes", "yes"),
        ("BEGIN", "yes", "yes"),
        ("SAVEPOINT x", "yes", "yes"),
        ("PRAGMA user_version", "yes", "yes"),
        ("PRAGMA user_version = 1", "no", "yes"),
        ("PRAGMA Table_Info(t)", "yes", "yes"),
        ("PRAGMA index_list = t", "yes", "yes"),
        ("PRAGMA Optimize", "no", "yes"),
        ("INSERT INTO log VALUES (1, 2)", "no", "yes"),
        ("UPDATE log SET n = 1", "no", "yes"),
        ("DELETE FROM log", "no", "yes"),
        ("VACUUM", "no", "yes"),
        ("REINDEX", "no", "yes"),
        ("ANALYZE", "no", "yes"),
        ("CREATE TABLE x(a)", "no", "no"),
        ("CREATE VIRTUAL TABLE x USING fts5(a)", "no", "no"),
        ("CREATE INDEX x ON t(a)", "no", "no"),
        ("CREATE VIEW x AS SELECT 1", "no", "no"),
        (
            "CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END",
            "no",
            "no",
        ),
        ("DROP TABLE t", "no", "no"),
        ("ALTER TABLE t RENAME TO x", "no", "no"),
    ] {
        assert_eq!(kinds(&ReadOnly, sql), read_only, "{sql}");
        assert_eq!(kinds(&NoSchemaChanges, sql), no_schema_changes, "{sql}");
    }
}

#[test]
fn chains_of_triggers_are_no_recursion() {
    let mut more = Vec::new();
    for one in 0..3000 {
        more.push(format!("CREATE TABLE c{one}(a)"));
    }
    for one in 0..2999 {
        let next = one + 1;
        more.push(format!(
            "CREATE TRIGGER r{one} AFTER INSERT ON c{one} BEGIN INSERT INTO c{next} VALUES (new.a); END"
        ));
    }
    let more: Vec<&str> = more.iter().map(String::as_str).collect();
    let resolved = resolve(&more, "INSERT INTO c0 VALUES (1)");
    assert_eq!(resolved.triggers().len(), 2999);
}

#[test]
fn work_on_large_upserts_is_limited() {
    // Every term is compared with every part, for each clause.
    let columns: Vec<_> = (0..1500).map(|one| format!("c{one}")).collect();
    let table = format!("CREATE TABLE x({0}, UNIQUE ({0}))", columns.join(", "));
    let back: Vec<_> = columns.iter().rev().map(String::as_str).collect();
    let on = format!(" ON CONFLICT({}) DO NOTHING", back.join(", "));
    let sql = format!("INSERT INTO x(c0) VALUES (1){on}");
    let result = with(
        &schema(&[&table, "AUTOINDEX x 1"]),
        &sql,
        &AllowAll,
        &QueryLimits::default(),
    );
    let error = result.unwrap_err();
    assert!(matches!(error.kind, ErrorKind::Limit(_)), "{error}");
}
