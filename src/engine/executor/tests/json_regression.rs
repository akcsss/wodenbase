//! MySQL 8.0.46 cross-checks for SQL comparisons, defaults and table conversions.
use super::support::query_rows;
use super::*;

fn column(engine: &StorageQueryEngine, sql: &str) -> Vec<String> {
    query_rows(engine, sql)
        .into_iter()
        .map(|r| r[0].to_display_string())
        .collect()
}

#[test]
fn object_comparison_separates_key_order_from_storage() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE objects(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute(
        r#"INSERT INTO objects VALUES (1,'{"aa":1}'),(2,'{"b":1}'),(3,'{"aa":2}'),(4,'{"b":2}')"#,
    )
    .unwrap();
    use crate::engine::executor::vec::config::{enter_mode, VecMode};
    for mode in [VecMode::Off, VecMode::On] {
        let _scope = enter_mode(mode);
        assert_eq!(
            column(
                &e,
                r#"SELECT id FROM objects WHERE j < CAST('{"b":1}' AS JSON) ORDER BY id"#
            ),
            ["1", "3"]
        );
        assert_eq!(
            column(
                &e,
                r#"SELECT id FROM objects WHERE j = CAST('{"b":1}' AS JSON)"#
            ),
            ["2"]
        );
    }
    for (a, b) in [
        (r#"{"aa":1}"#, r#"{"b":1}"#),
        (r#"{"x":0,"aa":1}"#, r#"{"x":0,"z":1}"#),
        (r#"[{"aa":1}]"#, r#"[{"b":1}]"#),
        (r#"{"aaaa":1}"#, r#"{"文":1}"#),
    ] {
        let sql = format!("SELECT CAST('{a}' AS JSON)<CAST('{b}' AS JSON),CAST('{b}' AS JSON)>CAST('{a}' AS JSON)");
        assert_eq!(
            query_rows(&e, &sql)[0],
            [Value::Int(1), Value::Int(1)],
            "{sql}"
        );
    }
    assert_eq!(
        column(&e, r#"SELECT JSON_KEYS('{"aa":1,"b":1}')"#),
        [r#"["b", "aa"]"#]
    );
    assert_eq!(
        column(
            &e,
            r#"SELECT COUNT(DISTINCT j) FROM (SELECT CAST('{"aa":1,"b":1}' AS JSON) AS j UNION ALL SELECT CAST('{"b":1,"aa":1}' AS JSON)) d"#
        ),
        ["1"]
    );
}

#[test]
fn json_value_typed_defaults_are_validated_even_on_a_hit() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (args, expected) in [
        (
            r#"'{"a":1}','$.a' RETURNING JSON DEFAULT '2' ON EMPTY"#,
            "1",
        ),
        ("'{}','$.a' RETURNING JSON DEFAULT 'true' ON EMPTY", "true"),
        (
            r#"'[1,2]','$[*]' RETURNING JSON DEFAULT '{"fallback":1}' ON ERROR"#,
            r#"{"fallback": 1}"#,
        ),
        (
            r#"'{}','$.a' RETURNING JSON DEFAULT '"word"' ON EMPTY"#,
            r#""word""#,
        ),
        ("'{}','$.a' RETURNING JSON DEFAULT 'null' ON EMPTY", "null"),
        ("'{}','$.a' RETURNING JSON DEFAULT -34 ON EMPTY", "-34"),
        ("'bad','$' RETURNING JSON DEFAULT '[2]' ON ERROR", "[2]"),
    ] {
        let sql = format!("SELECT JSON_VALUE({args})");
        let row = query_rows(&e, &sql);
        assert!(matches!(row[0][0], Value::Json(_)), "{sql}");
        assert_eq!(row[0][0].to_display_string(), expected, "{sql}");
    }
    let sql = "SELECT JSON_VALUE('null','$' RETURNING JSON DEFAULT '1' ON EMPTY),
                      JSON_VALUE(NULL,'$' RETURNING JSON DEFAULT '2' ON ERROR)";
    assert_eq!(query_rows(&e, sql)[0], [Value::Null, Value::Null]);
}

#[test]
fn json_value_default_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (target, default, code) in [
        ("JSON", "'bad'", 3141),
        ("SIGNED", "'oops'", 1292),
        ("UNSIGNED", "'1.2'", 1292),
        ("SIGNED", "'9223372036854775809'", 1690),
        ("UNSIGNED", "-1", 1690),
        ("DECIMAL(5,1)", "'bad'", 1292),
        ("DOUBLE", "'oops'", 1292),
        ("CHAR(1)", "'xx'", 1690),
    ] {
        for action in ["EMPTY", "ERROR"] {
            let sql = format!(
                "SELECT JSON_VALUE('1','$' RETURNING {target} DEFAULT {default} ON {action})"
            );
            assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
        }
    }
}

#[test]
fn json_table_numeric_strings_keep_significant_trailing_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (ty, expected) in [
        ("INT", ["-1", "7", "7", "-1"]),
        ("DOUBLE", ["-1", "7", "7", "7"]),
        ("DECIMAL(5,1)", ["7.0", "7.0", "7.0", "7.0"]),
    ] {
        let sql = format!(
            r#"SELECT v FROM JSON_TABLE('["7 "," 7","7","7.0"]','$[*]' COLUMNS(v {ty} PATH '$' DEFAULT '-1' ON ERROR)) jt"#
        );
        assert_eq!(column(&e, &sql), expected, "{ty}");
    }
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute(r#"INSERT INTO docs VALUES (1,'{"y":"7 "}'),(2,'{"y":" 7"}')"#)
        .unwrap();
    let sql = "SELECT JSON_VALUE(j,'$.y' RETURNING SIGNED DEFAULT -1 ON ERROR),v
               FROM docs, JSON_TABLE(j,'$' COLUMNS(v INT PATH '$.y' DEFAULT '-1' ON ERROR)) jt
               ORDER BY id";
    assert_eq!(
        query_rows(&e, sql),
        vec![vec![Value::Int(-1); 2], vec![Value::Int(7); 2]]
    );
    assert_eq!(
        column(
            &e,
            r#"SELECT v FROM JSON_TABLE('["7 "," 7"]','$[*]' COLUMNS(v YEAR PATH '$' DEFAULT '2000' ON ERROR)) jt"#
        ),
        ["2000", "2007"]
    );
}

#[test]
fn json_table_rounds_double_once_before_range_check() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (doc, ty, want) in [
        (
            "[-128.5,-127.5,-0.5,0.5,126.5,127.5]",
            "TINYINT",
            vec!["-128", "-128", "0", "0", "126", "42"],
        ),
        (
            "[-0.5,-0.4,0.5,254.5,255.5]",
            "TINYINT UNSIGNED",
            vec!["0", "0", "0", "254", "42"],
        ),
        (
            "[-32768.5,32767.5,1e100]",
            "SMALLINT",
            vec!["-32768", "42", "42"],
        ),
        (
            "[-2147483648.5,2147483647.5]",
            "INT",
            vec!["-2147483648", "42"],
        ),
        (
            "[18446744073709551615,1.8446744073709552e19]",
            "BIGINT UNSIGNED",
            vec!["18446744073709551615", "42"],
        ),
    ] {
        let sql = format!(
            "SELECT v FROM JSON_TABLE('{doc}','$[*]'
                          COLUMNS(v {ty} PATH '$' DEFAULT '42' ON ERROR)) jt"
        );
        assert_eq!(column(&e, &sql), want, "{ty}");
    }
    let sql = "SELECT v FROM JSON_TABLE(
        JSON_ARRAY(CAST(2.5 AS DECIMAL(3,1)),CAST(-2.5 AS DECIMAL(3,1))),
        '$[*]' COLUMNS(v INT PATH '$')) jt";
    assert_eq!(column(&e, sql), ["3", "-3"]);
}

#[test]
fn json_merge_binary_preserves_types_and_patch_policy() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, expected) in [
        (
            r#"JSON_MERGE_PATCH('{"aa":1,"k":{"a":1}}','{"k":{"a":null,"z":3},"b":{"c":null}}','{"aa":null,"文":5}')"#,
            r#"{"b": {}, "k": {"z": 3}, "文": 5}"#,
        ),
        (
            r#"JSON_MERGE_PATCH('5','{"a":{"b":null},"x":null}')"#,
            r#"{"a": {}}"#,
        ),
        (
            r#"JSON_MERGE_PATCH(NULL,'{}','[1]','{"a":2}')"#,
            r#"{"a": 2}"#,
        ),
        (
            r#"JSON_MERGE_PRESERVE('{"a":[1],"q":1}','{"a":[2,3],"q":null}','{"a":4}')"#,
            r#"{"a": [1, 2, 3, 4], "q": [1, null]}"#,
        ),
        (
            r#"JSON_MERGE_PRESERVE('1','[2,3]','{"a":null}')"#,
            r#"[1, 2, 3, {"a": null}]"#,
        ),
        (
            r#"JSON_MERGE_PRESERVE('{"x":{"z":1}}','{"x":{"a":3,"z":2}}')"#,
            r#"{"x": {"a": 3, "z": [1, 2]}}"#,
        ),
    ] {
        assert_eq!(column(&e, &format!("SELECT {expr}")), [expected], "{expr}");
    }
    let sql = "SELECT JSON_MERGE_PATCH(NULL,'{}'), JSON_MERGE_PRESERVE('1',NULL)";
    assert_eq!(query_rows(&e, sql)[0], [Value::Null, Value::Null]);
    let sql = "SELECT JSON_TYPE(JSON_EXTRACT(JSON_MERGE_PATCH(JSON_OBJECT('n',CAST(1.20 AS DECIMAL(5,2))),'{}'),'$.n')),
               JSON_TYPE(JSON_EXTRACT(JSON_MERGE_PRESERVE(JSON_OBJECT('t',CAST('2024-01-02' AS DATE)),JSON_OBJECT('t',TRUE)),'$.t[0]'))";
    assert_eq!(
        query_rows(&e, sql)[0],
        [
            Value::String("DECIMAL".into()),
            Value::String("DATE".into())
        ]
    );
}

#[test]
fn json_length_wildcard_counts_distinct_locations() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let sql = r#"SELECT JSON_LENGTH('{"a":[1,1,null]}','$.a[*]'),
                        JSON_LENGTH('[1,1,2]','$**[0]'),
                        JSON_LENGTH('[{"a":1},{"a":1}]','$[*].a'),
                        JSON_LENGTH('[]','$[*]'), JSON_LENGTH('1','$[*]'),
                        JSON_LENGTH('{"a":1}','$.a'),JSON_LENGTH('{}','$.a')"#;
    assert_eq!(
        query_rows(&e, sql)[0],
        [
            Value::Int(3),
            Value::Int(3),
            Value::Int(2),
            Value::Null,
            Value::Null,
            Value::Int(1),
            Value::Null
        ]
    );
}

#[test]
fn json_value_prepared_defaults_retain_json_type_and_rebind() {
    use super::support::execute_materialized;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut run = |sql: &str| execute_materialized(&e, &mut session, sql);
    run("PREPARE jv FROM 'SELECT JSON_VALUE(?, ''$.x'' RETURNING JSON DEFAULT ? ON EMPTY)'")
        .unwrap();
    for (doc, default, expected) in [
        ("{}", "true", "true"),
        ("{}", r#"{"x":1}"#, r#"{"x": 1}"#),
        (r#"{"x":false}"#, "2", "false"),
    ] {
        run(&format!("SET @doc='{doc}', @fallback='{default}'")).unwrap();
        let QueryResponse::ResultSet(rs) = run("EXECUTE jv USING @doc, @fallback").unwrap() else {
            panic!("expected JSON value")
        };
        assert_eq!(rs.columns[0].column_type, ColumnType::Json);
        assert!(matches!(rs.rows[0][0], Value::Json(_)));
        assert_eq!(rs.rows[0][0].to_display_string(), expected);
    }
    run("SET @fallback='bad'").unwrap();
    assert_eq!(
        run("EXECUTE jv USING @doc, @fallback").unwrap_err().code(),
        3141
    );
}

#[test]
fn json_table_and_value_use_only_the_required_wildcard_matches() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let doc = r#"[{"x":1},{"x":1},{"x":3}]"#;
    let sql = format!(
        "SELECT JSON_VALUE('{doc}', '$[*].x' RETURNING SIGNED DEFAULT 42 ON ERROR),
        jt.has_x, jt.scalar_x, jt.all_x FROM JSON_TABLE('{doc}', '$' COLUMNS(
            has_x INT EXISTS PATH '$[*].x',
            scalar_x INT PATH '$[*].x' DEFAULT 42 ON ERROR,
            all_x JSON PATH '$[*].x')) jt"
    );
    let rows = query_rows(&e, &sql);
    assert_eq!(
        &rows[0][..3],
        &[Value::Int(42), Value::Int(1), Value::Int(42)]
    );
    assert_eq!(rows[0][3].to_display_string(), "[1, 1, 3]");
}

/// Run in isolation with `cargo test -p wodenbase --lib json_merge_path_benchmark -- --ignored --nocapture`.
#[test]
#[ignore = "manual SQL timing comparison for JSON object merges and wildcard paths"]
fn json_merge_path_benchmark() {
    use std::time::Instant;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE bench(id INT PRIMARY KEY,a JSON,b JSON,c JSON)")
        .unwrap();
    let time = |n, name, expr, expected: usize| {
        let sql = format!("SELECT {expr} FROM bench WHERE id={n}");
        let mut samples = Vec::new();
        for i in 0..8 {
            let start = Instant::now();
            let rows = query_rows(&e, &sql);
            let elapsed = start.elapsed().as_micros();
            assert_eq!(
                rows[0][0].to_display_string(),
                expected.to_string(),
                "{sql}"
            );
            if i > 0 {
                samples.push(elapsed);
            }
        }
        samples.sort_unstable();
        eprintln!("JSON_BENCH {n} {name} {} us", samples[3]);
    };
    for n in [1024, 2048, 4096] {
        let a = (0..n)
            .map(|i| format!(r#""k{i:05}":{i}"#))
            .collect::<Vec<_>>()
            .join(",");
        let b = a.replace('k', "v");
        let del = (0..n)
            .step_by(2)
            .map(|i| format!(r#""k{i:05}":null"#))
            .collect::<Vec<_>>()
            .join(",");
        e.execute(&format!(
            "INSERT INTO bench VALUES ({n},'{{{a}}}','{{{b}}}','{{{del}}}')"
        ))
        .unwrap();
        for (name, expr, expected) in [
            ("patch", "JSON_LENGTH(JSON_MERGE_PATCH(a,b))", 2 * n),
            ("preserve", "JSON_LENGTH(JSON_MERGE_PRESERVE(a,b))", 2 * n),
            ("empty", "JSON_LENGTH(JSON_MERGE_PATCH('{}',a))", n),
            ("conflict", "JSON_LENGTH(JSON_MERGE_PRESERVE(a,a))", n),
            ("delete", "JSON_LENGTH(JSON_MERGE_PATCH(a,c))", n / 2),
        ] {
            time(n, name, expr, expected);
        }
    }
    for n in [8192, 32768] {
        let items = vec![r#"{"x":1}"#; n].join(",");
        e.execute(&format!("INSERT INTO bench(id,a) VALUES ({n},'[{items}]')"))
            .unwrap();
        for (name, expr, expected) in [
            ("first", "JSON_CONTAINS_PATH(a,'one','$[0].x')", 1),
            ("hit", "JSON_CONTAINS_PATH(a,'one','$[*].x')", 1),
            ("miss", "JSON_CONTAINS_PATH(a,'one','$[*].y')", 0),
            ("count", "JSON_LENGTH(a,'$[*].x')", n),
        ] {
            time(n, name, expr, expected);
        }
    }
}

mod compatibility;
mod modification;
mod reads;
