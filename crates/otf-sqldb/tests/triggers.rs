//! Triggers: when they run, what they see, and how they stop. What is expected is what
//! SQLite 3.46.1 answered to the same statements, unless a comment says otherwise.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use otf_sqldb::{Access, Action, Connection, Database, ErrorCode, MemoryStorage, Options, Value};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

fn database(options: Options) -> Db {
    Database::open(MemoryStorage::default(), options).unwrap()
}

fn recursive() -> Options {
    let mut options = Options::default();
    options.recursive_triggers = true;
    options
}

fn show(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => format!("{value:?}"),
        Value::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        Value::Blob(bytes) => format!("{bytes:02x?}"),
    }
}

/// The rows of a statement, as `a b | c d`.
fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

/// What was logged since the last time, without what stands at the end for nothing.
fn log(conn: &mut Conn<'_>) -> String {
    let found = rows(conn, "SELECT a, b, c, d FROM log ORDER BY n");
    conn.execute("DELETE FROM log", &[]).unwrap();
    let rows = found.split(" | ");
    let rows = rows.map(|row| row.trim_end_matches(" NULL"));
    rows.collect::<Vec<_>>().join(" | ")
}

fn fails(conn: &mut Conn<'_>, sql: &str) -> (ErrorCode, String) {
    let error = conn.execute_script(sql).unwrap_err();
    (error.code(), error.to_string())
}

const LOG: &str = "CREATE TABLE log(n INTEGER PRIMARY KEY, a, b, c, d);";
const TABLE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a REAL, b DEFAULT 7);";

fn set_up(conn: &mut Conn<'_>, sql: &str) {
    conn.execute_script(LOG).unwrap();
    conn.execute_script(sql).unwrap();
}

/// The numbers that a connection counts.
const COUNTS: &str = "SELECT changes(), total_changes(), last_insert_rowid()";

#[test]
fn an_insert_shows_the_row_before_and_after() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE}
            CREATE TRIGGER x BEFORE INSERT ON t BEGIN
                INSERT INTO log(a, b, c, d) VALUES (new.id, new.rowid, new.a, new.b); END;
            CREATE TRIGGER y AFTER INSERT ON t BEGIN
                INSERT INTO log(a, b, c, d) VALUES (new.id, new.rowid, new.a, last_insert_rowid());
            END;"
        ),
    );
    // Before it there is no number yet, but the values are as the columns take them.
    conn.execute("INSERT INTO t(a) VALUES ('3')", &[]).unwrap();
    let with = "INSERT INTO t(id, a) VALUES ('9', 4)
        RETURNING *, (SELECT count(*) FROM log)";
    // `RETURNING` looks before the triggers that run after.
    assert_eq!(rows(&mut conn, with), "9 4.0 7 3");
    assert_eq!(rows(&mut conn, COUNTS), "1 6 9");
    assert_eq!((conn.changes(), conn.total_changes()), (1, 6));
    assert_eq!(
        log(&mut conn),
        "-1 -1 3.0 7 | 1 1 3.0 1 | 9 9 4.0 7 | 9 9 4.0 9"
    );
}

#[test]
fn the_newest_runs_first_and_all_before_come_first() {
    let db = database(Options::default());
    let mut conn = db.connect();
    let make = |name: &str, time: &str| {
        format!(
            "CREATE TRIGGER {name} {time} INSERT ON t BEGIN INSERT INTO log(a) VALUES ('{name}'); END;"
        )
    };
    let all = [
        make("a1", "AFTER"),
        make("b1", ""),
        make("a2", "AFTER"),
        make("b2", "BEFORE"),
    ];
    set_up(&mut conn, &(TABLE.to_owned() + &all.concat()));
    conn.execute("INSERT INTO t(a) VALUES (1)", &[]).unwrap();
    assert_eq!(log(&mut conn), "b2 | b1 | a2 | a1");
}

#[test]
fn changes_are_counted_as_sqlite_does() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} INSERT INTO t VALUES (1, 1, 1), (2, 2, 2), (3, 3, 3);
            CREATE TRIGGER y AFTER UPDATE ON t BEGIN
                INSERT INTO log(a, b, c, d)
                    VALUES (changes(), total_changes(), last_insert_rowid(), new.id);
                INSERT INTO log(a, b, c, d)
                    SELECT changes(), total_changes(), last_insert_rowid(), new.id
                    UNION ALL SELECT 0, 0, 0, 0;
            END;"
        ),
    );
    conn.execute("UPDATE t SET a = 0 WHERE id < 3", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, COUNTS), "2 11 3");
    assert_eq!(
        log(&mut conn),
        "3 3 3 1 | 1 4 1 1 | 0 0 0 0 | 3 6 3 2 | 1 7 4 2 | 0 0 0 0"
    );
}

#[test]
fn what_failed_is_counted_by_what_stays() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE t(a UNIQUE); CREATE TABLE l(a);
        CREATE TABLE d(a REFERENCES t(a) DEFERRABLE INITIALLY DEFERRED);
        CREATE TRIGGER r AFTER INSERT ON t BEGIN INSERT INTO l VALUES (1), (2); END;
        INSERT INTO t VALUES (1), (2);",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, COUNTS), "2 6 2");
    // SQLite counts what the trigger did, though it is undone.
    fails(&mut conn, "INSERT INTO t VALUES (3), (1)");
    assert_eq!(rows(&mut conn, COUNTS), "0 6 2");
    fails(&mut conn, "INSERT OR FAIL INTO t VALUES (3), (4), (1)");
    assert_eq!(rows(&mut conn, COUNTS), "2 12 4");
    // The row is there until the end, where its key is found broken.
    fails(&mut conn, "INSERT INTO d VALUES (7)");
    assert_eq!((conn.changes(), conn.total_changes()), (0, 12));
    fails(&mut conn, "SELECT nosuch");
    // It fails in the trigger of the second row.
    conn.execute_script(
        "DELETE FROM t; CREATE UNIQUE INDEX i ON l(a) WHERE a > 5;
        CREATE TRIGGER q AFTER INSERT ON t BEGIN INSERT INTO l VALUES (0), (6); END;",
    )
    .unwrap();
    let before = conn.total_changes();
    fails(&mut conn, "INSERT OR FAIL INTO t VALUES (10), (11), (12)");
    assert_eq!((conn.changes(), conn.total_changes()), (2, before + 6));
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "2");
}

#[test]
fn values_of_a_row_have_no_type_to_prefer() {
    // Also through a query, but the row number does.
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, i INT, x TEXT COLLATE nocase);
        CREATE TRIGGER r AFTER INSERT ON t BEGIN
            INSERT INTO log(a, b, c, d) VALUES (new.i = '1', new.x = 1, new.id = '1', new.x = 'A');
            INSERT INTO log(a, b, c, d)
                SELECT v = '1', (SELECT new.i) = '1', new.rowid = '1', new.i IN ('1')
                FROM (SELECT new.i AS v);
            INSERT INTO log(a) SELECT i = '1' FROM t;
        END;
        INSERT INTO t VALUES (1, 1, 'a')",
    );
    assert_eq!(log(&mut conn), "0 0 1 1 | 0 0 1 0 | 1");
}

#[test]
fn an_update_shows_both_rows_and_can_be_limited_to_columns() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} INSERT INTO t VALUES (1, 1, 1), (2, 2, 2);
            CREATE TRIGGER x BEFORE UPDATE OF b, A ON t WHEN old.a IS NOT new.a BEGIN
                INSERT INTO log(a, b, c, d) VALUES (old.id, new.id, old.a, new.a); END;"
        ),
    );
    conn.execute_script("UPDATE t SET id = id + 10; UPDATE t SET a = a")
        .unwrap();
    assert_eq!(log(&mut conn), "");
    conn.execute("UPDATE t SET a = '5', id = 20 WHERE id = 11", &[])
        .unwrap();
    assert_eq!(log(&mut conn), "11 20 1.0 5.0");
}

#[test]
fn a_trigger_can_change_or_remove_the_row_that_sets_it_off() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} CREATE INDEX i ON t(b, a);
            INSERT INTO t VALUES (1, 1, 1), (2, 2, 2);
            CREATE TRIGGER x BEFORE UPDATE OF a ON t BEGIN
                UPDATE t SET b = b + 10 WHERE id = new.id; END;
            CREATE TRIGGER y AFTER UPDATE OF a ON t BEGIN
                INSERT INTO log(a, b, c) VALUES (old.b, new.b, new.a); END;"
        ),
    );
    conn.execute("UPDATE t SET a = a + 1", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 2.0 11 | 2 3.0 12");
    assert_eq!(log(&mut conn), "1 11 2.0 | 2 12 3.0");
    conn.execute_script(
        "DROP TRIGGER x; CREATE TRIGGER x BEFORE UPDATE ON t BEGIN DELETE FROM t WHERE id = 2; END;",
    )
    .unwrap();
    assert_eq!(conn.execute("UPDATE t SET a = 0", &[]).unwrap(), 1);
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 0.0 11");
    // A row that a trigger removed is not deleted again.
    conn.execute_script(
        "INSERT INTO t VALUES (2, 2, 2), (3, 3, 3);
        CREATE TRIGGER z BEFORE DELETE ON t BEGIN DELETE FROM t WHERE id = old.id + 1; END;",
    )
    .unwrap();
    assert_eq!(conn.execute("DELETE FROM t", &[]).unwrap(), 2);
    assert_eq!(rows(&mut conn, "PRAGMA integrity_check"), "ok");
}

#[test]
fn raise_ignore_leaves_the_row_alone() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} INSERT INTO t VALUES (1, 1, 1), (2, 2, 2);
            CREATE TRIGGER x BEFORE DELETE ON t WHEN old.id = 1 BEGIN SELECT raise(IGNORE); END;
            CREATE TRIGGER y AFTER INSERT ON t BEGIN
                SELECT RAISE(IGNORE); INSERT INTO log(a) VALUES ('y'); END;
            CREATE TRIGGER z AFTER INSERT ON t BEGIN INSERT INTO log(a) VALUES ('z'); END;"
        ),
    );
    assert_eq!(conn.execute("DELETE FROM t", &[]).unwrap(), 1);
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 1.0 1");
    // After the row is written it only keeps the older triggers from running.
    let insert = "INSERT INTO t VALUES (5, 5, 5), (6, 6, 6) RETURNING id";
    assert_eq!(rows(&mut conn, insert), "5 | 6");
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "3");
    assert_eq!(log(&mut conn), "z | z");
}

#[test]
fn raise_undoes_what_it_says() {
    let make = |how: &str| {
        format!(
            "{TABLE} CREATE TRIGGER x BEFORE INSERT ON t WHEN new.a = 2 BEGIN
                SELECT RAISE({how}, 'no ' || new.a); END;"
        )
    };
    for (how, left) in [
        ("ABORT", Some("1")),
        ("FAIL", Some("2")),
        ("ROLLBACK", None),
    ] {
        let db = database(Options::default());
        let mut conn = db.connect();
        set_up(&mut conn, &make(how));
        conn.execute_script("BEGIN; INSERT INTO t(a) VALUES (0)")
            .unwrap();
        let failed = fails(&mut conn, "INSERT INTO t(a) VALUES (1), (2), (3)");
        assert_eq!(failed, (ErrorCode::Raised, "no 2.0".to_owned()));
        let there = rows(&mut conn, "SELECT count(*) FROM t");
        assert_eq!(there, left.unwrap_or("0"), "{how}");
        assert_eq!(conn.execute("COMMIT", &[]).is_ok(), left.is_some(), "{how}");
    }
}

#[test]
fn a_failure_that_keeps_rows_must_keep_no_broken_key() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE p(id INTEGER PRIMARY KEY); CREATE TABLE c(p REFERENCES p);
        CREATE TRIGGER x AFTER INSERT ON c WHEN new.p = 2 BEGIN
            SELECT RAISE(FAIL, 'stop'); END;",
    );
    let failed = fails(&mut conn, "INSERT INTO c VALUES (1), (2)");
    assert_eq!(failed.0, ErrorCode::ForeignKeyViolation);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "0");
    // A trigger can also make the parent that is missing.
    conn.execute_script(
        "CREATE TRIGGER y AFTER INSERT ON c BEGIN INSERT OR IGNORE INTO p VALUES (new.p); END;",
    )
    .unwrap();
    let failed = fails(&mut conn, "INSERT INTO c VALUES (1), (2)");
    assert_eq!(failed, (ErrorCode::Raised, "stop".to_owned()));
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "2");
}

#[test]
fn or_outside_goes_before_or_inside() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} CREATE TABLE u(k UNIQUE, v); INSERT INTO u VALUES (1, 'old');
            CREATE TRIGGER x AFTER INSERT ON t BEGIN INSERT INTO u VALUES (1, new.id); END;"
        ),
    );
    let unique = ErrorCode::UniqueViolation;
    assert_eq!(fails(&mut conn, "INSERT INTO t(a) VALUES (1)").0, unique);
    conn.execute("INSERT OR IGNORE INTO t(a) VALUES (1)", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM u"), "1 old");
    conn.execute("INSERT OR REPLACE INTO t(a) VALUES (1)", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM u"), "1 2");
    conn.execute_script(
        "DROP TRIGGER x; CREATE TRIGGER x AFTER INSERT ON t BEGIN
            INSERT OR IGNORE INTO u VALUES (1, new.id); END;",
    )
    .unwrap();
    conn.execute("INSERT INTO t(a) VALUES (1)", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM u"), "1 2");
    let abort = "INSERT OR ABORT INTO t(a) VALUES (1)";
    assert_eq!(fails(&mut conn, abort).0, unique);
}

const DELETES: &str = "INSERT INTO t VALUES (1, 1, 1);
    CREATE TRIGGER x BEFORE DELETE ON t BEGIN INSERT INTO log(a, b) VALUES ('before', old.id); END;
    CREATE TRIGGER y AFTER DELETE ON t BEGIN INSERT INTO log(a, b) VALUES ('after', old.id); END;";

#[test]
fn a_replaced_row_sets_off_triggers_only_when_asked() {
    for (options, logged) in [
        (Options::default(), ""),
        (recursive(), "before 1 | after 1"),
    ] {
        let db = database(options);
        let mut conn = db.connect();
        set_up(&mut conn, &(TABLE.to_owned() + DELETES));
        conn.execute("REPLACE INTO t VALUES (1, 2, 3)", &[])
            .unwrap();
        // The row that goes away is not counted.
        assert_eq!(conn.changes(), 1);
        assert_eq!(log(&mut conn), logged);
        conn.execute_script("INSERT INTO t VALUES (2, 2, 2); UPDATE OR REPLACE t SET id = 1")
            .unwrap();
        assert_eq!(log(&mut conn), logged);
        assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 2.0 2");
    }
}

#[test]
fn a_trigger_can_keep_a_row_from_being_replaced() {
    let db = database(recursive());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE t(a UNIQUE, b); INSERT INTO t VALUES (1, 1);
        CREATE TRIGGER x BEFORE DELETE ON t BEGIN SELECT RAISE(IGNORE); END;",
    );
    let failed = fails(&mut conn, "REPLACE INTO t VALUES (1, 2)");
    assert_eq!(failed.0, ErrorCode::UniqueViolation);
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 1");
}

#[test]
fn a_trigger_sets_off_itself_only_when_asked() {
    let own = "CREATE TRIGGER x AFTER INSERT ON t WHEN new.id < 9 BEGIN
        INSERT INTO t VALUES (new.id + 1, 0, 0); END;";
    for (recurses, counts) in [("OFF", "2 1 2 5"), ("ON", "5 1 5 5")] {
        let db = database(Options::default());
        let mut conn = db.connect();
        set_up(&mut conn, &(TABLE.to_owned() + own));
        conn.execute_script(&format!("PRAGMA recursive_triggers = {recurses}"))
            .unwrap();
        let set = i64::from(recurses == "ON").to_string();
        assert_eq!(rows(&mut conn, "PRAGMA recursive_triggers"), set);
        conn.execute("INSERT INTO t VALUES (5, 0, 0)", &[]).unwrap();
        let sql = "SELECT count(*), changes(), total_changes(), last_insert_rowid() FROM t";
        assert_eq!(rows(&mut conn, sql), counts);
    }
}

#[test]
fn each_run_of_a_trigger_has_values_of_its_own() {
    // It goes on after it set off itself, twice each time, and still knows its row.
    let db = database(recursive());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE tree(id INTEGER PRIMARY KEY, up);
        CREATE TABLE sizes(id, below);
        INSERT INTO tree VALUES (1, NULL), (2, 1), (3, 1), (4, 2), (5, 2), (6, 3);
        CREATE TRIGGER x AFTER DELETE ON tree BEGIN
            INSERT INTO log(a, b) VALUES ('go', old.id);
            DELETE FROM tree WHERE up = old.id;
            INSERT INTO log(a, b, c) SELECT 'end', old.id, count(*) FROM tree;
        END;",
    );
    conn.execute("DELETE FROM tree WHERE id = 1", &[]).unwrap();
    assert_eq!(
        log(&mut conn),
        "go 1 | go 2 | go 4 | end 4 3 | go 5 | end 5 2 | end 2 2 \
         | go 3 | go 6 | end 6 0 | end 3 0 | end 1 0"
    );
}

#[test]
fn a_trigger_without_end_is_stopped() {
    let endless = "CREATE TRIGGER x AFTER INSERT ON t BEGIN
        INSERT INTO t VALUES (new.id + 1, 0, 0); END;";
    let mut few = recursive();
    few.running.triggers = 7;
    let mut little = recursive();
    little.running.triggers = usize::MAX;
    little.running.memory = 1 << 20;
    for options in [recursive(), few, little] {
        let most = options.running.triggers;
        let db = database(options);
        let mut conn = db.connect();
        set_up(&mut conn, &(TABLE.to_owned() + endless));
        let (code, _) = fails(&mut conn, "INSERT INTO t VALUES (5, 0, 0)");
        assert_eq!(code, ErrorCode::LimitExceeded);
        assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "0");
        if most < 1000 {
            // One that ends just in time.
            let end = 5 + most - 1;
            conn.execute_script(&format!(
                "DROP TRIGGER x; CREATE TRIGGER x AFTER INSERT ON t WHEN new.id < {end} BEGIN
                    INSERT INTO t VALUES (new.id + 1, 0, 0); END;
                INSERT INTO t VALUES (5, 0, 0)"
            ))
            .unwrap();
            let there = rows(&mut conn, "SELECT count(*) FROM t");
            assert_eq!(there, most.to_string());
            // One that goes one deeper.
            conn.execute("DELETE FROM t", &[]).unwrap();
            let deeper = fails(&mut conn, "INSERT INTO t VALUES (4, 0, 0)");
            assert_eq!(deeper.0, ErrorCode::LimitExceeded);
            // Those that end make room for others.
            conn.execute_script(
                "DROP TRIGGER x;
                CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT 1; END;
                WITH RECURSIVE k(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM k WHERE x < 500)
                    INSERT INTO t(id) SELECT x FROM k",
            )
            .unwrap();
            assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "500");
        }
    }
}

const FAMILY: &str = "CREATE TABLE p(id INTEGER PRIMARY KEY);
    CREATE TABLE c(id INTEGER PRIMARY KEY, p REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE);
    CREATE TABLE g(c REFERENCES c ON DELETE CASCADE);
    INSERT INTO p VALUES (1), (2);
    INSERT INTO c VALUES (1, 1), (2, 1), (3, 2);
    INSERT INTO g VALUES (1), (2), (2);";

#[test]
fn foreign_keys_set_off_triggers_row_by_row() {
    let db = database(Options::default());
    let mut conn = db.connect();
    let mut sql = FAMILY.to_owned();
    for table in ["p", "c", "g"] {
        for time in ["BEFORE", "AFTER"] {
            sql += &format!(
                "CREATE TRIGGER {table}{time} {time} DELETE ON {table} BEGIN
                    INSERT INTO log(a, b, c)
                        VALUES ('{table}{time}', old.rowid, (SELECT count(*) FROM {table}));
                END;"
            );
        }
    }
    sql += "CREATE TRIGGER cu AFTER UPDATE OF p ON c BEGIN
        INSERT INTO log(a, b, c) VALUES ('cu', old.p, new.p); END;";
    set_up(&mut conn, &sql);
    conn.execute("DELETE FROM p WHERE id = 1", &[]).unwrap();
    assert_eq!((conn.changes(), conn.total_changes()), (1, 26));
    assert_eq!(
        log(&mut conn),
        "pBEFORE 1 2 | cBEFORE 1 3 | gBEFORE 1 3 | gAFTER 1 2 | cAFTER 1 2 \
         | cBEFORE 2 2 | gBEFORE 2 2 | gAFTER 2 1 | gBEFORE 3 1 | gAFTER 3 0 | cAFTER 2 1 \
         | pAFTER 1 1"
    );
    conn.execute("UPDATE p SET id = 7", &[]).unwrap();
    assert_eq!(log(&mut conn), "cu 2 7");
}

#[test]
fn an_insert_does_not_read_what_its_triggers_add() {
    // More than a page, of which a cursor would hold a copy.
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE s(x); CREATE TABLE t(x);
        WITH RECURSIVE k(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM k WHERE x < 3000)
            INSERT INTO s SELECT x FROM k;
        CREATE TRIGGER x AFTER INSERT ON t WHEN new.x <= 3000 BEGIN
            INSERT INTO s VALUES (new.x + 3000); END;",
    );
    conn.execute("INSERT INTO t SELECT x FROM s", &[]).unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT count(*), max(x) FROM t"),
        "3000 3000"
    );
    assert_eq!(
        rows(&mut conn, "SELECT count(*), max(x) FROM s"),
        "6000 6000"
    );
}

#[test]
fn a_foreign_key_that_updates_goes_before_or() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{FAMILY} CREATE TABLE once(x UNIQUE); INSERT INTO once VALUES (1);
            CREATE TRIGGER x AFTER UPDATE ON c BEGIN INSERT OR IGNORE INTO once VALUES (1); END;
            CREATE TRIGGER y AFTER DELETE ON c BEGIN INSERT OR IGNORE INTO once VALUES (1); END;"
        ),
    );
    // As in SQLite, one that deletes does not.
    let (code, _) = fails(&mut conn, "UPDATE p SET id = 9 WHERE id = 2");
    assert_eq!(code, ErrorCode::UniqueViolation);
    conn.execute("DELETE FROM p WHERE id = 2", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "2");
}

#[test]
fn what_is_done_gives_its_memory_back() {
    let mut little = Options::default();
    little.running.memory = 1 << 20;
    let db = database(little);
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} CREATE TRIGGER x AFTER INSERT ON t BEGIN
                UPDATE t SET a = new.id WHERE id = new.id; END;
            CREATE TABLE p(id INTEGER PRIMARY KEY);
            CREATE TABLE c(p REFERENCES p DEFERRABLE INITIALLY DEFERRED);"
        ),
    );
    let many = "WITH RECURSIVE k(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM k WHERE x <";
    conn.execute(
        &format!("{many} 5000) INSERT INTO t(id) SELECT x FROM k"),
        &[],
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(a) FROM t"), "5000");
    // Keys that wait for their parent take some.
    let keys = format!("{many} 50000) INSERT INTO c SELECT x FROM k");
    let (code, why) = fails(&mut conn, &keys);
    assert_eq!(code, ErrorCode::LimitExceeded, "{why}");
    assert!(why.contains("memory"), "{why}");
}

#[test]
fn a_trigger_can_change_the_count_of_row_numbers() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a); INSERT INTO t VALUES (9, 0);
        CREATE TRIGGER x AFTER INSERT ON t WHEN new.a BEGIN
            UPDATE sqlite_sequence SET seq = 50; END;
        INSERT INTO t VALUES (5, 1); INSERT INTO t(a) VALUES (0);",
    );
    assert_eq!(rows(&mut conn, "SELECT max(id) FROM t"), "51");
}

#[test]
fn a_trigger_can_keep_a_foreign_key_from_acting() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{FAMILY} CREATE TRIGGER x BEFORE DELETE ON c WHEN old.id = 2 BEGIN
                SELECT RAISE(IGNORE); END;
            CREATE TRIGGER y BEFORE UPDATE ON c WHEN new.p = 9 BEGIN SELECT RAISE(IGNORE); END;"
        ),
    );
    let broken = ErrorCode::ForeignKeyViolation;
    // The second child would stay without a parent.
    assert_eq!(fails(&mut conn, "DELETE FROM p WHERE id = 1").0, broken);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "3");
    conn.execute("DELETE FROM p WHERE id = 2", &[]).unwrap();
    assert_eq!(fails(&mut conn, "UPDATE p SET id = 9").0, broken);
    conn.execute("UPDATE p SET id = 8", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT p FROM c"), "8 | 8");
}

#[test]
fn a_dropped_table_sets_off_what_its_keys_do() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{FAMILY} CREATE TRIGGER x AFTER DELETE ON p BEGIN INSERT INTO log(a) VALUES ('p'); END;
            CREATE TRIGGER y AFTER DELETE ON c BEGIN INSERT INTO log(a, b) VALUES ('c', old.id); END;"
        ),
    );
    conn.execute("DROP TABLE p", &[]).unwrap();
    assert_eq!(log(&mut conn), "c 1 | c 2 | c 3");
    // Its own trigger went with it.
    let left = "SELECT name FROM sqlite_schema WHERE type = 'trigger'";
    assert_eq!(rows(&mut conn, left), "y");
}

#[test]
fn a_cascade_can_be_deeper_than_triggers() {
    // SQLite stops at 1,000.
    let chain = "CREATE TABLE n(id INTEGER PRIMARY KEY, up INTEGER REFERENCES n ON DELETE CASCADE);
        CREATE INDEX i ON n(up);
        WITH RECURSIVE k(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM k WHERE x < 5000)
            INSERT INTO n SELECT x, nullif(x - 1, 0) FROM k;";
    // Those that wait take memory, which is counted.
    let mut little = Options::default();
    little.running.memory = 1 << 20;
    let db = database(little);
    let mut conn = db.connect();
    set_up(&mut conn, chain);
    let (code, why) = fails(&mut conn, "DELETE FROM n WHERE id = 1");
    assert_eq!(code, ErrorCode::LimitExceeded);
    assert!(why.contains("memory"), "{why}");
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM n"), "5000");

    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(&mut conn, chain);
    assert_eq!(conn.execute("DELETE FROM n WHERE id = 1", &[]).unwrap(), 1);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM n"), "0");
    assert_eq!(conn.total_changes(), 10_000);
}

#[test]
fn row_numbers_are_counted_over_the_whole_statement() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a);
        CREATE TRIGGER x AFTER INSERT ON t WHEN new.a < 5 BEGIN
            INSERT INTO t VALUES (100, 9); DELETE FROM t WHERE id = 100; END;",
    );
    conn.execute("INSERT INTO t(a) VALUES (1), (2)", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "1 1 | 101 2");
    assert_eq!(rows(&mut conn, "SELECT * FROM sqlite_sequence"), "t 101");
}

#[test]
fn rows_come_from_before_the_triggers() {
    // One that adds to the table that is read would otherwise never end.
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} CREATE TABLE s(x); INSERT INTO s VALUES (1), (2);
            CREATE TRIGGER x AFTER INSERT ON t BEGIN INSERT INTO s VALUES (new.a * 10); END;"
        ),
    );
    conn.execute("INSERT INTO t(a) SELECT x FROM s", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT x FROM s"), "1 | 2 | 10.0 | 20.0");
}

#[test]
fn what_makes_no_sense_is_refused() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(
        &mut conn,
        &format!(
            "{TABLE} CREATE VIEW v AS SELECT 1 AS a;
            CREATE TRIGGER x AFTER INSERT ON t BEGIN SELECT nosuch; END;"
        ),
    );
    for (head, code) in [
        ("x AFTER INSERT ON t", ErrorCode::Invalid),
        ("X AFTER INSERT ON t", ErrorCode::Invalid),
        ("q AFTER INSERT ON nosuch", ErrorCode::NoSuch),
        ("q AFTER INSERT ON v", ErrorCode::Invalid),
        ("q INSERT ON v", ErrorCode::Invalid),
        ("q INSTEAD OF INSERT ON t", ErrorCode::Invalid),
        ("q INSTEAD OF INSERT ON v", ErrorCode::Unsupported),
        ("q AFTER INSERT ON sqlite_schema", ErrorCode::Invalid),
        ("sqlite_q AFTER INSERT ON t", ErrorCode::Invalid),
        ("temp.q AFTER INSERT ON t", ErrorCode::Unsupported),
        ("other.q AFTER INSERT ON t", ErrorCode::NoSuch),
        // SQLite takes this one, which would never run.
        ("q AFTER UPDATE OF nosuch ON t", ErrorCode::NoSuch),
        ("q AFTER INSERT ON t WHEN ?1", ErrorCode::Invalid),
    ] {
        let sql = format!("CREATE TRIGGER {head} BEGIN SELECT 1; END");
        assert_eq!(fails(&mut conn, &sql).0, code, "{sql}");
    }
    let temporary = "CREATE TEMP TRIGGER q AFTER INSERT ON t BEGIN SELECT 1; END";
    assert_eq!(fails(&mut conn, temporary).0, ErrorCode::Unsupported);
    let again = "CREATE TRIGGER IF NOT EXISTS x AFTER INSERT ON t BEGIN SELECT 1; END";
    conn.execute_script(again).unwrap();
    // What it does is looked at when it runs. The error says where it is.
    let (code, text) = fails(&mut conn, "INSERT INTO t(a) VALUES (1)");
    assert_eq!(code, ErrorCode::NoSuch);
    assert!(
        text.contains("nosuch") && text.contains("the trigger x"),
        "{text}"
    );
    assert_eq!(fails(&mut conn, "DROP TRIGGER nosuch").0, ErrorCode::NoSuch);
    conn.execute_script(
        "DROP TRIGGER IF EXISTS nosuch; DROP TRIGGER X; INSERT INTO t(a) VALUES (1)",
    )
    .unwrap();
}

#[test]
fn the_text_is_kept_as_sqlite_keeps_it() {
    let db = database(Options::default());
    let mut conn = db.connect();
    set_up(&mut conn, TABLE);
    conn.execute_script(
        "create trigger if not exists  main.q2 AFTER DELETE ON t BEGIN SELECT 1; END ;
        CREATE TRIGGER t AFTER DELETE ON t BEGIN SELECT 1;END",
    )
    .unwrap();
    let sql = "SELECT name, tbl_name, rootpage, sql FROM sqlite_schema WHERE type = 'trigger'";
    assert_eq!(
        rows(&mut conn, sql),
        "q2 t 0 CREATE TRIGGER q2 AFTER DELETE ON t BEGIN SELECT 1; END \
         | t t 0 CREATE TRIGGER t AFTER DELETE ON t BEGIN SELECT 1;END"
    );
    // Another connection reads it from there.
    drop(conn);
    let mut conn = db.connect();
    conn.execute_script("INSERT INTO t(a) VALUES (1); DELETE FROM t")
        .unwrap();
}

#[test]
fn the_host_is_asked_about_what_a_trigger_does() {
    for (table, allowed) in [("t", true), ("c", false), ("log", false)] {
        let asked = Arc::new(AtomicBool::new(false));
        let mut options = Options::default();
        let on = Arc::clone(&asked);
        options.policy = Arc::new(move |access: &Access<'_>| {
            let own = matches!(access.action, Action::Delete(name) if name == table);
            !(own && on.load(Ordering::Relaxed))
        });
        let db = database(options);
        let mut conn = db.connect();
        set_up(
            &mut conn,
            &format!(
                "{FAMILY} {TABLE} CREATE TRIGGER x AFTER DELETE ON g BEGIN DELETE FROM log; END;"
            ),
        );
        asked.store(true, Ordering::Relaxed);
        // By way of two foreign keys.
        let done = conn.execute("DELETE FROM p", &[]);
        assert_eq!(done.is_ok(), allowed, "{table}");
        if let Err(error) = done {
            assert_eq!(error.code(), ErrorCode::Denied);
        }
    }
}
