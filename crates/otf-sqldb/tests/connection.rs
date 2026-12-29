//! Statements, transactions and changes of the schema, through a connection.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, ErrorKind, Host, MemoryStorage, Mode,
    NoSchemaChanges, Options, Policy, ReadOnly, SyntaxErrorKind, Value, params,
};
use otf_sqldb_storage::{Reader, Source};

type Db = Database<MemoryStorage>;
type Conn<'d> = Connection<'d, MemoryStorage>;

/// A database, and the storage to look at it from outside.
fn database(options: Options) -> (MemoryStorage, Db) {
    let storage = MemoryStorage::default();
    let db = Database::open(storage.another(), options).unwrap();
    (storage, db)
}

fn new() -> (MemoryStorage, Db) {
    database(Options::default())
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

/// The rows of a query, as `a b | c d`.
fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, &[]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    found.join(" | ")
}

fn error(conn: &mut Conn<'_>, sql: &str) -> String {
    conn.execute_script(sql).unwrap_err().to_string()
}

fn code(conn: &mut Conn<'_>, sql: &str) -> ErrorCode {
    conn.execute_script(sql).unwrap_err().code()
}

/// Our own check of the file, with what is only in the WAL.
fn sound(storage: &MemoryStorage) {
    let reader = Reader::open(storage.another()).unwrap().unwrap();
    assert_eq!(reader.check(9).unwrap(), []);
}

#[test]
fn from_nothing_to_rows() {
    let (storage, db) = new();
    let mut conn = db.connect();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM sqlite_schema"), "0");
    conn.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT UNIQUE, b REAL DEFAULT 1.5)",
        &[],
    )
    .unwrap();
    let insert = "INSERT INTO t (a, b) VALUES (?1, ?2)";
    assert_eq!(conn.execute(insert, &params!["x", 2.5]).unwrap(), 1);
    assert_eq!(conn.execute(insert, &params![None::<&str>, 3]).unwrap(), 1);
    assert_eq!((conn.last_insert_rowid(), conn.total_changes()), (2, 2));
    let updated = conn.execute("UPDATE t SET b = b + 1", &[]).unwrap();
    assert_eq!((updated, conn.changes()), (2, 2));
    assert_eq!(
        rows(&mut conn, "SELECT * FROM t ORDER BY id DESC"),
        "2 NULL 4.0 | 1 x 3.5"
    );
    sound(&storage);

    // Nobody else can open it meanwhile.
    assert!(Database::open(storage.another(), Options::default()).is_err());
    // All of it is there when it is opened again, whether it was closed or not.
    drop(db);
    let db = Database::open(storage.another(), Options::default()).unwrap();
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "2");
    assert!(db.close().unwrap());
    let db = Database::open(storage.another(), Options::default()).unwrap();
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "2");
}

#[test]
fn values_as_they_are() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    let sql = "SELECT 7 AS n, 'é' AS t, x'01ff' AS b, 2.5, NULL, 1, -1, x'ff' || ''";
    let mut found = conn.query(sql, &[]).unwrap();
    assert_eq!(&*found.names()[0], "n");
    let row = found.next().unwrap().unwrap();
    assert_eq!(row.get::<i64>(0).unwrap(), 7);
    assert_eq!(row.get::<u32>(0).unwrap(), 7);
    assert!((row.get::<f64>(0).unwrap() - 7.0).abs() < f64::EPSILON);
    assert_eq!(row.get::<&str>(1).unwrap(), "é");
    assert_eq!(row.get::<String>(1).unwrap(), "é");
    assert_eq!(row.get::<&[u8]>(2).unwrap(), [1, 255]);
    assert_eq!(row.get::<Option<f64>>(3).unwrap(), Some(2.5));
    assert_eq!(row.get::<Option<i64>>(4).unwrap(), None);
    assert!(row.get::<bool>(5).unwrap());
    assert_eq!(row.get::<Value>(6).unwrap(), Value::Integer(-1));
    // Nothing is guessed.
    assert!(row.get::<u32>(6).is_err());
    assert!(row.get::<bool>(0).is_err());
    assert!(row.get::<i64>(1).is_err());
    assert!(row.get::<&str>(7).is_err());
    assert!(row.get::<i64>(8).is_err());
    let error = row.get::<i64>(4).unwrap_err().to_string();
    assert_eq!(error, "column 4, NULL, holds NULL and not an integer");
    assert!(found.next().unwrap().is_none());
    assert!(found.next().unwrap().is_none());
}

#[test]
fn what_is_asked_wrongly() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (a)", &[]).unwrap();
    let two = "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)";
    assert!(conn.execute(two, &[]).is_err());
    assert!(
        conn.execute("INSERT INTO t VALUES (1); nonsense", &[])
            .is_err()
    );
    assert!(conn.execute("SELECT 1", &[]).is_err());
    assert!(conn.query("DELETE FROM t", &[]).is_err());
    assert!(conn.query("", &[]).is_err());
    assert_eq!(conn.execute(" -- nothing\n;", &[]).unwrap(), 0);
    let insert = "INSERT INTO t VALUES (?1)";
    assert!(conn.execute(insert, &[]).is_err());
    assert!(conn.execute(insert, &params![1, 2]).is_err());
    assert!(conn.execute_script(insert).is_err());
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "0");
    for sql in [
        "EXPLAIN SELECT 1",
        "VACUUM",
        "ANALYZE",
        "REINDEX",
        "PRAGMA journal_mode",
        "PRAGMA journal_mode = DELETE",
        "ALTER TABLE t ADD u AS (1)",
        "CREATE TEMP TABLE u (a)",
        "CREATE TABLE temp.u (a)",
        "CREATE TEMP VIEW u AS SELECT 1",
        "CREATE VIRTUAL TABLE u USING fts5(a)",
        "CREATE TEMP TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE TABLE u (a, b AS (a))",
    ] {
        assert_eq!(code(&mut conn, sql), ErrorCode::Unsupported, "{sql}");
    }
}

#[test]
fn another_file_cannot_be_attached() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    for (sql, what) in [
        ("ATTACH 'other.db' AS o", "ATTACH"),
        ("attach database ? AS o", "ATTACH"),
        ("DETACH o", "DETACH"),
        ("DETACH DATABASE o", "DETACH"),
    ] {
        let error = conn.execute(sql, &[]).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Attach, "{sql}");
        let kind = SyntaxErrorKind::Attach(what);
        assert!(matches!(&error.kind, ErrorKind::Syntax(named) if *named == kind));
        assert!(error.to_string().contains(what), "{error}");
        // The same in a script, whose transaction goes on.
        let script = format!("BEGIN; {sql}; COMMIT");
        assert_eq!(
            conn.execute_script(&script).unwrap_err().code(),
            ErrorCode::Attach
        );
        conn.execute("ROLLBACK", &[]).unwrap();
    }
    // What a later version may bring keeps the other code.
    assert_eq!(code(&mut conn, "VACUUM INTO 'x'"), ErrorCode::Unsupported);
    // Neither word is reserved for it.
    conn.execute("CREATE TABLE attach (detach)", &[]).unwrap();
}

#[test]
fn a_script_stops_at_the_first_error() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    let script = "CREATE TABLE t (a UNIQUE);
        INSERT INTO t VALUES (1); SELECT * FROM t;
        INSERT INTO t VALUES (1); INSERT INTO t VALUES (2);";
    assert_eq!(code(&mut conn, script), ErrorCode::UniqueViolation);
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1");
    // The place of an error is one in the script.
    let failed = conn
        .execute_script("INSERT INTO t VALUES (3); SELECT b FROM t")
        .unwrap_err();
    assert_eq!((failed.code(), failed.at), (ErrorCode::NoSuch, Some(33)));
}

#[test]
fn transactions() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (a UNIQUE)", &[]).unwrap();
    let mut tx = conn.begin(Mode::Write).unwrap();
    tx.execute("INSERT INTO t VALUES (1)", &[]).unwrap();
    // Nobody else sees it, and this one does.
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "0");
    assert_eq!(rows(&mut tx, "SELECT count(*) FROM t"), "1");
    // A statement that fails leaves nothing, and the rest stays.
    assert_eq!(
        code(&mut tx, "INSERT INTO t VALUES (2), (1)"),
        ErrorCode::UniqueViolation
    );
    assert!(tx.in_transaction());
    assert!(tx.begin(Mode::Read).is_err());
    tx.commit().unwrap();
    assert!(!conn.in_transaction());
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1");

    // Dropped, it is undone, with changes of the schema.
    let mut tx = conn.begin(Mode::Read).unwrap();
    tx.execute("INSERT INTO t VALUES (3)", &[]).unwrap();
    tx.execute("CREATE TABLE u (b)", &[]).unwrap();
    assert_eq!(rows(&mut tx, "SELECT count(*) FROM u"), "0");
    drop(tx);
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1");
    assert_eq!(code(&mut conn, "SELECT * FROM u"), ErrorCode::NoSuch);
    // One with the same version of the schema, and another table.
    conn.execute("CREATE TABLE w (c)", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM w"), "0");

    conn.begin(Mode::Write).unwrap().roll_back();
    for sql in ["COMMIT", "ROLLBACK", "RELEASE x", "ROLLBACK TO x"] {
        assert_eq!(code(&mut conn, sql), ErrorCode::Invalid, "{sql}");
    }
    sound(&storage);
}

#[test]
fn conflicts_undo_what_they_say() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script("CREATE TABLE t (a UNIQUE); INSERT INTO t VALUES (1)")
        .unwrap();
    // FAIL keeps what came before, also without a transaction around it.
    let fail = "INSERT OR FAIL INTO t VALUES (2), (1), (3)";
    assert_eq!(code(&mut conn, fail), ErrorCode::UniqueViolation);
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1 | 2");
    assert_eq!(rows(&mut db.connect(), "SELECT a FROM t"), "1 | 2");
    // ROLLBACK ends the transaction.
    conn.execute_script("BEGIN; INSERT INTO t VALUES (4)")
        .unwrap();
    let roll_back = "INSERT OR ROLLBACK INTO t VALUES (5), (1)";
    assert_eq!(code(&mut conn, roll_back), ErrorCode::UniqueViolation);
    assert!(!conn.in_transaction());
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1 | 2");
}

#[test]
fn savepoints() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (a)", &[]).unwrap();
    // The first begins a transaction, and its release commits.
    conn.execute_script("SAVEPOINT x; INSERT INTO t VALUES (1); SAVEPOINT y")
        .unwrap();
    conn.execute_script("INSERT INTO t VALUES (2); CREATE TABLE u (b); ROLLBACK TO Y")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1");
    assert_eq!(code(&mut conn, "SELECT * FROM u"), ErrorCode::NoSuch);
    // It is still there, to go back to again.
    conn.execute_script("INSERT INTO t VALUES (3); ROLLBACK TO y; INSERT INTO t VALUES (4)")
        .unwrap();
    assert_eq!(rows(&mut db.connect(), "SELECT count(*) FROM t"), "0");
    conn.execute("RELEASE x", &[]).unwrap();
    assert!(!conn.in_transaction());
    assert_eq!(rows(&mut db.connect(), "SELECT a FROM t"), "1 | 4");

    // Within BEGIN none commits. Of two with one name the newest counts.
    conn.execute_script(
        "BEGIN; SAVEPOINT x; INSERT INTO t VALUES (5); SAVEPOINT x; INSERT INTO t VALUES (6);
         ROLLBACK TO x; RELEASE x; ROLLBACK TO x; INSERT INTO t VALUES (7); RELEASE x",
    )
    .unwrap();
    assert!(conn.in_transaction());
    assert_eq!(code(&mut conn, "RELEASE x"), ErrorCode::Invalid);
    conn.execute("COMMIT", &[]).unwrap();
    assert_eq!(rows(&mut conn, "SELECT a FROM t"), "1 | 4 | 7");

    // One from before the first write, after a read.
    conn.execute_script("SAVEPOINT x; SELECT * FROM t; DELETE FROM t; ROLLBACK TO x")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM t"), "3");
    conn.execute("ROLLBACK", &[]).unwrap();
    sound(&storage);
}

#[test]
fn readers_and_writers() {
    let (_storage, db) = new();
    let (mut one, mut two) = (db.connect(), db.connect());
    one.execute_script("CREATE TABLE t (a); INSERT INTO t VALUES (1)")
        .unwrap();
    // A transaction sees the state it first read.
    let mut reading = two.begin(Mode::Read).unwrap();
    assert_eq!(rows(&mut reading, "SELECT count(*) FROM t"), "1");
    one.execute("INSERT INTO t VALUES (2)", &[]).unwrap();
    assert_eq!(rows(&mut reading, "SELECT count(*) FROM t"), "1");
    let failed = reading
        .execute("INSERT INTO t VALUES (3)", &[])
        .unwrap_err();
    assert_eq!(failed.code(), ErrorCode::BusySnapshot);
    assert!(reading.in_transaction());
    drop(reading);
    assert_eq!(rows(&mut two, "SELECT count(*) FROM t"), "2");
    // So do the rows of a query that is being read.
    let mut open = two.query("SELECT a FROM t", &[]).unwrap();
    assert!(open.next().unwrap().is_some());
    one.execute("DELETE FROM t", &[]).unwrap();
    assert!(open.next().unwrap().is_some());
    assert!(open.next().unwrap().is_none());
    drop(open);
    // The other's change of the schema is seen.
    one.execute_script("DROP TABLE t; CREATE TABLE t (b, c)")
        .unwrap();
    assert_eq!(rows(&mut two, "SELECT count(b) FROM t"), "0");
}

#[test]
fn one_writer_at_a_time() {
    let mut options = Options::default();
    options.busy_timeout = Duration::from_millis(1);
    let (_storage, db) = database(options);
    let (mut one, mut two) = (db.connect(), db.connect());
    one.execute("CREATE TABLE t (a)", &[]).unwrap();
    let writing = one.begin(Mode::Write).unwrap();
    assert_eq!(two.begin(Mode::Write).unwrap_err().code(), ErrorCode::Busy);
    assert_eq!(code(&mut two, "DELETE FROM t"), ErrorCode::Busy);
    assert!(!two.in_transaction());
    assert_eq!(rows(&mut two, "SELECT count(*) FROM t"), "0");
    drop(writing);
    two.execute("DELETE FROM t", &[]).unwrap();
}

#[test]
fn a_foreign_key_is_equal_as_its_parent_says() {
    // A key without a type, whose '1' and 1 are two. Both are 1.0 for the children.
    let (_storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (a UNIQUE); INSERT INTO p VALUES ('1'), (1);
        CREATE TABLE c (b REAL REFERENCES p (a) ON DELETE CASCADE); INSERT INTO c VALUES (1);
        DELETE FROM p WHERE typeof(a) = 'text'",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT b FROM c"), "1.0");
    conn.execute_script("DELETE FROM p").unwrap();
    assert_eq!(rows(&mut conn, "SELECT b FROM c"), "");
    // A key of texts, and children without a type.
    for index in ["", "CREATE INDEX i ON n (b);"] {
        conn.execute_script(&format!(
            "CREATE TABLE t (a TEXT PRIMARY KEY); INSERT INTO t VALUES ('1'), ('2.5'), ('01');
            CREATE TABLE n (b REFERENCES t (a) ON DELETE CASCADE); {index}
            INSERT INTO n VALUES (1), ('1'), (2.5), ('01')"
        ))
        .unwrap();
        let broken = code(&mut conn, "INSERT INTO n VALUES (3)");
        assert_eq!(broken, ErrorCode::ForeignKeyViolation);
        conn.execute("DELETE FROM t WHERE a = '1'", &[]).unwrap();
        assert_eq!(rows(&mut conn, "SELECT b FROM n"), "2.5 | 01");
        conn.execute("DELETE FROM t", &[]).unwrap();
        assert_eq!(rows(&mut conn, "SELECT b FROM n"), "");
        conn.execute_script("DROP TABLE n; DROP TABLE t").unwrap();
    }
    // A long number, that no real one is equal to.
    conn.execute_script("CREATE TABLE r (a REAL UNIQUE); CREATE TABLE i (b INT REFERENCES r (a))")
        .unwrap();
    let long = "INSERT INTO i VALUES (9223372036854775807)";
    assert_eq!(code(&mut conn, long), ErrorCode::ForeignKeyViolation);
    conn.execute_script("INSERT INTO r VALUES (9223372036854775807), (4)")
        .unwrap();
    assert_eq!(code(&mut conn, long), ErrorCode::ForeignKeyViolation);
    conn.execute("INSERT INTO i VALUES ('4')", &[]).unwrap();
}

#[test]
fn foreign_keys() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY);
         CREATE TABLE c (p REFERENCES p, d REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1)",
    )
    .unwrap();
    let broken = ErrorCode::ForeignKeyViolation;
    assert_eq!(code(&mut conn, "INSERT INTO c VALUES (2, 1)"), broken);
    assert_eq!(code(&mut conn, "INSERT INTO c VALUES (1, 2)"), broken);
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM c"), "0");
    // A deferred one is checked at the end, which it keeps from coming.
    conn.execute_script("BEGIN; INSERT INTO c VALUES (1, 2)")
        .unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), broken);
    assert!(conn.in_transaction());
    conn.execute_script("INSERT INTO p VALUES (2); COMMIT")
        .unwrap();
    // What a savepoint undoes is not checked.
    conn.execute_script(
        "SAVEPOINT x; SAVEPOINT y; INSERT INTO c VALUES (1, 3); ROLLBACK TO y; RELEASE x",
    )
    .unwrap();
    assert!(!conn.in_transaction());
    // Of two that are broken, one more is not enough.
    conn.execute_script("BEGIN; INSERT INTO c VALUES (1, 4), (1, 5); INSERT INTO p VALUES (4)")
        .unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), broken);
    conn.execute_script("ROLLBACK").unwrap();

    // All of them, for one transaction.
    let defer = "BEGIN; PRAGMA defer_foreign_keys = ON; INSERT INTO c VALUES (6, 1);";
    conn.execute_script(&format!("{defer} INSERT INTO p VALUES (6); COMMIT"))
        .unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA defer_foreign_keys"), "0");
    assert_eq!(code(&mut conn, "INSERT INTO c VALUES (7, 1)"), broken);

    // Off, and on again.
    assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "1");
    conn.execute_script("PRAGMA foreign_keys = OFF; INSERT INTO c VALUES (7, 7)")
        .unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "0");
    conn.execute_script("PRAGMA foreign_keys = 1").unwrap();
    assert_eq!(code(&mut conn, "INSERT INTO c VALUES (8, 1)"), broken);
    assert_eq!(
        code(&mut conn, "PRAGMA defer_foreign_keys = 1"),
        ErrorCode::Invalid
    );
    assert_eq!(
        code(&mut conn, "PRAGMA foreign_keys = 2"),
        ErrorCode::Invalid
    );
    sound(&storage);
}

#[test]
fn foreign_keys_do_not_change_within_a_transaction() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY);
         CREATE TABLE c (p REFERENCES p ON DELETE CASCADE);
         INSERT INTO p VALUES (1), (2);
         INSERT INTO c VALUES (1), (2)",
    )
    .unwrap();
    let broken = ErrorCode::ForeignKeyViolation;
    for (begin, end) in [
        ("BEGIN", "COMMIT"),
        ("BEGIN IMMEDIATE", "ROLLBACK"),
        ("SAVEPOINT s", "RELEASE s"),
    ] {
        // Off does nothing: they still act, and still refuse.
        conn.execute_script(&format!("{begin}; PRAGMA foreign_keys = OFF"))
            .unwrap();
        assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "1", "{begin}");
        assert_eq!(code(&mut conn, "INSERT INTO c VALUES (9)"), broken);
        // But what is no value is an error here too.
        let wrong = code(&mut conn, "PRAGMA foreign_keys = maybe");
        assert_eq!(wrong, ErrorCode::Invalid);
        conn.execute_script(&format!("DELETE FROM p WHERE id = 1; {end}"))
            .unwrap();
        // Nor does it wait for the end.
        assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "1", "{begin}");
    }
    assert_eq!(rows(&mut conn, "SELECT p FROM c"), "2");
    // And neither does on.
    conn.execute_script(
        "PRAGMA foreign_keys = OFF; BEGIN; PRAGMA foreign_keys = ON;
         INSERT INTO c VALUES (9); COMMIT",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "0");
    sound(&storage);
}

#[test]
fn a_migration_can_rebuild_a_table() {
    // As drizzle-kit writes it, and as its migrator runs it.
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE a (id INTEGER PRIMARY KEY);
         CREATE TABLE b (id INTEGER PRIMARY KEY, a REFERENCES a ON DELETE CASCADE);
         INSERT INTO a VALUES (1); INSERT INTO b VALUES (1, 1);
         PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE;
         PRAGMA foreign_keys=OFF;
         CREATE TABLE new_a (id INTEGER PRIMARY KEY, n TEXT);
         INSERT INTO new_a (id) SELECT id FROM a;
         DROP TABLE a; ALTER TABLE new_a RENAME TO a;
         PRAGMA foreign_keys=ON;
         COMMIT; PRAGMA foreign_keys = ON",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM b"), "1 1");
    assert_eq!(
        code(&mut conn, "INSERT INTO b VALUES (2, 2)"),
        ErrorCode::ForeignKeyViolation
    );
    sound(&storage);
}

/// What the file says that made a table or index.
fn stored(conn: &mut Conn<'_>, name: &str) -> String {
    let sql = format!("SELECT sql FROM sqlite_schema WHERE name = '{name}'");
    rows(conn, &sql)
}

#[test]
fn primary_keys_are_never_null() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    for (written, kept) in [
        (
            "a(x TEXT PRIMARY KEY, y)",
            "a(x TEXT NOT NULL PRIMARY KEY, y)",
        ),
        ("b(x PRIMARY KEY)", "b(x NOT NULL PRIMARY KEY)"),
        ("c(\"x\"PRIMARY KEY)", "c(\"x\" NOT NULL PRIMARY KEY)"),
        (
            "d(x, y VARCHAR(10), z, PRIMARY KEY(z,Y))",
            "d(x, y VARCHAR(10) NOT NULL, z NOT NULL, PRIMARY KEY(z,Y))",
        ),
        // Not the number of the row.
        (
            "e(x INTEGER PRIMARY KEY DESC)",
            "e(x INTEGER NOT NULL PRIMARY KEY DESC)",
        ),
        // These need nothing.
        ("f(x INTEGER PRIMARY KEY)", "f(x INTEGER PRIMARY KEY)"),
        (
            "g(x INT NOT NULL PRIMARY KEY)",
            "g(x INT NOT NULL PRIMARY KEY)",
        ),
        (
            "h(x PRIMARY KEY) WITHOUT ROWID",
            "h(x PRIMARY KEY) WITHOUT ROWID",
        ),
        ("i(x UNIQUE)", "i(x UNIQUE)"),
        (
            "j(x /* , */ PRIMARY KEY)",
            "j(x NOT NULL /* , */ PRIMARY KEY)",
        ),
    ] {
        conn.execute(&format!("CREATE TABLE {written}"), &[])
            .unwrap();
        assert_eq!(
            stored(&mut conn, &kept[..1]),
            format!("CREATE TABLE {kept}")
        );
    }
    for table in ["a (x)", "b", "c", "e", "g", "h"] {
        let sql = format!("INSERT INTO {table} VALUES (NULL)");
        assert_eq!(
            code(&mut conn, &sql),
            ErrorCode::NotNullViolation,
            "{table}"
        );
    }
    conn.execute_script("INSERT INTO f VALUES (NULL); INSERT INTO i VALUES (NULL)")
        .unwrap();
}

#[test]
fn making_tables() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE IF NOT EXISTS main . \"a b\" (x, y UNIQUE) ; CREATE TABLE IF NOT EXISTS [a b] (z);
         CREATE VIEW v (n) AS SELECT x FROM \"a b\";
         CREATE TABLE s (id INTEGER PRIMARY KEY AUTOINCREMENT, b, UNIQUE (b, id)) STRICT",
    )
    .unwrap_err();
    // A STRICT table names its types.
    conn.execute_script(
        "CREATE TABLE s (id INTEGER PRIMARY KEY AUTOINCREMENT, b INT, UNIQUE (b, id)) STRICT;
         CREATE TABLE w (k PRIMARY KEY, l UNIQUE) WITHOUT ROWID;
         INSERT INTO w VALUES ('k', 'l'); INSERT INTO \"a b\" VALUES (8, 9);
         INSERT INTO s (b) VALUES (4), (5); DELETE FROM s; INSERT INTO s (b) VALUES (6)",
    )
    .unwrap();
    assert_eq!(
        stored(&mut conn, "a b"),
        "CREATE TABLE \"a b\" (x, y UNIQUE)"
    );
    let names = "SELECT type, name, tbl_name, sql IS NULL FROM sqlite_schema";
    assert_eq!(
        rows(&mut conn, names),
        "table a b a b 0 | index sqlite_autoindex_a b_1 a b 1 | view v v 0 | table s s 0 \
         | index sqlite_autoindex_s_1 s 1 | table sqlite_sequence sqlite_sequence 0 \
         | table w w 0 | index sqlite_autoindex_w_2 w 1"
    );
    assert_eq!(rows(&mut conn, "SELECT n FROM v"), "8");
    assert_eq!(rows(&mut conn, "SELECT * FROM s"), "3 6");
    assert_eq!(rows(&mut conn, "SELECT * FROM sqlite_sequence"), "s 3");
    for (sql, message) in [
        ("CREATE TABLE S (a)", "table S already exists"),
        ("CREATE VIEW s AS SELECT 1", "table s already exists"),
        ("CREATE TABLE v (a)", "view v already exists"),
        (
            "CREATE TABLE sqlite_x (a)",
            "object name reserved for internal use: sqlite_x",
        ),
        ("CREATE TABLE x (a, A)", "duplicate column name: A"),
        (
            "CREATE TABLE x (a CHECK (b > 1))",
            "no such column: b, in the table x",
        ),
        // In a new table no string stands in double quotes.
        (
            "CREATE TABLE x (a CHECK (a <> \"b\"))",
            "no such column: b, in the table x",
        ),
        (
            "CREATE VIEW x AS SELECT ?1",
            "parameters are not allowed in views",
        ),
        (
            "CREATE TABLE other.x (a)",
            "no such database: other (at byte 13)",
        ),
    ] {
        let mut found = error(&mut conn, sql);
        if sql.contains("?1") {
            found = conn.execute(sql, &params![1]).unwrap_err().to_string();
        }
        assert_eq!(found, message, "{sql}");
    }
    assert_eq!(code(&mut conn, "SELECT * FROM x"), ErrorCode::NoSuch);
    sound(&storage);
}

#[test]
fn tables_from_queries() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE t (i INTEGER, r REAL, n NUMERIC, x TEXT, b);
         INSERT INTO t VALUES (3, 1, 2, 'a', x'00'), (1, 2, 3, 'b', NULL)",
    )
    .unwrap();
    conn.execute(
        "CREATE TABLE u AS SELECT i, r, n, x, b, i + 1, i AS I, ?1 AS p FROM t ORDER BY i",
        &params!["one"],
    )
    .unwrap();
    assert_eq!(
        stored(&mut conn, "u"),
        "CREATE TABLE \"u\"(\"i\" INT,\"r\" REAL,\"n\" NUM,\"x\" TEXT,\"b\",\"i + 1\",\"I:1\" INT,\"p\")"
    );
    assert_eq!(
        rows(&mut conn, "SELECT * FROM u"),
        "1 2.0 3 b NULL 2 1 one | 3 1.0 2 a [00] 4 3 one"
    );
    // It sees the schema without the new table.
    conn.execute("CREATE TABLE names AS SELECT name FROM sqlite_schema", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM names"), "t | u");
    conn.execute(
        "CREATE TABLE \"q\"\"q\" AS WITH w (a) AS (VALUES (1), (2)) SELECT * FROM w -- end",
        &[],
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM \"q\"\"q\""), "1 | 2");
    let failed = conn
        .execute("CREATE TABLE z AS SELECT nosuch FROM t", &[])
        .unwrap_err();
    assert_eq!((failed.code(), failed.at), (ErrorCode::NoSuch, Some(25)));
    assert_eq!(
        code(&mut conn, "CREATE TABLE z AS SELECT * FROM z"),
        ErrorCode::NoSuch
    );
    // One that fails while it runs leaves nothing.
    assert!(
        conn.execute("CREATE TABLE z AS SELECT abs(-9223372036854775808)", &[])
            .is_err()
    );
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM sqlite_schema"), "4");
    sound(&storage);
}

#[test]
fn making_indexes() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE t (a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y'), (2, 'z'), (NULL, NULL);
         CREATE TABLE w (k PRIMARY KEY, a) WITHOUT ROWID; INSERT INTO w VALUES (1, 5), (2, 4);
         CREATE VIEW v AS SELECT 1;
         CREATE INDEX ta ON t (a DESC, b COLLATE NOCASE);
         CREATE UNIQUE INDEX tb ON t (b || a) WHERE a IS NOT NULL;
         CREATE INDEX IF NOT EXISTS ta ON t (b);
         CREATE UNIQUE INDEX main.wa ON w (a)",
    )
    .unwrap();
    // It is used, and what is written later is in it.
    conn.execute("INSERT INTO t VALUES (3, 'x')", &[]).unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT b FROM t INDEXED BY ta WHERE a >= 2"),
        "x | y | z"
    );
    assert_eq!(
        rows(&mut conn, "SELECT k FROM w INDEXED BY wa WHERE a = 4"),
        "2"
    );
    assert_eq!(
        code(&mut conn, "INSERT INTO t VALUES (1, 'x')"),
        ErrorCode::UniqueViolation
    );
    assert_eq!(
        stored(&mut conn, "tb"),
        "CREATE UNIQUE INDEX tb ON t (b || a) WHERE a IS NOT NULL"
    );
    assert_eq!(stored(&mut conn, "wa"), "CREATE UNIQUE INDEX wa ON w (a)");
    for (sql, message) in [
        (
            "CREATE UNIQUE INDEX i ON t (a)",
            "UNIQUE constraint failed: t.a",
        ),
        ("CREATE INDEX ta ON t (b)", "index ta already exists"),
        (
            "CREATE INDEX t ON t (b)",
            "there is already a table named t",
        ),
        ("CREATE TABLE ta (a)", "there is already an index named ta"),
        ("CREATE INDEX i ON v (a)", "views may not be indexed"),
        (
            "CREATE INDEX i ON nosuch (a)",
            "no such table: nosuch (at byte 18)",
        ),
        (
            "CREATE INDEX i ON sqlite_schema (name)",
            "table sqlite_schema may not be indexed",
        ),
        ("CREATE INDEX i ON t (c)", "no such column: c"),
    ] {
        assert_eq!(error(&mut conn, sql), message, "{sql}");
    }
    let count = "SELECT count(*) FROM sqlite_schema WHERE type = 'index'";
    assert_eq!(rows(&mut conn, count), "3");
    sound(&storage);
}

#[test]
fn dropping() {
    let (storage, db) = new();
    let mut conn = db.connect();
    let before = Reader::open(storage.another()).unwrap().unwrap().pages();
    conn.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE, b);
         CREATE INDEX tb ON t (b); CREATE VIEW v AS SELECT * FROM t;
         CREATE TABLE w (k PRIMARY KEY) WITHOUT ROWID;
         INSERT INTO t (a, b) VALUES (1, 2); DROP INDEX TB; DROP INDEX IF EXISTS tb",
    )
    .unwrap();
    for (sql, message) in [
        ("DROP INDEX tb", "no such index: tb (at byte 11)"),
        ("DROP TABLE x", "no such table: x (at byte 11)"),
        ("DELETE FROM main.x", "no such table: main.x (at byte 17)"),
        ("DROP VIEW x", "no such view: x (at byte 10)"),
        ("DROP TRIGGER x", "no such trigger: x (at byte 13)"),
        ("DROP TABLE IF EXISTS v", "use DROP VIEW to delete view v"),
        ("DROP VIEW t", "use DROP TABLE to delete table t"),
        (
            "DROP INDEX sqlite_autoindex_t_1",
            "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
        ),
        (
            "DROP TABLE sqlite_sequence",
            "table sqlite_sequence may not be dropped",
        ),
    ] {
        assert_eq!(error(&mut conn, sql), message, "{sql}");
    }
    conn.execute_script("DROP TABLE t; DROP TABLE w; DROP TABLE IF EXISTS t")
        .unwrap();
    // The view stays, and works again with a new table.
    assert_eq!(
        rows(&mut conn, "SELECT name FROM sqlite_schema"),
        "sqlite_sequence | v"
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM sqlite_sequence"), "");
    assert_eq!(code(&mut conn, "SELECT * FROM v"), ErrorCode::NoSuch);
    conn.execute_script("CREATE TABLE t (z); INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM v"), "1");
    conn.execute_script("DROP VIEW v; DROP TABLE t").unwrap();
    sound(&storage);
    let after = Reader::open(storage.another()).unwrap().unwrap();
    // All pages but those of `sqlite_schema` and `sqlite_sequence` are free again.
    assert_eq!(after.pages() - after.header().free_pages, before + 1);
}

#[test]
fn dropping_a_table_that_others_refer_to() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, x);
         CREATE TABLE plain (p REFERENCES p); CREATE TABLE falls (p REFERENCES p ON DELETE CASCADE);
         CREATE TABLE late (p REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         CREATE TABLE wrong (p REFERENCES p (x));
         INSERT INTO p VALUES (1, 1), (2, 2); INSERT INTO falls VALUES (1), (NULL);
         INSERT INTO plain VALUES (2); INSERT INTO late VALUES (1)",
    )
    .unwrap();
    let broken = ErrorCode::ForeignKeyViolation;
    assert_eq!(code(&mut conn, "DROP TABLE p"), broken);
    assert_eq!(
        rows(&mut conn, "SELECT count(*) FROM falls WHERE p = 1"),
        "1"
    );
    conn.execute("DELETE FROM plain", &[]).unwrap();
    // The deferred key is broken when the transaction ends.
    assert_eq!(code(&mut conn, "DROP TABLE p"), broken);
    conn.execute_script("BEGIN; DROP TABLE p").unwrap();
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM falls"), "1");
    assert_eq!(code(&mut conn, "COMMIT"), broken);
    // Neither a table without the key nor one without the row will do.
    conn.execute("CREATE TABLE p (id)", &[]).unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), broken);
    conn.execute_script("DROP TABLE p; CREATE TABLE p (id INTEGER PRIMARY KEY)")
        .unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), broken);
    conn.execute_script("INSERT INTO p VALUES (1); COMMIT")
        .unwrap();
    // Without rows that refer to it, it goes.
    conn.execute_script("BEGIN; DROP TABLE p; DELETE FROM late; COMMIT")
        .unwrap();
    sound(&storage);
}

/// Rows that no longer have a parent are found as it compared them.
#[test]
fn a_dropped_table_still_says_how_its_keys_compare() {
    let (_, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p(b TEXT COLLATE NOCASE UNIQUE, n TEXT UNIQUE);
         CREATE TABLE c(b REFERENCES p(b) DEFERRABLE INITIALLY DEFERRED,
                        n INT REFERENCES p(n) DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES ('a', '1'), ('b', '2');",
    )
    .unwrap();
    for row in ["('A', NULL)", "(NULL, 1)"] {
        conn.execute_script(&format!("INSERT INTO c VALUES {row}"))
            .unwrap();
        assert_eq!(
            code(&mut conn, "DROP TABLE p"),
            ErrorCode::ForeignKeyViolation
        );
        conn.execute_script("BEGIN; DROP TABLE p").unwrap();
        assert_eq!(code(&mut conn, "COMMIT"), ErrorCode::ForeignKeyViolation);
        // As it may have a parent again.
        conn.execute_script(
            "CREATE TABLE p(b TEXT COLLATE NOCASE UNIQUE, n TEXT UNIQUE);
             INSERT INTO p VALUES ('a', '1'), ('b', '2');
             COMMIT;
             DELETE FROM c;",
        )
        .unwrap();
    }
    conn.execute_script("DROP TABLE p").unwrap();
}

#[test]
fn a_replaced_row_does_not_damage_an_index() {
    // SQLite 3.55 leaves a row without its index entry here (RESEARCH §1.8).
    let (_storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, a UNIQUE ON CONFLICT REPLACE,
                         b REFERENCES p (id) ON DELETE SET NULL);
         CREATE INDEX pb ON p (b); INSERT INTO p VALUES (1, 1, NULL), (2, 2, 1)",
    )
    .unwrap();
    assert_eq!(
        code(&mut conn, "UPDATE p SET a = 3"),
        ErrorCode::ForeignKeyViolation
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM p"), "1 1 NULL | 2 2 1");
    assert_eq!(
        rows(&mut conn, "SELECT id FROM p INDEXED BY pb WHERE b = 1"),
        "2"
    );
}

#[test]
fn a_dump_of_sqlite() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a);
INSERT INTO t VALUES(1,'it''s');
INSERT INTO t VALUES(2,X'00ff');
DELETE FROM sqlite_sequence;
INSERT INTO sqlite_sequence VALUES('t',3);
CREATE INDEX i ON t(a);
COMMIT;",
    )
    .unwrap();
    conn.execute("INSERT INTO t (a) VALUES (NULL)", &[])
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT id FROM t ORDER BY id"), "1 | 2 | 4");
    sound(&storage);
}

#[test]
fn policies() {
    let mut options = Options::default();
    options.policy = Arc::new(NoSchemaChanges);
    let (storage, db) = database(options);
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE t (a)",
        "DROP TABLE IF EXISTS t",
        "CREATE VIEW v AS SELECT 1",
    ] {
        assert_eq!(code(&mut conn, sql), ErrorCode::Denied, "{sql}");
    }
    drop(db);
    let db = Database::open(storage.another(), Options::default()).unwrap();
    db.connect().execute("CREATE TABLE t (a)", &[]).unwrap();
    drop(db);
    let mut options = Options::default();
    options.policy = Arc::new(ReadOnly);
    let db = Database::open(storage.another(), options).unwrap();
    let mut conn = db.connect();
    for sql in [
        "DELETE FROM t",
        "PRAGMA foreign_keys = 0",
        "CREATE TABLE u AS SELECT 1",
    ] {
        assert_eq!(code(&mut conn, sql), ErrorCode::Denied, "{sql}");
    }
    assert_eq!(rows(&mut conn, "PRAGMA foreign_keys"), "1");
    assert_eq!(rows(&mut conn, "PRAGMA table_info(t)"), "0 a  0 NULL 0");
    assert_eq!(rows(&mut conn, "PRAGMA table_info = t"), "0 a  0 NULL 0");
    conn.execute_script("BEGIN; SELECT * FROM t; COMMIT")
        .unwrap();
}

/// Refuses one pragma, and remembers for what it was asked.
#[derive(Default)]
struct NoColumns(Mutex<Vec<String>>);

impl Policy for NoColumns {
    fn allows(&self, access: &Access<'_>) -> bool {
        self.0.lock().unwrap().push(format!("{:?}", access.action));
        !matches!(
            access.action,
            Action::Pragma {
                name: "table_info",
                ..
            }
        )
    }
}

#[test]
fn a_policy_decides_about_listings() {
    let policy = Arc::new(NoColumns::default());
    let mut options = Options::default();
    options.policy = policy.clone();
    let (_, db) = database(options);
    let mut conn = db.connect();
    conn.execute_script("CREATE TABLE t (a)").unwrap();
    for sql in [
        "PRAGMA table_info(t)",
        "PRAGMA Table_Info = t",
        "SELECT 1 FROM pragma_table_info('t')",
        "SELECT (SELECT name FROM PRAGMA_TABLE_INFO('t'))",
    ] {
        let found = conn.query(sql, &[]).map(|_| ()).unwrap_err();
        assert_eq!(found.code(), ErrorCode::Denied, "{sql}");
        assert_eq!(code(&mut conn, sql), ErrorCode::Denied, "{sql}");
    }
    policy.0.lock().unwrap().clear();
    assert_eq!(rows(&mut conn, "PRAGMA index_list(t)"), "");
    assert_eq!(
        *policy.0.lock().unwrap(),
        [r#"Pragma { name: "index_list", value: false }"#]
    );
}

#[test]
fn listings_describe_the_schema() {
    let (_, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name VARCHAR(9) NOT NULL DEFAULT 'x' UNIQUE);
         CREATE TABLE u (t REFERENCES t, \"it's\");
         CREATE VIEW v AS SELECT name FROM t",
    )
    .unwrap();
    let columns = "0 id INTEGER 0 NULL 1 | 1 name VARCHAR(9) 1 'x' 0";
    for sql in [
        "PRAGMA table_info(t)",
        "PRAGMA table_info('T')",
        "PRAGMA main.table_info(t)",
        "PRAGMA table_info = \"t\"",
        "SELECT * FROM pragma_table_info('t')",
    ] {
        assert_eq!(rows(&mut conn, sql), columns, "{sql}");
    }
    let given = conn.query("PRAGMA table_info(t)", &[]).unwrap();
    let names: Vec<_> = given.names().iter().map(|name| &**name).collect();
    assert_eq!(
        names,
        ["cid", "name", "type", "notnull", "dflt_value", "pk"]
    );
    drop(given);
    // The name can be a parameter, though it is only known when the query runs.
    let mut given = conn
        .query("SELECT name FROM pragma_table_info(?)", &params!["u"])
        .unwrap();
    assert_eq!(
        given.next().unwrap().unwrap().get::<String>(0).unwrap(),
        "t"
    );
    drop(given);
    let list = "main sqlite_schema table 5 0 0 | main t table 2 0 0 | main u table 2 0 0 \
                | main v view 1 0 0";
    assert_eq!(rows(&mut conn, "PRAGMA table_list"), list);
    assert_eq!(rows(&mut conn, "PRAGMA table_list(v)"), "main v view 1 0 0");
    assert_eq!(
        rows(&mut conn, "PRAGMA table_info(v)"),
        "0 name VARCHAR(9) 0 NULL 0"
    );
    assert_eq!(
        rows(&mut conn, "PRAGMA foreign_key_list(u)"),
        "0 0 t t NULL NO ACTION NO ACTION NONE"
    );
    assert_eq!(rows(&mut conn, "PRAGMA database_list"), "0 main ");
    assert_eq!(
        rows(&mut conn, "PRAGMA collation_list"),
        "0 RTRIM | 1 NOCASE | 2 BINARY"
    );
    // A transaction sees what it made, and no one else does.
    conn.execute_script("BEGIN; CREATE INDEX i ON u (t); PRAGMA index_list(u)")
        .unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA index_list(u)"), "0 i 0 c 0");
    assert_eq!(rows(&mut db.connect(), "PRAGMA index_list(u)"), "");
    conn.execute_script("ROLLBACK").unwrap();
    assert_eq!(rows(&mut conn, "PRAGMA index_list(u)"), "");
}

#[test]
fn listings_name_what_there_is() {
    let (_, db) = new();
    let mut conn = db.connect();
    let names = rows(&mut conn, "PRAGMA pragma_list");
    for name in names.split(" | ") {
        // Those that need a name say so, and none is unknown.
        let mut ask = |sql: String| conn.query(&sql, &[]).map(|_| ());
        if let Err(error) = ask(format!("PRAGMA {name}")) {
            assert!(error.to_string().contains("needs the name"), "{error}");
            ask(format!("PRAGMA {name}(x)")).unwrap();
        }
    }
    let functions = "SELECT count(*), sum(name = 'abs'), sum(name = 'max' AND type = 'a'),
        sum(name = 'coalesce'), sum(name = 'row_number') FROM pragma_function_list";
    let found = rows(&mut conn, functions);
    assert!(found.ends_with(" 1 1 1 0"), "{found}");
}

#[test]
fn listings_that_make_no_sense() {
    let (_, db) = new();
    let mut conn = db.connect();
    conn.execute_script("CREATE TABLE t (a); CREATE VIEW v AS SELECT nosuch FROM t")
        .unwrap();
    for (sql, why) in [
        ("PRAGMA table_info", "needs the name"),
        ("SELECT * FROM pragma_table_info", "needs the name"),
        ("SELECT * FROM pragma_table_info()", "needs the name"),
        ("PRAGMA collation_list(x)", "takes no argument"),
        ("PRAGMA temp.table_info(t)", "no such database: temp"),
        ("SELECT * FROM pragma_table_info('t', 'temp')", "'main'"),
        ("SELECT * FROM pragma_table_info('t', 'main', 1)", "'main'"),
        ("PRAGMA table_info(v)", "nosuch"),
        ("SELECT * FROM pragma_nosuch('t')", "pragma_nosuch"),
        ("SELECT * FROM pragma_table_info(nosuch)", "nosuch"),
        (
            "SELECT * FROM pragma_table_info(p.name) p",
            "its own columns",
        ),
        (
            "SELECT * FROM pragma_table_info(s.name) p, sqlite_schema s",
            "to its right",
        ),
        (
            "SELECT * FROM sqlite_schema s RIGHT JOIN pragma_table_info(s.name) p",
            "RIGHT or FULL JOIN",
        ),
        ("INSERT INTO pragma_table_info VALUES (1)", "needs the name"),
        (
            "INSERT INTO pragma_table_list VALUES (1)",
            "pragma_table_list",
        ),
    ] {
        let found = error(&mut conn, sql);
        assert!(found.contains(why), "{sql}: {found}");
    }
    let found = conn.execute("PRAGMA table_info(t)", &[]).unwrap_err();
    assert!(found.to_string().contains("use query()"), "{found}");
    // A view that makes no sense is listed all the same.
    assert_eq!(rows(&mut conn, "PRAGMA table_list(v)"), "main v view 0 0 0");
}

/// Each view is small enough, and each table, but not all of them together.
#[test]
fn listings_count_as_a_whole() {
    let columns: Vec<_> = (0..90).map(|column| format!("c{column}")).collect();
    let columns = columns.join(", ");
    let of = |many: usize, what: &str| {
        (0..many)
            .map(|place| what.replace('?', &place.to_string()) + ";")
            .collect::<String>()
    };
    let tables = of(290, &format!("CREATE TABLE t?({columns})"));
    let wide = vec![&*columns; 20].join(", ");
    let views = of(
        20,
        &format!("CREATE VIEW v? AS SELECT count(*) FROM (SELECT {wide} FROM t)"),
    );
    for (script, one) in [
        (tables, "SELECT count(*) FROM pragma_table_info('t7')"),
        (
            format!("CREATE TABLE t({columns}); {views}"),
            "SELECT count(*) FROM pragma_table_list('v7')",
        ),
    ] {
        let (storage, db) = new();
        db.connect().execute_script(&script).unwrap();
        drop(db);
        let mut options = Options::default();
        options.queries.expanded = 25_000;
        let db = Database::open(storage.another(), options).unwrap();
        let mut conn = db.connect();
        rows(&mut conn, one);
        let all = "SELECT count(*) FROM sqlite_schema s, pragma_table_info(s.name) p";
        assert_eq!(code(&mut conn, all), ErrorCode::LimitExceeded);
    }
}

/// Views that multiply cannot make a listing large.
#[test]
fn listings_have_limits() {
    let mut views = "CREATE TABLE t (a); CREATE VIEW v0 AS SELECT * FROM t;".to_owned();
    for view in 1..30 {
        let last = view - 1;
        views += &format!("CREATE VIEW v{view} AS SELECT x.a FROM v{last} x, v{last} y;");
    }
    let (storage, db) = new();
    db.connect().execute_script(&views).unwrap();
    drop(db);
    let db = Database::open(storage.another(), Options::untrusted()).unwrap();
    let mut conn = db.connect();
    for sql in ["PRAGMA table_list", "PRAGMA table_info(v29)"] {
        assert_eq!(code(&mut conn, sql), ErrorCode::LimitExceeded, "{sql}");
    }
    assert_eq!(
        rows(&mut conn, "PRAGMA table_info(v2)"),
        "0 a BLOB 0 NULL 0"
    );
}

#[test]
fn strict_tables_only() {
    let mut options = Options::default();
    options.strict_tables = true;
    let (_storage, db) = database(options);
    let mut conn = db.connect();
    assert_eq!(
        error(&mut conn, "CREATE TABLE t (a INT)"),
        "table t is not STRICT"
    );
    assert_eq!(
        code(&mut conn, "CREATE TABLE t AS SELECT 1"),
        ErrorCode::Invalid
    );
    conn.execute("CREATE TABLE t (a INT) STRICT", &[]).unwrap();
}

#[test]
fn limits() {
    let mut options = Options::untrusted();
    options.schema.objects = 4;
    options.running.steps = Some(50_000);
    let (storage, db) = database(options);
    let mut conn = db.connect();
    conn.execute_script("CREATE TABLE a (x UNIQUE); CREATE VIEW v AS SELECT 1")
        .unwrap();
    // What cannot be read again must not be written.
    let limit = ErrorCode::LimitExceeded;
    assert_eq!(
        code(&mut conn, "CREATE TABLE b (x UNIQUE, y UNIQUE)"),
        limit
    );
    conn.execute("CREATE TABLE b (x)", &[]).unwrap();
    assert_eq!(code(&mut conn, "CREATE TABLE c (x)"), limit);
    let endless = "WITH RECURSIVE c (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c)";
    assert_eq!(
        code(
            &mut conn,
            &format!("INSERT INTO b {endless} SELECT n FROM c")
        ),
        limit
    );
    assert_eq!(rows(&mut conn, "SELECT count(*) FROM b"), "0");
    sound(&storage);
}

#[test]
fn interrupting() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    let handle = conn.interrupt_handle();
    // One that comes when nothing runs is forgotten.
    handle.interrupt();
    let sql = "WITH RECURSIVE c (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) SELECT n FROM c";
    let mut found = conn.query(sql, &[]).unwrap();
    assert!(found.next().unwrap().is_some());
    let stopped = std::thread::spawn(move || handle.interrupt());
    stopped.join().unwrap();
    let error = loop {
        match found.next() {
            Ok(row) => assert!(row.is_some()),
            Err(error) => break error,
        }
    };
    assert_eq!(error.code(), ErrorCode::Interrupted);
    assert!(found.next().unwrap().is_none());
    drop(found);
    assert_eq!(rows(&mut conn, "SELECT 1"), "1");
}

#[test]
fn a_schema_that_was_never_committed_is_forgotten() {
    let (_storage, db) = new();
    let (mut one, mut two) = (db.connect(), db.connect());
    assert_eq!(rows(&mut two, "SELECT count(*) FROM sqlite_schema"), "0");
    // Each change is seen by the other, which has looked before.
    for (change, seen, expected) in [
        ("CREATE TABLE t (a)", "SELECT count(*) FROM t", "0"),
        (
            "CREATE INDEX i ON t (a)",
            "SELECT a FROM t INDEXED BY i WHERE a = 1",
            "",
        ),
        ("CREATE VIEW v AS SELECT 5", "SELECT * FROM v", "5"),
        (
            "DROP VIEW v; CREATE VIEW v AS SELECT 6",
            "SELECT * FROM v",
            "6",
        ),
    ] {
        one.execute_script(change).unwrap();
        assert_eq!(rows(&mut two, seen), expected, "{change}");
    }
    // Both change the schema to the same version, and only the second stays.
    one.execute_script("BEGIN; CREATE TABLE mine (a, b); SELECT * FROM mine; ROLLBACK")
        .unwrap();
    two.execute_script("CREATE TABLE theirs (c)").unwrap();
    assert_eq!(rows(&mut one, "SELECT count(c) FROM theirs"), "0");
    assert_eq!(code(&mut one, "SELECT * FROM mine"), ErrorCode::NoSuch);
}

#[test]
fn a_table_is_filled_from_itself() {
    let (storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a); INSERT INTO t (a) VALUES (1), (2), (3)",
    )
    .unwrap();
    let double = "INSERT INTO t (a) SELECT a + 10 FROM t";
    assert_eq!(conn.execute(double, &[]).unwrap(), 3);
    let through = "INSERT INTO t (a) SELECT (SELECT count(*) FROM t) FROM t WHERE a < 3";
    assert_eq!(conn.execute(through, &[]).unwrap(), 2);
    assert_eq!(
        rows(&mut conn, "SELECT group_concat(a) FROM t"),
        "1,2,3,11,12,13,6,6"
    );
    // Over many pages the query would meet what was put behind it.
    conn.execute(
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 4992)
         INSERT INTO t (a) SELECT i FROM n",
        &[],
    )
    .unwrap();
    assert_eq!(conn.execute(double, &[]).unwrap(), 5000);
    assert_eq!(
        rows(&mut conn, "SELECT count(*), max(id) FROM t"),
        "10000 10000"
    );
    sound(&storage);
}

#[test]
fn every_deferred_key_is_checked_as_what_it_is() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY); CREATE TABLE q (id INTEGER PRIMARY KEY);
         CREATE TABLE c (p REFERENCES p DEFERRABLE INITIALLY DEFERRED,
                         q REFERENCES q DEFERRABLE INITIALLY DEFERRED);
         BEGIN; INSERT INTO c VALUES (1, 9); INSERT INTO p VALUES (1), (9)",
    )
    .unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), ErrorCode::ForeignKeyViolation);
    conn.execute_script("INSERT INTO q VALUES (9); COMMIT")
        .unwrap();
    // And the other way round.
    conn.execute_script("BEGIN; INSERT INTO c VALUES (8, 1); INSERT INTO q VALUES (1), (8)")
        .unwrap();
    assert_eq!(code(&mut conn, "COMMIT"), ErrorCode::ForeignKeyViolation);
}

#[test]
fn a_row_that_a_replaced_one_changes() {
    let (storage, db) = new();
    let mut conn = db.connect();
    // The row that goes sets `b` of the one that is updated, which then has it again.
    conn.execute_script(
        "CREATE TABLE p (id INTEGER PRIMARY KEY, a UNIQUE, b REFERENCES p (a) ON DELETE SET NULL);
         CREATE INDEX pb ON p (b); INSERT INTO p VALUES (1, 1, NULL), (2, 2, 1);
         UPDATE OR REPLACE p SET a = 1 WHERE id = 2",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM p"), "2 1 1");
    assert_eq!(
        rows(&mut conn, "SELECT id FROM p INDEXED BY pb WHERE b = 1"),
        "2"
    );
    assert_eq!(
        rows(&mut conn, "SELECT id FROM p INDEXED BY pb WHERE b IS NULL"),
        ""
    );

    // What was free is taken when the row that is in the way has gone.
    conn.execute_script(
        "CREATE TABLE t (a UNIQUE, b UNIQUE DEFAULT 7 REFERENCES t (a) ON DELETE SET DEFAULT);
         INSERT INTO t VALUES (7, NULL), (3, NULL), (4, 3)",
    )
    .unwrap();
    assert_eq!(
        code(&mut conn, "INSERT OR REPLACE INTO t VALUES (3, 7)"),
        ErrorCode::UniqueViolation
    );
    assert_eq!(rows(&mut conn, "SELECT * FROM t"), "7 NULL | 3 NULL | 4 3");

    // A key that is only written in another way is the same key.
    conn.execute_script(
        "CREATE TABLE k (n TEXT COLLATE nocase UNIQUE);
         CREATE TABLE l (n REFERENCES k (n) ON UPDATE SET NULL);
         INSERT INTO k VALUES ('a'); INSERT INTO l VALUES ('A'); UPDATE k SET n = 'A'",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, "SELECT * FROM l"), "A");
    sound(&storage);
}

#[test]
fn functions_that_ask_the_connection() {
    let (_storage, db) = new();
    let mut conn = db.connect();
    let counts = "SELECT changes(), total_changes(), last_insert_rowid()";
    assert_eq!(rows(&mut conn, counts), "0 0 0");
    conn.execute_script(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a, b DEFAULT CURRENT_TIMESTAMP, \
             c DEFAULT (length(randomblob(16))));
         INSERT INTO t (id, a) VALUES (5, 1), (9, 1)",
    )
    .unwrap();
    assert_eq!(rows(&mut conn, counts), "2 2 9");
    // While it runs, the row that it has just inserted is the last.
    conn.execute_script("INSERT INTO t (a) VALUES (0), (last_insert_rowid())")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT a FROM t WHERE id > 9"), "0 | 10");
    conn.execute_script("UPDATE t SET a = changes() + total_changes()")
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT DISTINCT a FROM t"), "6");
    let made = "SELECT DISTINCT length(b), b > '2025', c FROM t";
    assert_eq!(rows(&mut conn, made), "19 1 16");
    // Another connection has done nothing.
    assert_eq!(rows(&mut db.connect(), counts), "0 0 0");
}

#[test]
fn the_host_of_the_options_is_asked() {
    struct Fixed;
    impl Host for Fixed {
        fn now(&self) -> Option<i64> {
            Some(-1000)
        }
        fn random(&self, _: &mut [u8]) -> bool {
            false
        }
    }
    let mut options = Options::default();
    options.host = Arc::new(Fixed);
    let (_storage, db) = database(options);
    let mut conn = db.connect();
    let now = "SELECT datetime('now')";
    assert_eq!(rows(&mut conn, now), "1969-12-31 23:59:59");
    // As a new table is filled, and in a transaction.
    conn.execute_script(
        "BEGIN; CREATE TABLE t AS SELECT date() AS d; CREATE INDEX i ON t(date(d))",
    )
    .unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT d, date() FROM t"),
        "1969-12-31 1969-12-31"
    );
    let why = error(&mut conn, "SELECT random()");
    assert!(why.contains("no randomness"), "{why}");
}

#[test]
fn a_connection_says_how_long_it_waits() {
    let (_storage, db) = new();
    let mut one = db.connect();
    let mut two = db.connect();
    assert_eq!(rows(&mut two, "PRAGMA busy_timeout"), "5000");
    two.execute("PRAGMA busy_timeout = 30", &[]).unwrap();
    assert_eq!(rows(&mut two, "PRAGMA busy_timeout"), "30");
    // Only for itself.
    assert_eq!(rows(&mut one, "PRAGMA busy_timeout"), "5000");

    let writing = one.begin(Mode::Write).unwrap();
    let start = Instant::now();
    assert_eq!(code(&mut two, "CREATE TABLE x(a)"), ErrorCode::Busy);
    let waited = start.elapsed();
    assert!(waited >= Duration::from_millis(30), "{waited:?}");
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    drop(writing);
    two.execute("CREATE TABLE x(a)", &[]).unwrap();

    for wrong in ["-1", "'soon'", "1.5", "2147483648", "ON"] {
        let sql = format!("PRAGMA busy_timeout = {wrong}");
        assert_eq!(code(&mut two, &sql), ErrorCode::Invalid, "{wrong}");
    }
    assert_eq!(rows(&mut two, "PRAGMA busy_timeout"), "30");
}
