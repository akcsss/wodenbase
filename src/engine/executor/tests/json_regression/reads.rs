//! Native reads, wide numeric text and multi-valued index conversion.
use super::*;

#[test]
fn json_keys_order_paths_and_empty_objects_in_both_modes() {
    use crate::engine::executor::vec::config::{enter_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON,p VARCHAR(30))")
        .unwrap();
    e.execute(
        r#"INSERT INTO docs VALUES
        (1,'{"o":{"aa":1,"中":null,"A":1,"a":2,"":false,"x.y":6}}','$.o'),
        (2,'{"o":{}}','$.o'),(3,'{"o":null}','$.o'),(4,'{}','$.missing'),
        (5,NULL,'$'),(6,'[{"k":1}]','$[last]')"#,
    )
    .unwrap();
    for mode in [VecMode::Off, VecMode::On] {
        let _mode = enter_mode(mode);
        let rows = query_rows(
            &e,
            "SELECT JSON_KEYS(j,'$.o'),JSON_KEYS(j,p),JSON_STORAGE_FREE(j) FROM docs ORDER BY id",
        );
        assert_eq!(
            rows[0][0].to_display_string(),
            r#"["", "A", "a", "aa", "x.y", "中"]"#
        );
        for row in &rows[..5] {
            assert_eq!(row[0], row[1]);
        }
        assert_eq!(rows[1][0].to_display_string(), "[]");
        for row in &rows[2..5] {
            assert_eq!(row[0], Value::Null);
        }
        assert_eq!(rows[5][1].to_display_string(), r#"["k"]"#);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row[2], if i == 4 { Value::Null } else { Value::Int(0) });
        }
        assert_eq!(
            query_rows(
                &e,
                "SELECT JSON_KEYS('{}','$[0]'),JSON_KEYS('{}',NULL),JSON_KEYS('1')"
            )[0],
            [Value::Null, Value::Null, Value::Null]
        );
    }
}

#[test]
fn json_keys_and_storage_free_keep_invalid_argument_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, code) in [
        ("JSON_KEYS('bad','bad')", 3141),
        ("JSON_KEYS('bad',NULL)", 3141),
        ("JSON_KEYS('{}','$.*')", 3149),
        ("JSON_KEYS('{}','bad')", 3143),
        ("JSON_KEYS(_binary '{}')", 3144),
        ("JSON_STORAGE_FREE(7)", 3146),
        ("JSON_STORAGE_FREE(_binary '[]')", 3144),
        ("JSON_STORAGE_FREE('true false')", 3141),
        ("JSON_STORAGE_FREE('[1e400]')", 3141),
        (r#"JSON_STORAGE_FREE('{"k":"\\ud800"}')"#, 3141),
    ] {
        let sql = format!("SELECT {expr}");
        assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
    }
    let deep = format!("{}0{}", "[".repeat(101), "]".repeat(101));
    assert_eq!(
        e.execute(&format!("SELECT JSON_STORAGE_FREE('{deep}')"))
            .unwrap_err()
            .code(),
        3157
    );
    assert_eq!(
        column(
            &e,
            &format!(r#"SELECT JSON_STORAGE_FREE('{{"x":{deep},"x":0}}')"#)
        ),
        ["0"]
    );
}

#[test]
fn json_wide_integer_column_preserves_canonical_document_and_cast_policy() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE nums(j JSON)").unwrap();
    let doc =
        r#"{"wide":18446744073709551616,"a":[-0,-0.0,1e-0,-9223372036854775809],"a2":1,"a2":2}"#;
    e.execute(&format!("INSERT INTO nums VALUES ('{doc}')"))
        .unwrap();
    let rows = query_rows(
        &e,
        "SELECT j, JSON_TYPE(j->'$.wide'), JSON_TYPE(j->'$.a[0]'),JSON_TYPE(j->'$.a[1]') FROM nums",
    );
    assert_eq!(
        rows[0][0].to_display_string(),
        r#"{"a": [0, -0.0, 1.0, -9223372036854775809], "a2": 2, "wide": 18446744073709551616}"#
    );
    assert_eq!(
        rows[0][1..]
            .iter()
            .map(Value::to_display_string)
            .collect::<Vec<_>>(),
        ["DECIMAL", "INTEGER", "DOUBLE"]
    );
    let expected = if crate::engine::expr::mysql80_expression_compat() {
        "DOUBLE"
    } else {
        "DECIMAL"
    };
    assert_eq!(
        column(&e, "SELECT JSON_TYPE(CAST('18446744073709551616' AS JSON))"),
        [expected]
    );
    assert_eq!(
        e.execute("INSERT INTO nums VALUES ('[18446744073709551616,]')")
            .unwrap_err()
            .code(),
        3140
    );
}

#[test]
fn json_mvi_shape_precedes_cast_and_failed_updates_preserve_keys() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE mv(id INT PRIMARY KEY,j JSON,UNIQUE KEY mx ((CAST(j AS UNSIGNED ARRAY))))",
    )
    .unwrap();
    e.execute("INSERT INTO mv VALUES (1,'[1,1,2]'),(2,'[]'),(3,NULL),(4,'[18446744073709551615]')")
        .unwrap();
    for (doc, code) in [
        ("[-1,{},null]", 3903),
        ("[-1,[]]", 3908),
        (r#"["x",{}]"#, 3908),
        ("[-1]", 3904),
        ("[18446744073709551616]", 3904),
        ("[null]", 3903),
        ("[18446744073709551615]", 1062),
    ] {
        let sql = format!("UPDATE mv SET j='{doc}' WHERE id=1");
        assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
        assert_eq!(column(&e, "SELECT j FROM mv WHERE id=1"), ["[1, 1, 2]"]);
    }
    e.execute("UPDATE mv SET j='[2,3,3]' WHERE id=1").unwrap();
    e.execute("UPDATE mv SET j='[1]' WHERE id=2").unwrap();
    for (n, want) in [(1, "2"), (2, "1"), (3, "1")] {
        for hint in ["FORCE", "IGNORE"] {
            let sql = format!("SELECT id FROM mv {hint} INDEX(mx) WHERE {n} MEMBER OF(j)");
            assert_eq!(column(&e, &sql), [want], "{sql}");
        }
    }
    e.execute("DELETE FROM mv WHERE id=1").unwrap();
    e.execute("INSERT INTO mv VALUES(5,'[2,3]')").unwrap();
    assert_eq!(
        column(&e, "SELECT id FROM mv FORCE INDEX(mx) WHERE 3 MEMBER OF(j)"),
        ["5"]
    );
}

#[test]
fn json_mvi_decimal_rounding_and_signed_limits_match_probe_keys() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE dec_vals(id INT PRIMARY KEY,j JSON,
        UNIQUE INDEX mx ((CAST(j AS DECIMAL(5,2) ARRAY))))",
    )
    .unwrap();
    e.execute(r#"INSERT INTO dec_vals VALUES(1,'[1.234,"-2.345"]')"#)
        .unwrap();
    for (doc, code) in [("[1.23]", 1062), ("[-2.35]", 1062), ("[999.995]", 3903)] {
        let sql = format!("INSERT INTO dec_vals VALUES(2,'{doc}')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), code, "{sql}");
    }
    e.execute(
        "CREATE TABLE signed_vals(id INT PRIMARY KEY,j JSON,
        KEY m ((CAST(j AS SIGNED ARRAY))))",
    )
    .unwrap();
    e.execute(
        "INSERT INTO signed_vals VALUES(1,'[-9223372036854775808,9223372036854775807,true]')",
    )
    .unwrap();
    for n in ["9223372036854775808", "-9223372036854775809"] {
        let sql = format!("INSERT INTO signed_vals VALUES(2,'[{n}]')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3904);
    }
    for n in [i64::MIN, i64::MAX] {
        for hint in ["FORCE", "IGNORE"] {
            let sql = format!(
                "SELECT id FROM signed_vals {hint} INDEX(m) WHERE JSON_OVERLAPS(j,'[{n}]')"
            );
            assert_eq!(column(&e, &sql), ["1"], "{sql}");
        }
    }
}

#[test]
fn json_storage_free_validates_binary_before_returning_zero() {
    use crate::engine::{expr::json_storage_free_value, json};
    let mut bytes = json::parse_text(r#"{"a":[true]}"#, 1, "test").unwrap();
    *bytes.last_mut().unwrap() = 255;
    assert!(json_storage_free_value(&Value::Json(bytes)).is_err());
    assert_eq!(json_storage_free_value(&Value::Null).unwrap(), Value::Null);
    let node = json::parse_text("null", 1, "test").unwrap();
    assert_eq!(
        json_storage_free_value(&Value::Json(node)).unwrap(),
        Value::Int(0)
    );
}
