//! The functions of JSON, `json_each` and `json_tree`.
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

/// Each query and its one row.
fn all(cases: &[(&str, &str)]) {
    let db = database(Options::default());
    let conn = &mut db.connect();
    for (sql, expected) in cases {
        assert_eq!(rows(conn, &format!("SELECT {sql}")), *expected, "{sql}");
    }
}

#[test]
fn json_is_made_and_read() {
    all(&[
        (
            r#"json(' { "a" : [ 1 , 2.50 ], b: ''x'', } ')"#,
            r#"{"a":[1,2.50],"b":"x"}"#,
        ),
        ("json(NULL)", "NULL"),
        ("json(jsonb('[1, [], \"é\"]'))", "[1,[],\"é\"]"),
        ("typeof(jsonb('[]'))", "blob"),
        (
            "json_array(1, 2.0, NULL, 'a\"', 9e999)",
            r#"[1,2.0,null,"a\"",9.0e+999]"#,
        ),
        ("json_array(), json_object()", "[] {}"),
        (
            "json_object('a', 1, 'b', json('[2]'))",
            r#"{"a":1,"b":[2]}"#,
        ),
        (
            "json_quote('a\\b'), json_quote(1), json_quote(NULL)",
            r#""a\\b" 1 null"#,
        ),
        (r#"'{"a":{"b":[5,6]}}' -> 'a' -> 'b' ->> -1"#, "6"),
        (r#"'{"a":"x"}' -> 'a', '{"a":"x"}' ->> '$.a'"#, r#""x" x"#),
        ("typeof('[1.5]' ->> 0), '[1]' -> 3", "real NULL"),
        (
            r#"json_extract('{"a":1,"b":[true]}', '$.a', '$.b', '$.c')"#,
            "[1,[true],null]",
        ),
        (
            "json_type('[1.5]'), json_type('[1.5]', '$[0]')",
            "array real",
        ),
        ("json_array_length('[1,2]'), json_array_length('{}')", "2 0"),
        (
            "json_pretty('{\"a\":[1,{}]}', ' ')",
            "{\n \"a\": [\n  1,\n  {}\n ]\n}",
        ),
        (
            "json_valid('[1]'), json_valid('[1,]'), json_valid(NULL)",
            "1 0 NULL",
        ),
        ("json_valid('[1,]', 2), json_valid(jsonb('1'), 8)", "1 1"),
        ("json_error_position('[1, 2]')", "0"),
        ("json_error_position('[1, x]') > 0", "1"),
    ]);
}

#[test]
fn json_is_changed() {
    all(&[
        (
            r#"json_set('{"a":1}', '$.a', 2, '$.b.c', json('[]'))"#,
            r#"{"a":2,"b":{"c":[]}}"#,
        ),
        (
            r#"json_insert('{"a":1}', '$.a', 2, '$.b', 3)"#,
            r#"{"a":1,"b":3}"#,
        ),
        (
            r#"json_replace('{"a":1}', '$.a', 2, '$.b', 3)"#,
            r#"{"a":2}"#,
        ),
        ("json_set('[1]', '$[#]', 2, '$[9]', 3)", "[1,2]"),
        ("json_array_insert('[1,2]', '$[1]', 'x')", r#"[1,"x",2]"#),
        ("json_set('[1]', '$', 5), json_remove('[1]', '$')", "5 NULL"),
        ("json_remove('[1,2,3]', '$[0]', '$[0]')", "[3]"),
        (r#"json_remove('{"a":1,"b":2}', '$.a')"#, r#"{"b":2}"#),
        (
            r#"json_patch('{"a":{"b":1,"c":2}}', '{"a":{"b":null,"d":{"e":null}}}')"#,
            r#"{"a":{"c":2,"d":{}}}"#,
        ),
        ("json(jsonb_set('[1]', '$[0]', 'a'))", r#"["a"]"#),
        // What is long takes a larger header.
        (
            "length(json_extract(jsonb_set('[1]', '$[0]', printf('%.*c', 70000, 'x')), '$[0]'))",
            "70000",
        ),
        (
            "json_set(NULL, '$.a', 1), json_set('[1]', NULL, 2)",
            "NULL [1]",
        ),
    ]);
}

#[test]
fn json_in_json_is_no_text() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    conn.execute_script(
        r#"CREATE TABLE t(a, b); INSERT INTO t VALUES (1, '[1]'), (1, '{"x":2}'), (2, '[3]')"#,
    )
    .unwrap();
    for (sql, expected) in [
        ("SELECT json_array(b) FROM t WHERE a = 2", r#"["[3]"]"#),
        ("SELECT json_array(json(b)) FROM t WHERE a = 2", "[[3]]"),
        (
            "SELECT json_array(CASE a WHEN 2 THEN json(b) END) FROM t WHERE a = 2",
            "[[3]]",
        ),
        (
            "SELECT json_array(json(b) || '') FROM t WHERE a = 2",
            r#"["[3]"]"#,
        ),
        (
            "SELECT json_group_array(json(b)) FROM t",
            r#"[[1],{"x":2},[3]]"#,
        ),
        (
            "SELECT json_group_array(json(b) ORDER BY b DESC) FROM t",
            r#"[{"x":2},[3],[1]]"#,
        ),
        (
            "SELECT json_group_object(a, json_array(b)) FROM t WHERE a = 2",
            r#"{"2":["[3]"]}"#,
        ),
        (
            "SELECT a, json_group_array(DISTINCT a) FROM t GROUP BY a",
            "1 [1] | 2 [2]",
        ),
        ("SELECT json_group_array(a) FROM t WHERE 0", "[]"),
        ("SELECT json_group_object(a, a) FROM t WHERE 0", "{}"),
        ("SELECT json_group_object(NULL, a) FROM t", "{}"),
        ("SELECT typeof(jsonb_group_array(a)) FROM t", "blob"),
        ("SELECT json_array(json_group_array(a)) FROM t", "[[1,1,2]]"),
        ("SELECT json_array(max(json(b))) FROM t", r#"[{"x":2}]"#),
        // As SQLite from 3.47, a subquery gives a text. `json()` makes it JSON.
        ("SELECT json_array((SELECT json('[1]')))", r#"["[1]"]"#),
        ("SELECT json_array(json((SELECT json('[1]'))))", "[[1]]"),
        (
            "SELECT json_array(j) FROM (SELECT json('[1]') AS j)",
            r#"["[1]"]"#,
        ),
        // But not one that only passes a column on.
        (
            "SELECT json_array((SELECT value FROM json_each('[[1]]')))",
            "[[1]]",
        ),
    ] {
        assert_eq!(rows(conn, sql), expected, "{sql}");
    }
}

#[test]
fn wrong_calls_say_what_is_wrong() {
    let db = database(Options::default());
    let conn = &mut db.connect();
    for (sql, expected) in [
        ("json('[1')", "malformed JSON"),
        ("json(x'ff')", "malformed JSON"),
        ("json_patch('{}', '{')", "malformed JSON"),
        ("json_extract('[]', '$[')", "bad JSON path: '$['"),
        (
            "json_set('[]', '$')",
            "json_set() needs an odd number of arguments",
        ),
        (
            "json_object('a')",
            "json_object() requires an even number of arguments",
        ),
        ("json_object(1, 2)", "json_object() labels must be TEXT"),
        ("json_array(x'ffff')", "JSON cannot hold BLOB values"),
        ("json_group_array(x'ffff')", "JSON cannot hold BLOB values"),
        (
            "json_array_insert('{}', '$.a', 1)",
            "not an array element: '$.a'",
        ),
        (
            "json_valid('1', 16)",
            "FLAGS parameter to json_valid() must be between 1 and 15",
        ),
    ] {
        let error = fails(conn, &format!("SELECT {sql}"));
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

#[test]
fn made_json_is_within_the_limits() {
    let db = database(Options::untrusted());
    let conn = &mut db.connect();
    let long = params!["x".repeat(400_000)];
    let nested = |depth| params![format!("{}{}", "[".repeat(depth), "]".repeat(depth))];
    let (nested, deepest) = (nested(900), nested(999));
    for (sql, given_) in [
        ("SELECT json_array(?1, ?1, ?1)", &long),
        (
            "SELECT json_group_array(?1) FROM json_each('[1,2,3]')",
            &long,
        ),
        (
            "SELECT json_set('[1,2,3]', '$[0]', ?1, '$[1]', ?1, '$[2]', ?1)",
            &long,
        ),
        // Each line is as long as it is deep.
        ("SELECT json_pretty(?1, printf('%2000s', ''))", &nested),
        // Deeper than JSON can be.
        ("SELECT json(json_array(json_array(json(?1))))", &deepest),
        ("SELECT jsonb_array(json_array(json(?1)))", &deepest),
        ("SELECT jsonb_set('[[1]]', '$[0][0]', json(?1))", &deepest),
    ] {
        let error = given(conn, sql, given_).unwrap_err();
        let limited = error.code() == ErrorCode::LimitExceeded;
        assert!(
            limited || error.to_string().contains("malformed JSON"),
            "{sql}: {error}"
        );
    }
}

#[test]
fn rare_calls_give_what_sqlite_gives() {
    all(&[
        // A label, as there is no such place in an array.
        (r#"'{"[]":1}' -> '[]'"#, "1"),
        // Of equal values the first, or for `min()` the last, which here is JSON.
        (
            "json_array(max('null', json('null')), min('null', json('null')))",
            r#"["null",null]"#,
        ),
        // Characters and not bytes.
        (r#"json_error_position('["é",x]')"#, "6"),
        // A column beside an aggregate.
        (
            "json_array(value), count(*) FROM json_each('[[1]]')",
            "[[1]] 1",
        ),
    ]);
}

#[test]
fn json_is_limited_on_its_way_to_the_result() {
    let mut options = Options::default();
    options.running.length = 100;
    options.running.memory = 2 << 20;
    let db = database(options);
    let conn = &mut db.connect();
    let x = |count: usize| params!["x".repeat(count)];
    let group = "SELECT length(json_group_array(?)) FROM json_each('[1]')";
    assert_eq!(given(conn, group, &x(96)).unwrap(), "100");
    let set = "SELECT json_set('{}', '$.a', ?1, '$.b', ?1, '$', 1)";
    assert_eq!(given(conn, set, &x(40)).unwrap(), "1");
    for (sql, count) in [(group, 97), (set, 60)] {
        let error = given(conn, sql, &x(count)).unwrap_err();
        assert_eq!(error.code(), ErrorCode::LimitExceeded, "{sql}");
    }

    let mut options = Options::default();
    options.running.memory = 2 << 20;
    let db = database(options);
    let conn = &mut db.connect();
    let wide = params![format!("[{}1]", "1,".repeat(100_000))];
    let error = given(conn, "SELECT json_array_length(?)", &wide).unwrap_err();
    assert_eq!(error.code(), ErrorCode::LimitExceeded, "{error}");
}
