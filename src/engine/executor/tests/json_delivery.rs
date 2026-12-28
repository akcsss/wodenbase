use super::*;
fn rows(e: &StorageQueryEngine, q: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(r) = e.execute(q).unwrap() else {
        panic!("{q}")
    };
    r.rows
        .iter()
        .map(|r| r.iter().map(Value::to_display_string).collect())
        .collect()
}
#[test]
fn json_mvi_probe_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (ty, vals, pred, ids) in [
        (
            "char(10)",
            r#"(1,'[1]'),(2,'[1.0]'),(3,'["1"]'),(4,'[true]')"#,
            "1 member of(j)",
            vec![vec!["1"], vec!["2"]],
        ),
        (
            "char(10)",
            "(1,'[1]'),(2,'[true]')",
            "true member of(j)",
            vec![vec!["2"]],
        ),
        (
            "decimal(32,0)",
            "(1,'[18446744073709551616]'),(2,'[18446744073709551617]')",
            "json_overlaps(j,'[18446744073709551617]')",
            vec![vec!["2"]],
        ),
    ] {
        e.execute(&format!(
            "create table t(id int primary key,j json,index mx((cast(j as {ty} array))))"
        ))
        .unwrap();
        e.execute(&format!("insert into t values {vals}")).unwrap();
        for hint in ["ignore index(mx)", "force index(mx)", ""] {
            assert_eq!(
                rows(
                    &e,
                    &format!("select id from t {hint} where {pred} order by id")
                ),
                ids,
                "{pred} {hint}"
            );
        }
        e.execute("drop table t").unwrap();
    }
}
#[test]
fn json_invalid_probe() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(id int primary key,j json,index mx((cast(j as unsigned array))))")
        .unwrap();
    e.execute("insert into t values(1,'[1]'),(2,'[2]')")
        .unwrap();
    for f in ["json_contains", "json_overlaps"] {
        assert_eq!(
            e.execute(&format!(
                "select id from t force index(mx) where {f}(j,999)"
            ))
            .unwrap_err()
            .code(),
            3146
        );
    }
}
#[test]
fn json_boolean_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table g(id int primary key,j json)")
        .unwrap();
    e.execute("insert into g values(1,'1'),(2,'2'),(3,'3')")
        .unwrap();
    for hint in ["", "ignore index(primary)"] {
        assert_eq!(rows(&e,&format!("select json_array(id>2,1),json_type(cast(id>2 as json)) from g {hint} where id=3")),vec![vec!["[true, 1]","BOOLEAN"]]);
    }
    assert_eq!(
        rows(
            &e,
            "select id from g where json_contains(json_array(id>2),'true')"
        ),
        vec![vec!["3"]]
    );
    e.execute("update g set j=json_array(id>2) where id=3")
        .unwrap();
    assert_eq!(rows(&e, "select j from g where id=3"), vec![vec!["[true]"]]);
    assert_eq!(
        rows(&e, "select json_objectagg(id,id>2) from g"),
        vec![vec![r#"{"1": false, "2": false, "3": true}"#]]
    );
    assert_eq!(
        rows(
            &e,
            "select json_array(1 member of(json_array(1)),json_schema_valid('{}','1'))"
        ),
        vec![vec!["[true, true]"]]
    );
}
#[test]
fn json_key_limits() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(j json)").unwrap();
    e.execute("insert into t values(json_object(repeat('x',65535),1))")
        .unwrap();
    assert_eq!(
        e.execute("insert into t values(json_array(json_object(repeat('文',21846),1)))")
            .unwrap_err()
            .code(),
        3151
    );
    assert_eq!(rows(&e, "select count(*) from t"), vec![vec!["1"]]);
}
#[test]
fn json_table_contract() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        rows(
            &e,
            "select v is null from json_table('null','$' columns(v json path '$')) t"
        ),
        vec![vec!["1"]]
    );
    assert_eq!(
        rows(
            &e,
            r#"select v from json_table('["1.2",1.2,"1e0","1"]','$[*]' columns(v int path '$' default '-1' on error)) t"#
        ),
        vec![vec!["-1"], vec!["1"], vec!["-1"], vec!["1"]]
    );
    for (q, code) in [
        (
            "select * from json_table('[]','$[*]' columns(v int path 'bad')) t",
            3143,
        ),
        (
            "select * from json_table(null,'bad' columns(v int path '$')) t",
            3143,
        ),
        (
            "select * from json_table('1','$' columns(v int path '$'))",
            3667,
        ),
    ] {
        assert_eq!(e.execute(q).unwrap_err().code(), code, "{q}");
    }
}

#[test]
fn json_mvi_disjunction_and_required_element() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("create table t(id int primary key,j json,index mx((cast(j as unsigned array))))")
        .unwrap();
    e.execute("insert into t values(1,'[1,1,2]'),(2,'[2]'),(3,'[1]'),(4,'[]'),(5,null)")
        .unwrap();
    for (pred, expected) in [
        (
            "1 member of(j) or 2 member of(j)",
            vec![vec!["1"], vec!["2"], vec!["3"]],
        ),
        ("1 member of(j) and 2 member of(j)", vec![vec!["1"]]),
        ("json_contains(j,'[1,2]')", vec![vec!["1"]]),
    ] {
        let q = format!("select id from t force index(mx) where {pred}");
        let plan = rows(&e, &format!("explain {q}"));
        assert_eq!(plan[0][6], "mx", "{pred}: {plan:?}");
        assert!(plan[0][5].contains("mx"), "{plan:?}");
        assert_eq!(rows(&e, &format!("{q} order by id")), expected);
        assert_eq!(
            rows(&e, &format!("{} order by id", q.replace("force", "ignore"))),
            expected
        );
    }
    assert_eq!(
        rows(
            &e,
            "select id from t force index(mx) where 1 member of(j) or id=4 order by id"
        ),
        vec![vec!["1"], vec!["3"], vec!["4"]]
    );
}

#[test]
fn json_wide_schema_comparisons_and_cache() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (n, eq, ge) in [
        (16, "1", "1"),
        (17, "0", "1"),
        (15, "0", "0"),
        (16, "1", "1"),
    ] {
        let q = format!(
            r#"select json_schema_valid('{{"enum":[18446744073709551616]}}',cast('184467440737095516{n}' as json)),json_schema_valid('{{"minimum":18446744073709551616}}','184467440737095516{n}')"#
        );
        assert_eq!(rows(&e, &q), vec![vec![eq, ge]]);
    }
    assert_eq!(
        rows(
            &e,
            r#"select json_schema_valid('{"uniqueItems":true}','[18446744073709551616,18446744073709551617]'),json_schema_valid('{"uniqueItems":true}','[18446744073709551616,18446744073709551616]')"#
        ),
        vec![vec!["1", "0"]]
    );
    let report = rows(
        &e,
        r#"select json_schema_validation_report('{"properties":{"a b/中":{"type":"number"}}}','{"a b/中":true}')"#,
    );
    assert!(report[0][0].contains("#/a%20b~1%E4%B8%AD"), "{report:?}");
}
#[test]
fn json_value_definition_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (target, code) in [
        ("decimal(66,3)", 1426),
        ("decimal(2,3)", 1427),
        ("datetime(7)", 1426),
        ("signed(2)", 1064),
        ("char(2,1)", 1064),
    ] {
        assert_eq!(
            e.execute(&format!(
                "select json_value('1','$' returning {target} null on error)"
            ))
            .unwrap_err()
            .code(),
            code,
            "{target}"
        );
    }
    for path in [
        "$[LAST]",
        "$[0to1]",
        "$[1 TO 2]",
        "$[4294967296]",
        "$****.x",
    ] {
        assert_eq!(
            e.execute(&format!("select json_extract('[]','{path}')"))
                .unwrap_err()
                .code(),
            3143
        );
    }
    assert_eq!(
        rows(&e, "select json_extract('[1,2,3]','$[0 to last-1]')"),
        vec![vec!["[1, 2]"]]
    );
    assert_eq!(
        e.execute(
            "prepare p from 'select * from json_table(null, ''$'' columns(x int path ''bad'')) t'"
        )
        .unwrap_err()
        .code(),
        3143
    );
    for suffix in ["", " over()"] {
        assert_eq!(
            e.execute(&format!("select json_objectagg(_binary'a',1){suffix}"))
                .unwrap_err()
                .code(),
            3144
        );
    }
}

#[test]
fn json_large_array_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let a = (0..64).map(|v| v.to_string()).collect::<Vec<_>>().join(",");
    let b = (0..64)
        .rev()
        .map(|v| format!("{v}.0"))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(rows(&e,&format!("select json_contains('[{a}]','[{b}]'),json_contains('[{a}]','[{b},true]'),json_overlaps('[{a}]','[{},true]'),json_contains('[[{a}],{a}]','[[1],{b}]'),json_object('a',1,'b',2,'a',3)", "false,".repeat(40).trim_end_matches(','))),vec![vec!["1","0","0","1",r#"{"a": 3, "b": 2}"#]]);
}

#[test]
#[ignore = "local timing comparison for correlated JSON_TABLE over large documents"]
fn json_table_large_document_benchmark() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE docs(id INT PRIMARY KEY, owner_id INT, kind INT, doc JSON)",
        "CREATE TABLE owners(id INT PRIMARY KEY, name VARCHAR(32))",
        "CREATE TABLE kinds(id INT PRIMARY KEY, label VARCHAR(32))",
        "INSERT INTO owners VALUES(1,'one')",
        "INSERT INTO kinds VALUES(1,'alpha')",
    ] {
        e.execute(sql).unwrap();
    }
    for i in 1..=10 {
        e.execute(&format!(
            "INSERT INTO docs VALUES({i},1,1,JSON_OBJECT('payload',REPEAT('x',1572864),
             'items',JSON_ARRAY(JSON_OBJECT('state','ok','ms',{i}),JSON_OBJECT('state','error','ms',1))))"
        )).unwrap();
    }
    for projection in [
        "d.doc IS NULL",
        "IF(d.doc IS NULL,NULL,(SELECT JSON_OBJECT('n', COUNT(*),
         'ok', COUNT(CASE WHEN state = 'ok' THEN 1 END),
         'failed', COUNT(CASE WHEN state = 'error' THEN 1 END),
         'skip', COUNT(CASE WHEN state = 'skip' THEN 1 END),
         'elapsed', COALESCE(SUM(ms),0))
         FROM JSON_TABLE(d.doc,'$.items[*]' COLUMNS(
            state VARCHAR(16) PATH '$.state', ms BIGINT PATH '$.ms')) jt))",
    ] {
        let sql = format!(
            "SELECT d.id, o.name, k.label, {projection} AS summary FROM docs d
             LEFT JOIN owners o ON o.id=d.owner_id LEFT JOIN kinds k ON k.id=d.kind
             WHERE d.id IN (1,2,3,4,5,6,7,8,9,10)"
        );
        let mut samples = Vec::new();
        for i in 0..8 {
            let start = std::time::Instant::now();
            let result = e.execute(&sql).unwrap().materialize().unwrap();
            let elapsed = start.elapsed();
            let QueryResponse::ResultSet(rs) = result else {
                panic!()
            };
            assert_eq!(rs.rows.len(), 10);
            for row in rs.rows {
                if projection.starts_with("IF") {
                    let v: serde_json::Value =
                        serde_json::from_str(&row[3].to_display_string()).unwrap();
                    assert_eq!(
                        v["elapsed"],
                        row[0].to_display_string().parse::<i64>().unwrap() + 1
                    );
                }
            }
            if i != 0 {
                samples.push(elapsed);
            }
        }
        samples.sort();
        eprintln!("{projection}: median {:?}, samples {samples:?}", samples[3]);
    }
}

#[test]
fn json_table_scalar_large_outer_documents_rebind_and_preserve_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE docs (id INT PRIMARY KEY, doc JSON)")
        .unwrap();
    e.execute(
        "INSERT INTO docs VALUES
        (1,JSON_OBJECT('padding',REPEAT('x',70000),'a',JSON_ARRAY(1,5))),
        (2,JSON_OBJECT('padding',REPEAT('x',70000),'a',JSON_ARRAY(3,7))),
        (3,JSON_OBJECT('padding',REPEAT('x',70000),'a',JSON_ARRAY())),
        (4,NULL),(5,'{\"a\":[9]}')",
    )
    .unwrap();
    let sql = "SELECT d.id, IF(d.doc IS NULL,NULL,
        (SELECT JSON_OBJECT('n',COUNT(*),'total',COALESCE(SUM(j.v),0))
         FROM JSON_TABLE(d.doc,'$.a[*]' COLUMNS(v BIGINT PATH '$')) j
         WHERE j.v > ? AND j.v >= d.id)) AS s
         FROM docs d WHERE d.id >= ? ORDER BY d.id";
    let mut session = SessionContext::default();
    let mut run = |sql: &str, cutoff: i64, id: i64| {
        let stmt = crate::parser::parse_statement(sql).unwrap();
        let params = [Value::Int(cutoff), Value::Int(id)];
        crate::engine::params::with_params_slice(&params, || {
            let response = e
                .execute_prepared_statement(&mut session, sql, stmt)
                .unwrap()
                .unwrap()
                .materialize()
                .unwrap();
            assert_eq!(
                crate::engine::params::current_param(0),
                Some(Value::Int(cutoff))
            );
            assert!(!crate::engine::params::has_active_param(2));
            super::support::result_rows(response)
        })
    };
    let oracle = sql.replace("JSON_TABLE(d.doc,", "JSON_TABLE(IF(d.id>0,d.doc,NULL),");
    for (cutoff, id) in [(2, 1), (5, 2), (0, 1)] {
        let actual = run(sql, cutoff, id);
        assert_eq!(actual, run(&oracle, cutoff, id));
        assert_eq!(actual.len(), (6 - id) as usize);
        assert_eq!(actual[actual.len() - 2][1], Value::Null);
    }
    let multiple = "SELECT (SELECT v FROM JSON_TABLE(doc,'$.a[*]'
        COLUMNS(v INT PATH '$')) j) FROM docs WHERE id=1";
    assert_eq!(e.execute(multiple).unwrap_err().code(), 1242);
    let sum = "SELECT (SELECT SUM(v) FROM JSON_TABLE(doc,'$.a[*]'
        COLUMNS(v INT PATH '$')) j) FROM docs WHERE id=2";
    assert_eq!(rows(&e, sum), vec![vec!["10"]]);
}

#[test]
fn json_table_correlated_aggregate_stream_preserves_nulls_ordinals_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY, payload JSON)")
        .unwrap();
    e.execute(
        "INSERT INTO docs VALUES
        (1,JSON_OBJECT('list',JSON_ARRAY(
           JSON_OBJECT('v',2,'s','ok','junk',REPEAT('a',180000)),
           JSON_OBJECT('v',NULL,'s','OK'),JSON_OBJECT('v',-4)))),
        (2,'{\"list\":[]}'),(3,NULL),(4,'{}'),(5,'{\"list\":[{\"s\":\"ok\",\"v\":9}]}')",
    )
    .unwrap();
    let sql = "SELECT d.id,IF(d.payload IS NULL,NULL,(
        SELECT JSON_OBJECT('rows',COUNT(*),'ok',COUNT(CASE WHEN j.s='ok' THEN 1 END),
            'sum',COALESCE(SUM(v),0),'mean',AVG(v),'ord',SUM(pos))
        FROM JSON_TABLE(d.payload,'$.list[*]' COLUMNS(
            pos FOR ORDINALITY, s VARCHAR(6) PATH '$.s', v BIGINT PATH '$.v')) j))
        FROM docs d WHERE d.id IN (1,2,3,4,5) ORDER BY d.id";
    let actual = rows(&e, sql);
    let oracle = sql.replace(
        "JSON_TABLE(d.payload,",
        "JSON_TABLE(IF(d.id>0,d.payload,NULL),",
    );
    assert_eq!(actual, rows(&e, &oracle));
    assert_eq!(actual.len(), 5);
    let full = sql.replace("SELECT d.id,", "SELECT d.id, OCTET_LENGTH(d.payload),");
    assert!(rows(&e, &full)[0][1].parse::<usize>().unwrap() > 180000);
    let errored = "SELECT (SELECT SUM(x) FROM JSON_TABLE(d.payload,'$.list[*]'
        COLUMNS(x INT PATH '$.missing' ERROR ON EMPTY)) j) FROM docs d WHERE d.id IN (1)";
    let fallback = errored.replace(
        "JSON_TABLE(d.payload,",
        "JSON_TABLE(IF(d.id>0,d.payload,NULL),",
    );
    assert_eq!(
        e.execute(errored).unwrap_err().code(),
        e.execute(&fallback).unwrap_err().code()
    );
}

#[test]
fn json_table_storage_demand_requires_exclusive_use_of_the_document() {
    use crate::planner::PhysicalPlan;
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE events(id INT PRIMARY KEY, doc JSON)")
        .unwrap();
    let sql = "SELECT e.id,IF(e.doc IS NULL,NULL,(SELECT SUM(t.v) FROM
        JSON_TABLE(e.doc,'$.samples[*]' COLUMNS(v BIGINT PATH '$.value')) t))
        FROM events e FORCE INDEX(PRIMARY) WHERE e.id IN (1,2)";
    let projects = |sql: &str| {
        let crate::parser::Statement::Select(stmt) = crate::parser::parse_statement(sql).unwrap()
        else {
            panic!("select")
        };
        let plan = crate::planner::plan_prepared_physical_select(&engine.db, &stmt).unwrap();
        plan.any(|node| {
            matches!(node,PhysicalPlan::IndexMultiLookup{table,..}
            | PhysicalPlan::IndexLookup{table,..} | PhysicalPlan::IndexRangeScan{table,..}
            if table.json_projection.is_some())
        })
    };
    assert!(projects(sql));
    assert!(projects(&sql.replace("SUM(t.v)", "SUM(t.v)+COUNT(*)")));
    assert!(projects(
        &sql.replace("SUM(t.v)", "JSON_ARRAY(SUM(t.v),AVG(t.v))")
    ));
    assert!(!projects(&sql.replace("SUM(t.v)", "SUM(t.v)+e.id")));
    assert!(!projects(&sql.replace("SUM(t.v)", "COUNT(DISTINCT t.v)")));
    assert!(!projects(&sql.replace("SUM(t.v)", "SUM(t.v)+RAND()")));
    assert!(!projects(&sql.replace("BIGINT", "FLOAT")));
    assert!(!projects(&sql.replace("BIGINT", "DATETIME")));
    assert!(!projects(&sql.replace("SUM(t.v)", "SUM(t.v+1)")));
    assert!(!projects(&sql.replace("e.id,", "e.id,e.doc,")));
    assert!(!projects(&sql.replace("e.id,", "e.*,")));
    assert!(!projects(&format!("{sql} AND JSON_LENGTH(e.doc)>0")));
    assert!(!projects(&sql.replace("$.value", "$.nested.value")));
}

#[test]
fn json_table_derived_coercions_match_the_materialized_source() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY, doc JSON)")
        .unwrap();
    e.execute(r#"INSERT INTO docs VALUES (1,'[2.95,7.0]'),(2,'["01:02:03","02:03:04"]')"#)
        .unwrap();
    for (id, kind) in [(1, "FLOAT"), (2, "TIME")] {
        let q = format!(
            "SELECT (SELECT JSON_OBJECT('s',SUM(v),'a',AVG(v))
            FROM JSON_TABLE(d.doc,'$[*]' COLUMNS(v {kind} PATH '$')) j)
            FROM docs d WHERE d.id={id}"
        );
        let materialized = q.replace("JSON_TABLE(d.doc,", "JSON_TABLE(IF(d.id>0,d.doc,NULL),");
        assert_eq!(rows(&e, &q), rows(&e, &materialized), "{kind}");
    }
}

#[test]
fn json_table_projected_documents_do_not_coalesce_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY, doc JSON)")
        .unwrap();
    e.execute(
        "INSERT INTO docs VALUES
        (1,JSON_OBJECT('a',JSON_ARRAY(JSON_OBJECT('x',3)),'pad',REPEAT('x',75000))),
        (2,JSON_OBJECT('a',JSON_ARRAY(JSON_OBJECT('x',3)),'pad',REPEAT('y',75000)))",
    )
    .unwrap();
    let q = "SELECT d.id, (SELECT SUM(v)/0 FROM JSON_TABLE(d.doc,'$.a[*]'
        COLUMNS(v INT PATH '$.x')) j) FROM docs d WHERE d.id IN (1,2)";
    // This helper merges diagnostics published by deferred result workers.
    let rows = super::support::result_rows(e.execute_with_session(&mut session, q).unwrap());
    assert_eq!(rows.len(), 2);
    assert_eq!(
        session.warnings.iter().filter(|w| w.code() == 1365).count(),
        2
    );
}
