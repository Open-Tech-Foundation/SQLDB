//! `json_each` and `json_tree`.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::sync::Arc;

use otf_sqldb::{
    Access, Action, Connection, Database, ErrorCode, MemoryStorage, Options, Policy, Value, params,
};

type Conn<'d> = Connection<'d, MemoryStorage>;

fn database(options: Options) -> Database<MemoryStorage> {
    Database::open(MemoryStorage::default(), options).unwrap()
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

fn given(conn: &mut Conn<'_>, sql: &str, given: &[Value]) -> Result<String, otf_sqldb::Error> {
    let mut found = Vec::new();
    let mut rows = conn.query(sql, given)?;
    while let Some(row) = rows.next()? {
        found.push(row.values().map(show).collect::<Vec<_>>().join(" "));
    }
    Ok(found.join(" | "))
}

fn rows(conn: &mut Conn<'_>, sql: &str) -> String {
    given(conn, sql, &[]).unwrap()
}

fn fails(conn: &mut Conn<'_>, sql: &str) -> String {
    given(conn, sql, &[]).unwrap_err().to_string()
}

#[test]
fn a_list_of_ids_chooses_rows() {
    let db = database(Options::default());
    let mut conn = db.connect();
    conn.execute_script(
        "CREATE TABLE job(id INTEGER PRIMARY KEY, state TEXT);
         INSERT INTO job VALUES (1, 'a'), (2, 'a'), (3, 'a'), (4, 'a')",
    )
    .unwrap();
    let ids = params!["[1, 3, 9]"];
    let within = "WHERE id IN (SELECT value FROM json_each(?))";
    let sql = format!("SELECT id FROM job {within}");
    assert_eq!(given(&mut conn, &sql, &ids).unwrap(), "1 | 3");
    conn.execute(&format!("UPDATE job SET state = 'b' {within}"), &ids)
        .unwrap();
    assert_eq!(
        rows(&mut conn, "SELECT id, state FROM job"),
        "1 b | 2 a | 3 b | 4 a"
    );
    conn.execute(&format!("DELETE FROM job {within}"), &ids)
        .unwrap();
    assert_eq!(rows(&mut conn, "SELECT id FROM job"), "2 | 4");
}

#[test]
fn each_element_is_a_row() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    assert_eq!(
        rows(
            conn,
            r#"SELECT * FROM json_each('{"a": 1, "b c": [true, null]}')"#
        ),
        r#"a 1 integer 1 1 NULL $.a $ | b c [true,null] array NULL 5 NULL $."b c" $"#
    );
    assert_eq!(
        rows(
            conn,
            r#"SELECT key, value, type, id, parent, fullkey, path FROM json_tree('[1, {"a": "x"}]')"#
        ),
        r#"NULL [1,{"a":"x"}] array 0 NULL $ $ | 0 1 integer 1 0 $[0] $ | 1 {"a":"x"} object 3 0 $[1] $ | a x text 4 3 $[1].a $[1]"#
    );
    // What a path leads to, or nothing.
    let sql = "SELECT value FROM json_each('{\"a\": [5, 6]}', ";
    assert_eq!(rows(conn, &format!("{sql}'$.a')")), "5 | 6");
    assert_eq!(rows(conn, &format!("{sql}'$.a[#-1]')")), "6");
    assert_eq!(rows(conn, &format!("{sql}'$.b')")), "");
    assert_eq!(rows(conn, &format!("{sql}NULL)")), "");
    assert_eq!(rows(conn, "SELECT count(*) FROM json_each(NULL)"), "0");
    // JSON5, and a number alone.
    assert_eq!(
        rows(
            conn,
            "SELECT key, value FROM json_each('{a: +.5, /* b */ ''c'': 0x10,}')"
        ),
        "a 0.5 | c 16"
    );
    assert_eq!(rows(conn, "SELECT value + 1 FROM json_each(41)"), "42");
}

#[test]
fn a_table_before_it_gives_the_json() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    conn.execute_script(
        "CREATE TABLE t(a, tags);
         INSERT INTO t VALUES (1, '[\"x\", \"y\"]'), (2, '[]'), (3, NULL);",
    )
    .unwrap();
    assert_eq!(
        rows(conn, "SELECT a, value FROM t, json_each(tags)"),
        "1 x | 1 y"
    );
    assert_eq!(
        rows(
            conn,
            "SELECT a, j.value FROM t LEFT JOIN json_each(t.tags) j"
        ),
        "1 x | 1 y | 2 NULL | 3 NULL"
    );
}

#[test]
fn what_is_not_json_is_an_error() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    for text in ["", "[1", "{\"a\"}", "01", "[1] 2", "tru", "\"\\q\""] {
        let error = fails(conn, &format!("SELECT * FROM json_each('{text}')"));
        assert!(error.contains("malformed JSON"), "{text}: {error}");
    }
    let error = fails(conn, "SELECT * FROM json_each('[]', 'a')");
    assert!(error.contains("bad JSON path: 'a'"), "{error}");
    assert!(fails(conn, "SELECT * FROM json_each()").contains("json_each"));
    assert!(fails(conn, "SELECT * FROM json_each").contains("json_each"));
    assert!(fails(conn, "SELECT * FROM json_each(1, '$', 2)").contains("json_each"));
    // Not columns that a query can ask for here.
    assert!(fails(conn, "SELECT root FROM json_each('[]')").contains("root"));
}

#[test]
fn nesting_and_size_have_limits() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    let nested = |depth: usize| params![format!("{}{}", "[".repeat(depth), "]".repeat(depth))];
    let sql = "SELECT count(*) FROM json_tree(?)";
    assert_eq!(given(conn, sql, &nested(1000)).unwrap(), "1000");
    assert!(given(conn, sql, &nested(1001)).is_err());
    assert!(given(conn, sql, &params!["[".repeat(500_000)]).is_err());

    // Each row holds all that is in it.
    let small = database(Options::untrusted());
    let conn = &mut small.connect();
    let wide = params![format!(
        "{}\"{}\"{}",
        "[".repeat(900),
        "x".repeat(200_000),
        "]".repeat(900)
    )];
    let error = given(conn, sql, &wide).unwrap_err();
    assert_eq!(error.code(), ErrorCode::LimitExceeded, "{error}");
}

#[test]
fn the_host_is_asked_about_it() {
    struct NoJson;
    impl Policy for NoJson {
        fn allows(&self, access: &Access<'_>) -> bool {
            access.action != Action::Call("json_each")
        }
    }
    let mut options = Options::default();
    options.policy = Arc::new(NoJson);
    let db = database(options);
    let conn = &mut db.connect();
    assert!(given(conn, "SELECT * FROM json_each('[]')", &[]).is_err());
    assert_eq!(rows(conn, "SELECT count(*) FROM json_tree('[]')"), "1");
}

#[test]
fn damaged_jsonb_is_an_error() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    let of = |bytes: &[u8]| [Value::Blob(bytes.into())];
    let sql = "SELECT key, value FROM json_each(?)";
    // `{"a": 1}`, and `[]` around itself as often as may be.
    assert_eq!(given(conn, sql, &of(b"\x4c\x17a\x131")).unwrap(), "a 1");
    let nested = |depth: usize| {
        let mut json = vec![0x0b];
        for _ in 1..depth {
            let size = u32::try_from(json.len()).unwrap().to_be_bytes();
            json = [&[0xeb][..], &size, &json].concat();
        }
        of(&json)
    };
    assert!(given(conn, sql, &nested(1000)).is_ok());
    assert!(given(conn, sql, &nested(1001)).is_err());
    for damaged in [
        // A label without a value, and one that is a number.
        &b"\x2c\x17a"[..],
        b"\x5b\x2c\x17a\x131",
        b"\x4c\x131\x17a",
        // More, or less, than its size says. A kind that is none.
        b"\x1b\x00\x00",
        b"\x3b\x00\x00",
        b"\x3b\x33\x31",
        b"\x0d",
        // What a kind cannot have in it.
        b"\x10a",
        b"\x13a",
        b"\x15.",
        b"\x17\"",
        b"\x18\\",
        b"\x39\\x4",
    ] {
        let error = given(conn, sql, &of(damaged)).unwrap_err().to_string();
        assert!(error.contains("malformed JSON"), "{damaged:x?}: {error}");
    }
}

#[test]
fn json_counts_as_memory_while_it_is_read() {
    let mut options = Options::default();
    options.running.memory = 2 << 20;
    let db = database(options);
    let conn = &mut db.connect();
    // One row, but many elements to read before.
    let wide = params![format!("[[{}1]]", "1,".repeat(100_000))];
    let sql = "SELECT count(*) FROM json_each(?)";
    let error = given(conn, sql, &wide).unwrap_err();
    assert_eq!(error.code(), ErrorCode::LimitExceeded, "{error}");
    // What was read before is not counted any more.
    conn.execute_script(
        "CREATE TABLE t(a);
         INSERT INTO t WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
             SELECT '[\"' || printf('%.*c', 60000, 'x') || '\"]' FROM n;",
    )
    .unwrap();
    let sql = "SELECT count(*), sum(length(value)) FROM t, json_each(a)";
    assert_eq!(rows(conn, sql), "100 6000000");
}
