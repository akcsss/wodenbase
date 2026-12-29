//! Exercise the SQL evaluation boundary in addition to binary layout tests.
use super::*;

#[test]
fn json_edits_resolve_each_path_after_previous_changes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, expected) in [
        (
            r#"JSON_SET('{}','$.x',JSON_OBJECT('v',1),'$.x.v',2,'$.x.b',TRUE)"#,
            r#"{"x": {"b": true, "v": 2}}"#,
        ),
        (
            r#"JSON_SET('{"x":1}','$.x[4]',2,'$.x[last-1]',42,'$.x[2]',NULL)"#,
            r#"{"x": [42, 2, null]}"#,
        ),
        (
            r#"JSON_SET('[1,2]','$',JSON_ARRAY(3,4),'$[1]',9)"#,
            "[3, 9]",
        ),
        (
            r#"JSON_INSERT('{"a":1}','$.a',2,'$.b',NULL,'$.a[last-1]',3)"#,
            r#"{"a": [3, 1], "b": null}"#,
        ),
        (
            r#"JSON_REPLACE('{"a":[1,2]}','$.z',7,'$.a[0]',JSON_OBJECT('x',TRUE),'$.a[0].x',FALSE)"#,
            r#"{"a": [{"x": false}, 2]}"#,
        ),
        (
            r#"JSON_REMOVE('{"a":[1,2,3,4],"b":5}','$.a[0]','$.a[0]','$.a[last]','$.b[0]')"#,
            r#"{"a": [3]}"#,
        ),
        (
            r#"JSON_ARRAY_APPEND('{"a":1}','$.a',2,'$.a',3,'$.a[last]',4)"#,
            r#"{"a": [1, 2, [3, 4]]}"#,
        ),
        (
            r#"JSON_ARRAY_INSERT('[1,2]','$[0]',7,'$[last]',8,'$[99]',9)"#,
            "[7, 1, 8, 2, 9]",
        ),
        (
            r#"JSON_SET('{"a.b":[],"x":"keep"}','$."a.b"[last]',1,'$."a.b"[last-2]',2)"#,
            r#"{"x": "keep", "a.b": [2, 1]}"#,
        ),
        (
            r#"JSON_ARRAY_INSERT('{"a":[1]}','$[0].a[0]',7)"#,
            r#"{"a": [1]}"#,
        ),
    ] {
        assert_eq!(column(&e, &format!("SELECT {expr}")), [expected], "{expr}");
    }
    for (expr, code) in [
        ("JSON_SET('bad','invalid',1)", 3141),
        ("JSON_REPLACE('{}','$.missing',2,'invalid',3)", 3143),
        ("JSON_INSERT('{}','$.x',1,'$[*]',2)", 3149),
        ("JSON_REMOVE('[1]','$[0]','$')", 3153),
        ("JSON_ARRAY_INSERT('[]','$.x',1)", 3165),
    ] {
        assert_eq!(
            e.execute(&format!("SELECT {expr}")).unwrap_err().code(),
            code,
            "{expr}"
        );
    }
    assert_eq!(
        query_rows(
            &e,
            "SELECT JSON_SET('{}','$.a',1,NULL,2), JSON_REMOVE('{}',NULL,'bad')"
        )[0],
        [Value::Null, Value::Null]
    );
}

#[test]
fn json_mutations_preserve_native_siblings_and_row_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE edits(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute("INSERT INTO edits VALUES(1,JSON_OBJECT('d',CAST('2026-01-02' AS DATE),'a',JSON_ARRAY(CAST(1.230 AS DECIMAL(6,3)),TRUE),'x',1))").unwrap();
    let before = column(&e, "SELECT j FROM edits");
    let sql = "SELECT JSON_EXTRACT(JSON_SET(j,'$.x',3),'$.x'), j->'$.x',
             JSON_EXTRACT(JSON_REPLACE(j,'$.x',4),'$.x') FROM edits";
    let rows = query_rows(&e, sql);
    assert_eq!(
        rows[0]
            .iter()
            .map(Value::to_display_string)
            .collect::<Vec<_>>(),
        ["3", "1", "4"]
    );
    assert_eq!(column(&e, "SELECT j FROM edits"), before);
    e.execute("UPDATE edits SET j=JSON_SET(j,'$.x',JSON_OBJECT('n',42),'$.x.n',77)")
        .unwrap();
    let row=query_rows(&e,"SELECT JSON_TYPE(j->'$.d'), JSON_TYPE(j->'$.a[0]'), JSON_TYPE(j->'$.a[1]'), j->'$.x.n' FROM edits");
    assert_eq!(
        row[0]
            .iter()
            .map(Value::to_display_string)
            .collect::<Vec<_>>(),
        ["DATE", "DECIMAL", "BOOLEAN", "77"]
    );
    assert!(e
        .execute("UPDATE edits SET j=JSON_SET(j,'$.x.n',1,'bad',2)")
        .is_err());
    assert_eq!(column(&e, "SELECT j->'$.x.n' FROM edits"), ["77"]);
}

#[test]
fn json_extract_mixed_paths_preserve_argument_order_duplicates_and_missing_values() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let doc = r#"{"a":{"x":1,"X":null,"aa":3},"b":[10,20,30]}"#;
    let sql=format!("SELECT JSON_EXTRACT('{doc}','$.a.aa','$.b[last]','$.a.X','$.b[*]','$.missing','$.a.x','$.b[2]','$.a.aa','$.b[last-1]')");
    assert_eq!(
        column(&e, &sql),
        ["[3, 30, null, 10, 20, 30, 1, 30, 3, 20]"]
    );
    assert_eq!(
        column(&e, &format!("SELECT JSON_EXTRACT('{doc}','$.z','$.a.x')")),
        ["[1]"]
    );
    assert_eq!(
        query_rows(
            &e,
            "SELECT JSON_EXTRACT('{}','$.a','$.b'),JSON_EXTRACT('{}','$.a',NULL)"
        )[0],
        [Value::Null, Value::Null]
    );
    assert_eq!(
        e.execute("SELECT JSON_EXTRACT('{}','$.a','bad')")
            .unwrap_err()
            .code(),
        3143
    );
}

#[test]
fn json_update_rejects_excess_depth_only_on_the_final_document() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let nested = format!("{}1{}", "[".repeat(100), "]".repeat(100));
    let expr = format!("JSON_SET('{{}}','$.x',CAST('{nested}' AS JSON)");
    assert_eq!(
        e.execute(&format!("SELECT {expr})")).unwrap_err().code(),
        3157
    );
    assert_eq!(
        column(&e, &format!("SELECT {expr},'$.x',2)")),
        [r#"{"x": 2}"#]
    );
}
