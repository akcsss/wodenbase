//! JSON examples cross-checked with MySQL 8.0.46.
use super::*;

#[test]
fn json_table_exists_uses_declared_fields_for_null_and_missing() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let sql = r#"SELECT * FROM JSON_TABLE('[{"x":null},{}]', '$[*]' COLUMNS(
        i INT EXISTS PATH '$.x', u BIGINT UNSIGNED EXISTS PATH '$.x',
        y YEAR EXISTS PATH '$.x', d DECIMAL(6,2) EXISTS PATH '$.x',
        t TIME EXISTS PATH '$.x', c VARCHAR(5) EXISTS PATH '$.x',
        b BINARY(2) EXISTS PATH '$.x')) jt"#;
    let QueryResponse::ResultSet(rs) = e.execute(sql).unwrap() else {
        panic!("expected rows")
    };
    assert_eq!(rs.columns[0].column_type, ColumnType::Long);
    assert_eq!(rs.columns[2].column_type, ColumnType::Year);
    assert_eq!(
        rs.columns[3].column_type,
        ColumnType::Decimal {
            precision: 6,
            scale: 2
        }
    );
    assert_eq!(rs.columns[4].column_type, ColumnType::Time);
    assert_eq!(rs.rows.len(), 2);
    for (row, bit) in rs.rows.iter().zip([1, 0]) {
        assert_eq!(row[0], Value::Int(bit));
        assert_eq!(row[1], Value::UInt(bit as u64));
        assert_eq!(row[2], Value::Year(if bit == 1 { 101 } else { 0 }));
        assert_eq!(row[3].to_display_string(), format!("{bit}.00"));
        assert_eq!(row[4].to_display_string(), format!("00:00:0{bit}"));
        assert_eq!(row[5].to_display_string(), bit.to_string());
        assert_eq!(row[6], Value::Bytes(vec![b'0' + bit as u8, 0]));
    }
    let sql = r#"SELECT * FROM JSON_TABLE('[{"x":1},{}]','$[*]' COLUMNS(
        d DECIMAL(2,2) EXISTS PATH '$.x', s SET("f","t") EXISTS PATH '$.x')) jt"#;
    let rows = query_rows(&e, sql);
    assert_eq!(rows[0][0].to_display_string(), "0.99");
    assert_eq!(rows[1][0].to_display_string(), "0.00");
    assert_eq!(rows[0][1].to_display_string(), "f");
    assert_eq!(rows[1][1].to_display_string(), "");
    for doc in [r#"[{"x":1}]"#, "[{}]"] {
        let sql = format!(
            "SELECT * FROM JSON_TABLE('{doc}','$[*]' COLUMNS(j JSON EXISTS PATH '$.x')) jt"
        );
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3140);
    }
    // No assignment occurs if the row path has no matches.
    assert!(query_rows(
        &e,
        "SELECT * FROM JSON_TABLE('[]','$[*]' COLUMNS(j JSON EXISTS PATH '$.x')) jt"
    )
    .is_empty());
}

#[test]
fn json_table_default_errors_are_distinct_from_row_errors() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (ty, default, code) in [
        ("INT", "[]", 1067),
        ("VARCHAR(4)", "{}", 1067),
        ("INT", r#""abc""#, 3156),
        ("INT", "99999999999", 3669),
        ("INT", "bad", 3141),
    ] {
        for (path, action) in [("$.missing", "EMPTY"), ("$", "ERROR")] {
            let sql = format!("SELECT * FROM JSON_TABLE('[{{}}]', '$[*]' COLUMNS(v {ty} PATH '{path}' DEFAULT '{default}' ON {action})) jt");
            assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
        }
    }
    let sql = "SELECT v FROM JSON_TABLE('[{}]','$[*]'
        COLUMNS(v JSON PATH '$.x' DEFAULT '[]' ON EMPTY)) jt";
    assert_eq!(column(&e, sql), ["[]"]);
    assert!(query_rows(
        &e,
        "SELECT v FROM JSON_TABLE('[]','$[*]' COLUMNS(v INT PATH '$.x' DEFAULT 'bad' ON EMPTY)) jt"
    )
    .is_empty());
}

#[test]
fn json_schema_exact_numbers_only_interpret_schema_keywords() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let value = r#"{"multipleOf":2,"n":18446744073709551616}"#;
    let schema = format!(r#"{{"enum":[{value}]}}"#);
    assert_eq!(
        column(
            &e,
            &format!("SELECT JSON_SCHEMA_VALIDATION_REPORT('{schema}','{value}')")
        ),
        [r#"{"valid": true}"#]
    );
    let nested = format!(r#"{{"properties":{{"v":{schema}}}}}"#);
    for (doc, result) in [
        (value.to_string(), "1"),
        (value.replace("51616", "51617"), "0"),
    ] {
        let sql = format!(r#"SELECT JSON_SCHEMA_VALID('{nested}','{{"v":{doc}}}')"#);
        assert_eq!(column(&e, &sql), [result]);
    }
    assert_eq!(
        column(
            &e,
            r#"SELECT JSON_SCHEMA_VALID('{"default":{"multipleOf":2}}','18446744073709551616')"#
        ),
        ["1"]
    );
    for schema in [
        r#"{"multipleOf":2}"#,
        r#"{"items":[{"multipleOf":2}]}"#,
        r#"{"properties":{"v":{"oneOf":[{"multipleOf":2}]}}}"#,
        r#"{"dependencies":{"v":{"multipleOf":2}}}"#,
    ] {
        let sql = format!("SELECT JSON_SCHEMA_VALID('{schema}','18446744073709551616')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 1235, "{sql}");
    }
}

#[test]
fn json_search_deduplicates_rendered_paths_in_scope_order() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (mode, scopes, expected) in [
        ("one", "'$[last]','$'", r#""$[last].a""#),
        ("all", "'$[last]','$[1]'", r#"["$[last].a", "$[1].a"]"#),
        ("all", "'$[last - 0]','$[last].a'", r#""$[last].a""#),
        (
            "all",
            "'$[last-1]','$[*]'",
            r#"["$[last-1].a", "$[0].a", "$[1].a"]"#,
        ),
        (
            "all",
            "'$','$[last]'",
            r#"["$[0].a", "$[1].a", "$[last].a"]"#,
        ),
        (
            "all",
            "'$[last].a','$[last]','$[1].a','$'",
            r#"["$[last].a", "$[1].a", "$[0].a"]"#,
        ),
        ("all", "'$[last-1 to last]'", r#"["$[0].a", "$[1].a"]"#),
    ] {
        let sql = format!(
            r#"SELECT JSON_SEARCH('[{{"a":"x"}},{{"a":"x"}}]','{mode}','x',NULL,{scopes})"#
        );
        assert_eq!(column(&e, &sql), [expected], "{sql}");
    }
    assert_eq!(
        column(
            &e,
            r#"SELECT JSON_LENGTH(JSON_SEARCH('["a","b"]','all','b',NULL,'$[last]','$[1]'))"#
        ),
        ["2"]
    );
    assert_eq!(
        e.execute(r#"SELECT JSON_SEARCH('["x"]','one','x',NULL,'$[last]','bad')"#)
            .unwrap_err()
            .code(),
        3143
    );
}

#[test]
fn json_path_escapes_and_search_keys_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for path in [r#"$.\\u006b"#, r#"$."\\u006b""#] {
        assert_eq!(
            column(&e, &format!(r#"SELECT JSON_EXTRACT('{{"k":1}}','{path}')"#)),
            ["1"]
        );
    }
    for path in [
        r#"$.\\u00xz"#,
        r#"$.\\ud800"#,
        r#"$.a\\u002eb"#,
        r#"$.\\u0031"#,
    ] {
        assert_eq!(
            e.execute(&format!("SELECT JSON_EXTRACT('{{}}','{path}')"))
                .unwrap_err()
                .code(),
            3143,
            "{path}"
        );
    }
    for (key, expected) in [
        ("café", "$.café"),
        ("ÿ", r#"$."ÿ""#),
        ("文", "$.文"),
        ("a·b", "$.a·b"),
        ("á", "$.á"),
        ("键", r#"$."键""#),
        ("😀", r#"$."😀""#),
    ] {
        let sql = format!(r#"SELECT JSON_UNQUOTE(JSON_SEARCH('{{"{key}":"x"}}','one','x'))"#);
        assert_eq!(column(&e, &sql), [expected]);
        let sql = format!(r#"SELECT JSON_EXTRACT('{{"{key}":7}}','{expected}')"#);
        assert_eq!(column(&e, &sql), ["7"]);
    }
    assert_eq!(
        column(&e, r#"SELECT JSON_EXTRACT('{"合法":1}','$.合法')"#),
        ["1"]
    );
}

#[test]
fn json_value_character_attributes_and_conversion_errors() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (attr, collation, width) in [
        ("", "utf8mb4_0900_bin", 40),
        ("BINARY", "utf8mb4_bin", 40),
        ("CHARACTER SET utf8mb4", "utf8mb4_0900_ai_ci", 40),
        ("CHARACTER SET latin1", "latin1_swedish_ci", 10),
        ("CHARSET latin1 BINARY", "latin1_bin", 10),
        ("BINARY CHARACTER SET latin1", "latin1_bin", 10),
        ("CHARACTER SET binary", "binary", 10),
    ] {
        let inner = format!(r#"JSON_VALUE('"x"','$' RETURNING CHAR(10) {attr})"#);
        assert_eq!(
            column(&e, &format!("SELECT COLLATION({inner})")),
            [collation],
            "{inner}"
        );
        let QueryResponse::ResultSet(rs) = e
            .execute(&format!("SELECT {inner} AS v WHERE FALSE"))
            .unwrap()
        else {
            panic!("expected rows")
        };
        let source = &rs.columns[0].source;
        assert_eq!(source.length, Some(width), "{inner}");
        assert_eq!(
            source.collation_id,
            Some(crate::charset::resolve_collation(collation).unwrap().id),
            "{inner}"
        );
    }
    for (expr, expected) in [
        (
            r#"HEX(JSON_VALUE('"é"','$' RETURNING CHAR(1) CHARACTER SET latin1))"#,
            "E9",
        ),
        (
            r#"HEX(JSON_VALUE('"é"','$' RETURNING CHAR(1) BINARY))"#,
            "C3A9",
        ),
        (
            r#"JSON_VALUE('"é"','$' RETURNING CHAR(1) CHARACTER SET binary) IS NULL"#,
            "1",
        ),
        (
            r#"JSON_VALUE('"é"','$' RETURNING CHAR(3) CHARACTER SET ascii DEFAULT 'bad' ON ERROR)"#,
            "bad",
        ),
        (
            r#"JSON_VALUE('"abc"','$' RETURNING CHAR(3) CHARACTER SET utf8mb4)='ABC'"#,
            "1",
        ),
        (
            r#"JSON_VALUE('"abc"','$' RETURNING CHAR(3) BINARY)='ABC'"#,
            "0",
        ),
    ] {
        assert_eq!(column(&e, &format!("SELECT {expr}")), [expected], "{expr}");
    }
    for (clause, code) in [
        ("CHAR(3) CHARACTER SET ascii ERROR ON ERROR", 1690),
        ("CHAR(3) CHARACTER SET ascii DEFAULT '中' ON EMPTY", 1690),
        ("CHAR(3) CHARACTER SET no_such_charset", 1115),
        ("CHAR(3) COLLATE utf8mb4_bin", 1064),
        ("CHAR(3) BINARY BINARY", 1064),
        ("SIGNED BINARY", 1064),
    ] {
        let sql = format!(r#"SELECT JSON_VALUE('"é"','$' RETURNING {clause})"#);
        assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
    }
}

#[test]
fn json_table_exists_temporal_conversions_and_warnings() {
    use super::super::support::{execute_materialized, result_rows};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    execute_materialized(
        &e,
        &mut session,
        "SET sql_mode='STRICT_TRANS_TABLES,NO_ZERO_DATE'",
    )
    .unwrap();
    let mut rows = |sql: &str| result_rows(execute_materialized(&e, &mut session, sql).unwrap());
    let result = rows(
        r#"SELECT * FROM JSON_TABLE('[{"x":1},{}]','$[*]' COLUMNS(
        d DATE EXISTS PATH '$.x', dt DATETIME EXISTS PATH '$.x')) jt"#,
    );
    for row in result {
        assert_eq!(row[0].to_display_string(), "0000-00-00");
        assert_eq!(row[1].to_display_string(), "0000-00-00 00:00:00");
    }
    let warnings = rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 4);
    assert!(warnings.iter().all(|w| w[1].to_display_string() == "1292"));
}

#[test]
fn json_value_binary_attribute_warns_once_per_statement() {
    use super::super::support::{execute_materialized, result_rows};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE input_rows (id INT PRIMARY KEY, j JSON)")
        .unwrap();
    e.execute("INSERT INTO input_rows VALUES(1,'1'),(2,'2')")
        .unwrap();
    let mut session = SessionContext::default();
    let mut rows = |sql: &str| result_rows(execute_materialized(&e, &mut session, sql).unwrap());
    rows("SELECT JSON_VALUE(j,'$' RETURNING CHAR(10) BINARY) FROM input_rows");
    let warnings = rows("SHOW WARNINGS");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0][1].to_display_string(), "1287");
    rows("SELECT JSON_VALUE(j,'$' RETURNING CHAR(10) CHARACTER SET binary) FROM input_rows");
    assert!(rows("SHOW WARNINGS").is_empty());
}

#[test]
fn json_search_prepared_relative_scopes_rebind_across_documents() {
    use super::super::support::{execute_materialized, result_rows};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut run = |sql: &str| execute_materialized(&e, &mut session, sql).unwrap();
    run("PREPARE js FROM 'SELECT JSON_SEARCH(?, ''all'', ''x'', NULL, ?, ?)'");
    for (doc, other, expected) in [
        (r#"["x"]"#, "$[0]", r#"["$[last]", "$[0]"]"#),
        (r#"["y","x"]"#, "$[0]", r#""$[last]""#),
        (r#"["x","x"]"#, "$[last-0]", r#""$[last]""#),
    ] {
        run(&format!("SET @j='{doc}', @a='$[last]', @b='{other}'"));
        let rows = result_rows(run("EXECUTE js USING @j,@a,@b"));
        assert_eq!(rows[0][0].to_display_string(), expected);
    }
}
