//! What the parser makes of a text. That it reads what SQLite reads is checked in
//! `referee/tests/syntax.rs`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use otf_sqldb_syntax::{
    Child, ColumnConstraint, Error, ErrorKind, Explain, Expr, Literal, Options, Parsed, Quote,
    ResultColumn, Statement, TableBody, parse, print,
};

fn read(sql: &str) -> Parsed {
    match parse(sql, 0, &Options::default()) {
        Ok(Some(parsed)) => parsed,
        other => panic!("{sql}: {other:?}"),
    }
}

fn refuse(sql: &str) -> Error {
    match parse(sql, 0, &Options::default()) {
        Err(error) => error,
        Ok(parsed) => panic!("{sql}: {parsed:?}"),
    }
}

/// The columns of a `SELECT` without its first word, printed.
fn bound(sql: &str) -> String {
    let printed = print(&read(&format!("SELECT {sql}")));
    printed.strip_prefix("SELECT ").unwrap().to_owned()
}

fn only_expr(parsed: &Parsed) -> &Expr {
    let Statement::Select(id) = parsed.statement else {
        panic!("no query");
    };
    let mut first = None;
    parsed.tree.select(id).children(&mut |child| {
        if let Child::Expr(id) = child {
            first.get_or_insert(id);
        }
    });
    parsed.tree.expr(first.unwrap())
}

#[test]
fn operators_bind_as_in_sqlite() {
    for (sql, expected) in [
        ("1 + 2 * 3", "( 1 + ( 2 * 3 ) )"),
        ("1 - 2 - 3", "( ( 1 - 2 ) - 3 )"),
        ("1 OR 2 AND 3", "( 1 OR ( 2 AND 3 ) )"),
        ("NOT 1 = 2", "( NOT ( 1 = 2 ) )"),
        ("1 = NOT 2 = 3", "( 1 = ( NOT ( 2 = 3 ) ) )"),
        ("1 + NOT 2 AND 3", "( ( 1 + ( NOT 2 ) ) AND 3 )"),
        ("- 1 COLLATE x", "( ( - 1 ) COLLATE x )"),
        ("1 || 2 COLLATE x", "( 1 || ( 2 COLLATE x ) )"),
        ("1 = 2 NOT NULL", "( ( 1 = 2 ) NOTNULL )"),
        ("1 AND 2 NOT NULL", "( 1 AND ( 2 NOTNULL ) )"),
        ("1 < 2 = 3", "( ( 1 < 2 ) = 3 )"),
        ("1 = 2 < 3", "( 1 = ( 2 < 3 ) )"),
        ("1 BETWEEN 2 AND 3 AND 4", "( ( 1 BETWEEN 2 AND 3 ) AND 4 )"),
        ("1 BETWEEN 2 = 3 AND 4", "( 1 BETWEEN ( 2 = 3 ) AND 4 )"),
        ("1 BETWEEN 2 AND 3 = 4", "( ( 1 BETWEEN 2 AND 3 ) = 4 )"),
        (
            "1 LIKE 2 || 3 ESCAPE 4 || 5",
            "( 1 LIKE ( 2 || 3 ) ESCAPE ( 4 || 5 ) )",
        ),
        ("1 LIKE 2 ESCAPE 3 < 4", "( 1 LIKE 2 ESCAPE ( 3 < 4 ) )"),
        ("1 IS NOT 2 IS 3", "( ( 1 IS NOT 2 ) IS 3 )"),
        ("1 IS DISTINCT FROM 2", "( 1 IS NOT 2 )"),
        ("1 IS NOT DISTINCT FROM 2", "( 1 IS 2 )"),
        ("(1)", "1"),
        ("(1, 2)", "( 1 , 2 )"),
        ("1 IN ((SELECT 2))", "( 1 IN ( SELECT 2 ) )"),
    ] {
        assert_eq!(bound(sql), expected, "{sql}");
    }
}

#[test]
fn a_limit_with_a_comma_has_the_offset_first() {
    assert_eq!(bound("1 LIMIT 2, 3"), "1 LIMIT 3 OFFSET 2");
}

#[test]
fn lists_end_where_they_must() {
    for sql in [
        "CREATE TABLE t (a, UNIQUE (a),)",
        "CREATE TABLE t (a, UNIQUE (a), b)",
        "CREATE TABLE t (a,)",
        "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING ON CONFLICT DO NOTHING",
        "INSERT INTO t VALUES (1),",
        "SELECT 1,",
    ] {
        let kind = refuse(sql).kind;
        assert!(
            matches!(kind, ErrorKind::Syntax(_) | ErrorKind::Incomplete),
            "{sql}"
        );
    }
}

#[test]
fn printed_names_stay_names() {
    assert_eq!(bound("with + 1"), "( `with` + 1 )");
    assert_eq!(bound("a AS left"), "a AS left");
}

/// The `AND` of a `BETWEEN` is the first that nothing else takes. An `OR` takes
/// all that follow it.
#[test]
fn an_or_takes_the_and_of_a_between() {
    let error = refuse("SELECT 1 BETWEEN 2 OR 3 AND 4 AND 5");
    assert_eq!(error.kind, ErrorKind::Incomplete);
}

#[test]
fn values() {
    let value = |sql: &str| match only_expr(&read(&format!("SELECT {sql}"))) {
        Expr::Literal(value) => value.clone(),
        other => panic!("{sql}: {other:?}"),
    };
    for (sql, expected) in [
        ("NULL", Literal::Null),
        ("007", Literal::Integer(7)),
        ("1_000", Literal::Integer(1000)),
        ("0xFF", Literal::Integer(255)),
        ("0xf_f", Literal::Integer(255)),
        ("0xffffffffffffffff", Literal::Integer(-1)),
        ("0x000000000000000000001", Literal::Integer(1)),
        ("9223372036854775807", Literal::Integer(i64::MAX)),
        (
            "9223372036854775808",
            Literal::Real(9_223_372_036_854_775_808.0),
        ),
        ("-9223372036854775808", Literal::Integer(i64::MIN)),
        ("-(9223372036854775808)", Literal::Integer(i64::MIN)),
        ("-(+ + +9223372036854775808)", Literal::Integer(i64::MIN)),
        ("1.", Literal::Real(1.0)),
        (".5e1", Literal::Real(5.0)),
        ("1e999", Literal::Real(f64::INFINITY)),
        ("'it''s'", Literal::Text("it's".into())),
        ("x'0aF1'", Literal::Blob([10, 0xf1].into())),
    ] {
        assert_eq!(value(sql), expected, "{sql}");
    }
    for sql in ["1__0", "1_", "1_.5", "1._5", "0xf_", "0x1_g"] {
        let error = refuse(&format!("SELECT {sql}"));
        assert_eq!(error.kind, ErrorKind::Unrecognized, "{sql}");
    }
    for sql in ["-0x8000000000000000", "0x10000000000000000"] {
        let error = refuse(&format!("SELECT {sql}"));
        assert!(matches!(error.kind, ErrorKind::Invalid(_)), "{sql}");
    }
}

#[test]
fn names_keep_how_they_were_quoted() {
    let sql = "SELECT a, \"b\"\"c\", [d], `e``f`, 't'.g";
    let parsed = read(sql);
    let mut names = Vec::new();
    let Statement::Select(id) = parsed.statement else {
        panic!("no query");
    };
    parsed.tree.select(id).children(&mut |child| {
        let Child::Expr(id) = child else { return };
        let Expr::Column { column, .. } = parsed.tree.expr(id) else {
            return;
        };
        let written = &sql[column.at.start as usize..column.at.end as usize];
        names.push((column.text.to_string(), column.quote, written));
    });
    let expected = [
        ("a", Quote::None, "a"),
        ("b\"c", Quote::Double, "\"b\"\"c\""),
        ("d", Quote::Other, "[d]"),
        ("e`f", Quote::Other, "`e``f`"),
        ("g", Quote::None, "g"),
    ];
    let expected = expected.map(|(text, quote, written)| (text.to_owned(), quote, written));
    assert_eq!(names, expected);
}

#[test]
fn parameters_are_numbered_as_in_sqlite() {
    let parsed = read("SELECT ?, :a, ?5, ?, :a, @a, ?2, $b::c(d)");
    let names: Vec<_> = parsed
        .tree
        .parameters()
        .iter()
        .map(Option::as_deref)
        .collect();
    let b = Some("$b::c(d)");
    assert_eq!(
        names,
        [
            None,
            Some(":a"),
            None,
            None,
            Some("?5"),
            None,
            Some("@a"),
            b
        ]
    );
    assert_eq!(print(&read("SELECT ?2, ?")), "SELECT ?2 , ?3");
    let options = Options {
        parameters: 3,
        ..Options::default()
    };
    assert!(parse("SELECT ?3", 0, &options).is_ok());
    for sql in ["SELECT ?4", "SELECT ?3, ?", "SELECT ?99999999999999999999"] {
        let error = parse(sql, 0, &options).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Limit("parameters"));
    }
    assert!(matches!(refuse("SELECT ?0").kind, ErrorKind::Invalid(_)));
    assert!(matches!(refuse("SELECT #1").kind, ErrorKind::Syntax(_)));
}

#[test]
fn one_statement_at_a_time() {
    let sql = " ; SELECT 1 -- one\n ; ;SELECT 2;/* rest";
    let first = parse(sql, 0, &Options::default()).unwrap().unwrap();
    assert_eq!(&sql[first.at.clone()], "SELECT 1");
    let second = parse(sql, first.next, &Options::default())
        .unwrap()
        .unwrap();
    assert_eq!(&sql[second.at.clone()], "SELECT 2");
    assert_eq!(parse(sql, second.next, &Options::default()), Ok(None));
    assert_eq!(parse("", 0, &Options::default()), Ok(None));
    assert_eq!(parse("SELECT 1", 100, &Options::default()), Ok(None));
    let sql = "CREATE TRIGGER r INSERT ON t BEGIN SELECT 1; SELECT 2; END; SELECT 3";
    assert_eq!(&sql[read(sql).next..], " SELECT 3");
    assert_eq!(read("EXPLAIN SELECT 1").explain, Some(Explain::Program));
    assert_eq!(
        read("EXPLAIN QUERY PLAN SELECT 1").explain,
        Some(Explain::Plan)
    );
}

#[test]
fn the_text_of_columns_defaults_and_checks() {
    let sql = "SELECT (a) + 1 AS x, ( b ) FROM t";
    let parsed = read(sql);
    let Statement::Select(id) = parsed.statement else {
        panic!("no query");
    };
    let otf_sqldb_syntax::Core::Query(query) = &parsed.tree.select(id).first else {
        panic!("no query");
    };
    let texts: Vec<&str> = query
        .columns
        .iter()
        .map(|column| match column {
            ResultColumn::Expr { at, .. } => &sql[at.start as usize..at.end as usize],
            _ => "",
        })
        .collect();
    assert_eq!(texts, ["(a) + 1", "( b )"]);

    let sql = "CREATE TABLE t (a decimal( 1,2 ) DEFAULT - 5, b GENERATED ALWAYS AS (a), \
               c int GENERATED ALWAYS AS ( a ), d DEFAULT word CHECK ( d > 1 ), e DEFAULT TRUE)";
    let parsed = read(sql);
    let Statement::CreateTable(table) = &parsed.statement else {
        panic!("no table");
    };
    let TableBody::Columns { columns, .. } = &table.body else {
        panic!("no columns");
    };
    let types: Vec<&str> = columns.iter().map(|column| &*column.type_name.0).collect();
    assert_eq!(types, ["decimal( 1,2 )", "", "int", "", ""]);
    let written: Vec<&str> = columns
        .iter()
        .flat_map(|column| &column.constraints)
        .filter_map(|constraint| match &constraint.rule {
            ColumnConstraint::Default(value)
            | ColumnConstraint::Check(value)
            | ColumnConstraint::Generated { value, .. } => {
                Some(&sql[value.at.start as usize..value.at.end as usize])
            }
            _ => None,
        })
        .collect();
    assert_eq!(written, ["- 5", "a", "a", "word", "d > 1", "TRUE"]);
}

#[test]
fn errors_say_what_and_where_but_no_values() {
    for (sql, at, text) in [
        (
            "SELECT * FORM t",
            9..13,
            "syntax error near \"FORM\" (at byte 9)",
        ),
        ("SELECT 1 +", 10..10, "the statement is not complete"),
        (
            "SELECT a 'x' 'secret'",
            13..21,
            "syntax error near a string (at byte 13)",
        ),
        (
            "SELECT a 5",
            9..10,
            "syntax error near a number (at byte 9)",
        ),
        ("SELECT 'open", 7..12, "unrecognised characters at byte 7"),
        ("SELECT \0", 7..8, "unrecognised characters at byte 7"),
        ("TABLE t", 0..5, "syntax error near \"TABLE\" (at byte 0)"),
        ("ATTACH 'x' AS y", 0..6, "not supported: ATTACH"),
        ("DETACH y", 0..6, "not supported: DETACH"),
        ("VACUUM INTO 'x'", 7..11, "not supported: VACUUM INTO"),
        ("BEGIN CONCURRENT", 6..16, "not supported: BEGIN CONCURRENT"),
    ] {
        let error = refuse(sql);
        assert_eq!(
            (error.at.clone(), error.to_string()),
            (at, text.into()),
            "{sql}"
        );
    }
    for sql in [
        "SELECT 1 ORDER BY 1 UNION SELECT 2",
        "SELECT 1 LIMIT 1 UNION SELECT 2",
        "SELECT * FROM t ON 1",
        "SELECT * FROM t LEFT INNER JOIN u",
        "SELECT * FROM t NATURAL wrong JOIN u",
        "SELECT sum(a) OVER (ROWS 1 FOLLOWING)",
        "CREATE TABLE t (a) WITHOUT x",
        "CREATE TABLE t (a) x",
        "CREATE TRIGGER r INSERT ON t BEGIN DELETE FROM t RETURNING a; END",
        "CREATE TRIGGER r INSERT ON t BEGIN DELETE FROM t INDEXED BY i; END",
    ] {
        assert!(matches!(refuse(sql).kind, ErrorKind::Invalid(_)), "{sql}");
    }
}

#[test]
fn a_nul_character_does_not_end_the_text() {
    for sql in [
        "SELECT 1 \0 garbage",
        "SELECT 'a\0b'",
        "SELECT \"a\0b\"",
        "SELECT 1 /* \0 */",
        "SELECT 1 -- \0",
    ] {
        assert_eq!(refuse(sql).kind, ErrorKind::Unrecognized, "{sql:?}");
    }
}

#[test]
fn an_old_schema_may_hold_what_is_refused_now() {
    let sql = "CREATE TABLE t (a, FOREIGN KEY (a COLLATE x DESC) REFERENCES u (b ASC))";
    assert!(matches!(refuse(sql).kind, ErrorKind::Syntax(_)));
    let options = Options {
        schema: true,
        ..Options::default()
    };
    assert!(parse(sql, 0, &options).is_ok());
}

#[test]
fn generated_always_can_be_a_type() {
    let sql = "CREATE TABLE t (a, b generated always (1), c generated always AS (1))";
    let printed = print(&read(sql));
    let expected = "CREATE TABLE t ( a , b generated always (1) , c GENERATED ALWAYS AS ( 1 ) )";
    assert_eq!(printed, expected);
}

#[test]
fn a_column_generated_twice_is_printed_so_that_it_can_be_read() {
    let printed = print(&read("CREATE TABLE t (a AS (0) AS (1) x AS (2))"));
    let expected = "CREATE TABLE t ( a GENERATED ALWAYS AS ( 0 ) AS ( 1 ) x AS ( 2 ) )";
    assert_eq!(printed, expected);
    assert_eq!(print(&read(&printed)), printed);
    // `GENERATED` is taken for the storage here, by SQLite too.
    refuse("CREATE TABLE t (a AS (0) GENERATED ALWAYS AS (1))");
}

/// Each kind of nesting, far deeper than any stack would take.
#[test]
fn deep_nesting_is_an_error() {
    let deep = 200_000;
    let shapes = [
        ("SELECT ", "(", "1", ")", ""),
        ("SELECT ", "- ", "1", "", ""),
        ("SELECT ", "NOT ", "1", "", ""),
        ("SELECT ", "f(", "1", ")", ""),
        ("SELECT ", "(SELECT ", "1", ")", ""),
        ("SELECT ", "1 IN (", "1", ")", ""),
        ("SELECT ", "1 BETWEEN ", "1", "", ""),
        ("SELECT ", "CASE WHEN ", "1", "", ""),
        ("SELECT ", "1 OR NOT ", "1", "", ""),
        ("SELECT * FROM ", "(", "t", ")", ""),
        ("SELECT * FROM ", "(SELECT * FROM ", "t", ")", ""),
        ("", "WITH x AS (", "SELECT 1", ") SELECT 1", ""),
        ("CREATE TABLE t (a CHECK (", "(", "1", ")", "))"),
        ("SELECT sum(1) OVER (ORDER BY ", "(", "1", ")", ")"),
        ("CREATE TABLE t (a CHECK (1", " + 1", "", "", "))"),
        // These do not nest in the text, and do in the tree.
        ("SELECT 1", " + 1", "", "", ""),
        ("SELECT 1", " ISNULL", "", "", ""),
        ("SELECT 1", " COLLATE x", "", "", ""),
        ("SELECT 1", " LIKE 1", "", "", ""),
    ];
    let text = |shape: (&str, &str, &str, &str, &str), times: usize| {
        let (before, open, middle, close, after) = shape;
        [
            before,
            &open.repeat(times),
            middle,
            &close.repeat(times),
            after,
        ]
        .concat()
    };
    for shape in shapes {
        let options = Options {
            common_tables: usize::MAX,
            ..Options::default()
        };
        let error = parse(&text(shape, deep), 0, &options).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Limit("nesting"), "{shape:?}");
        if !matches!(shape.1, "1 BETWEEN " | "CASE WHEN ") {
            read(&text(shape, 400));
            let parsed = read(&text(shape, 300));
            assert!(!print(&parsed).is_empty());
        }
        let options = Options {
            common_tables: usize::MAX,
            ..Options::untrusted()
        };
        let untrusted = parse(&text(shape, 101), 0, &options);
        assert_eq!(
            untrusted.unwrap_err().kind,
            ErrorKind::Limit("nesting"),
            "{shape:?}"
        );
    }
    // Brackets in the arguments of a module are only counted.
    let sql = format!(
        "CREATE VIRTUAL TABLE t USING m({}{})",
        "(".repeat(deep),
        ")".repeat(deep)
    );
    read(&sql);
}

#[test]
fn limits() {
    let options = Options {
        text: 40,
        compound: 2,
        common_tables: 1,
        arguments: 2,
        ..Options::default()
    };
    let read = |sql: &str| {
        parse(sql, 0, &options)
            .map(|_| ())
            .map_err(|error| error.kind)
    };
    for (sql, what) in [
        ("SELECT 1 UNION SELECT 2 UNION SELECT 3", "parts of a query"),
        (
            "WITH a AS (SELECT 1), b AS (SELECT 2) SELECT 3",
            "common table expressions",
        ),
        ("SELECT f(1, 2, 3)", "arguments of a function"),
        ("SELECT * FROM f(1, 2, 3)", "arguments of a function"),
    ] {
        assert_eq!(read(sql), Err(ErrorKind::Limit(what)), "{sql}");
    }
    assert_eq!(read("SELECT 1 UNION SELECT 2"), Ok(()));
    assert_eq!(read("WITH a AS (SELECT 1) SELECT 2"), Ok(()));
    assert_eq!(read("SELECT f(1, 2)"), Ok(()));
    // Exactly 40 bytes, then more, cut in every kind of token.
    let fits = format!("SELECT '{}'", "a".repeat(31));
    assert_eq!(fits.len(), 40);
    assert_eq!(read(&fits), Ok(()));
    assert_eq!(read(&format!("{fits}; {fits}; {fits}")), Ok(()));
    for long in [
        format!("SELECT '{}'", "é".repeat(100)),
        format!("SELECT {}", "é".repeat(100)),
        format!("SELECT {}", "1, ".repeat(100)),
        format!("SELECT {}", "1 + ".repeat(100)),
        format!("SELECT 1 {} + 1", " ".repeat(100)),
        format!("SELECT 1 /* {} */ + 1", "é".repeat(100)),
        format!("SELECT 1 FROM t {} WHERE 1", " ".repeat(100)),
    ] {
        assert_eq!(
            read(&long),
            Err(ErrorKind::Limit("bytes of a statement")),
            "{long}"
        );
    }
}

/// Where the parts of a table are, as `ALTER TABLE` needs to edit the text.
#[test]
fn the_parts_of_a_table_know_their_text() {
    let sql = "CREATE TABLE t(a /* x */ INT NOT NULL -- y\n , \"b\" CONSTRAINT n CHECK (b>1) ,\
               CONSTRAINT m CHECK (a) CHECK (b) ) STRICT";
    let parsed = read(sql);
    let Statement::CreateTable(create) = &parsed.statement else {
        panic!("{:?}", parsed.statement);
    };
    let TableBody::Columns {
        columns,
        constraints,
        close,
        ..
    } = &create.body
    else {
        panic!("{:?}", create.body);
    };
    let text = |at: &std::ops::Range<u32>| &sql[at.start as usize..at.end as usize];
    let parts: Vec<_> = columns
        .iter()
        .map(|column| {
            let own: Vec<_> = column.constraints.iter().map(|own| text(&own.at)).collect();
            (text(&column.at), &sql[column.next as usize..][..1], own)
        })
        .collect();
    assert_eq!(
        parts,
        [
            ("a /* x */ INT NOT NULL", ",", vec![" NOT NULL -- y\n "]),
            (
                "\"b\" CONSTRAINT n CHECK (b>1)",
                ",",
                vec![" CONSTRAINT n CHECK (b>1) "]
            ),
        ]
    );
    let own: Vec<_> = constraints.iter().map(|own| text(&own.at)).collect();
    assert_eq!(own, ["CONSTRAINT m CHECK (a) ", " CHECK (b) "]);
    assert_eq!(&sql[*close as usize..], ") STRICT");
}
