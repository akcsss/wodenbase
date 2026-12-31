use super::support::{execute_materialized, result_rows};
use super::*;

#[test]
fn correlated_write_prunes_candidates_and_rechecks_before_limit() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE work_items(id INT PRIMARY KEY, bucket INT, v INT, KEY(bucket))")
        .unwrap();
    engine
        .execute("CREATE TABLE holds(item INT PRIMARY KEY, expiry INT)")
        .unwrap();
    engine
        .execute("INSERT INTO holds VALUES(1,5),(3,NULL)")
        .unwrap();
    let rows = (1..=128)
        .map(|i| format!("({i},{},0)", i / 4))
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO work_items VALUES {rows}"))
        .unwrap();
    let probe = "NOT EXISTS (SELECT 1 FROM holds h WHERE h.item=w.id AND h.expiry IS NOT NULL)";
    let db = engine.db_for_tests();
    let before = db.storage_status().select_operator_compiles;
    engine
        .execute(&format!(
            "UPDATE work_items w SET v=1 WHERE bucket=0 AND {probe} ORDER BY id LIMIT 2"
        ))
        .unwrap();
    let count = db.storage_status().select_operator_compiles - before;
    assert_eq!(
        result_rows(
            engine
                .execute("SELECT id FROM work_items WHERE v=1 ORDER BY id")
                .unwrap()
        ),
        vec![vec![Value::Int(2)], vec![Value::Int(3)]]
    );
    assert!(count <= 4, "unexpected subquery compilations: {count}");
    let before = db.storage_status().select_operator_compiles;
    use crate::engine::status_counters::{SessionCounter, SessionStatus};
    let status = SessionStatus::new_untracked();
    let mut session = SessionContext {
        status: Some(status.clone()),
        ..Default::default()
    };
    execute_materialized(
        &engine,
        &mut session,
        &format!("UPDATE work_items w SET v=2 WHERE bucket=100 AND {probe} LIMIT 5"),
    )
    .unwrap();
    assert_eq!(
        status.snapshot().value(SessionCounter::HandlerReadRndNext),
        0
    );
    let count = db.storage_status().select_operator_compiles - before;
    assert!(count <= 1, "empty index range compiled {count} probes");
    engine
        .execute(&format!(
            "UPDATE work_items w SET v=9 WHERE id=1 AND {probe}"
        ))
        .unwrap();
    assert_eq!(
        result_rows(
            engine
                .execute("SELECT v FROM work_items WHERE id=1")
                .unwrap()
        ),
        vec![vec![Value::Int(0)]]
    );
}

#[test]
fn correlated_write_reuses_plan_without_reusing_row_results() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE items(id INT PRIMARY KEY, k BIGINT, v INT)")
        .unwrap();
    engine
        .execute("CREATE TABLE refs(k BIGINT PRIMARY KEY, flag INT)")
        .unwrap();
    engine
        .execute("INSERT INTO refs VALUES(1,1),(2,NULL),(3,0)")
        .unwrap();
    let rows = (0..=63)
        .map(|i| {
            format!(
                "({i},{},0)",
                if i % 4 == 0 {
                    "NULL".to_string()
                } else {
                    (i % 4).to_string()
                }
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO items VALUES {rows}"))
        .unwrap();
    let db = engine.db_for_tests();
    let before = db.storage_status().select_operator_compiles;
    engine.execute("UPDATE items SET v=1 WHERE EXISTS (SELECT 1 FROM refs r WHERE r.k=items.k AND r.flag=1)").unwrap();
    let count = db.storage_status().select_operator_compiles - before;
    assert_eq!(
        result_rows(
            engine
                .execute("SELECT id FROM items WHERE v=1 ORDER BY id")
                .unwrap()
        ),
        (0..16)
            .map(|i| vec![Value::Int(i * 4 + 1)])
            .collect::<Vec<_>>()
    );
    assert!(count <= 2, "unexpected per-row compilation: {count}");
}

#[test]
fn correlated_write_delete_limit_rollback_and_disjunction() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut run = |sql| execute_materialized(&engine, &mut session, sql).unwrap();
    run("CREATE TABLE docs(id INT PRIMARY KEY, grp INT, KEY(grp))");
    run("CREATE TABLE tags(doc INT PRIMARY KEY)");
    run("INSERT INTO docs VALUES(1,1),(2,1),(3,1),(4,NULL)");
    run("INSERT INTO tags VALUES(1),(4)");
    run("BEGIN");
    run("DELETE FROM docs WHERE grp=1 AND NOT EXISTS (SELECT 1 FROM tags WHERE doc=docs.id) ORDER BY id LIMIT 1");
    assert_eq!(
        result_rows(run("SELECT id FROM docs ORDER BY id")),
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(3)],
            vec![Value::Int(4)]
        ]
    );
    run("ROLLBACK");
    assert_eq!(
        result_rows(run("SELECT id FROM docs WHERE id=2")),
        vec![vec![Value::Int(2)]]
    );
    run("DELETE FROM docs WHERE grp=1 OR EXISTS (SELECT 1 FROM tags WHERE doc=docs.id)");
    assert!(result_rows(run("SELECT id FROM docs")).is_empty());
}

#[test]
fn correlated_write_integer_text_guard_materializes_keys_and_rebinds() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE guard_jobs(id VARCHAR(32) PRIMARY KEY, qty BIGINT, v INT)",
        "CREATE TABLE guard_keys(id VARCHAR(32), batch VARCHAR(8), KEY(batch))",
        "INSERT INTO guard_jobs SELECT CONCAT('k',n),n%2,0 FROM generate_series(1,200) g(n)",
        "UPDATE guard_jobs SET qty=NULL WHERE id='k4'",
        "INSERT INTO guard_keys VALUES ('k1','a'),('k2','a'),('k2','a'),('k4','a'),(NULL,'a'),('k6','b')",
        "BEGIN",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let sql = "UPDATE guard_jobs SET v=v+1 WHERE id IN (SELECT id FROM guard_keys WHERE batch='a' AND qty=?)";
    let stmt = engine.prepare_cached(&mut session, sql, 1).unwrap();
    for (param, expected) in [
        (None, 1),
        (Some(Value::String("0".into())), 1),
        (Some(Value::Int(1)), 1),
        (Some(Value::String("001".into())), 1),
        (Some(Value::Null), 0),
    ] {
        let response = match param {
            None => engine.execute_with_session(&mut session, &sql.replace('?', "'0'")),
            Some(value) => crate::engine::params::with_params(vec![value], || {
                engine
                    .execute_prepared_statement(&mut session, sql, (*stmt).clone())
                    .unwrap()
            }),
        }
        .unwrap();
        assert!(
            matches!(response, QueryResponse::OkAffected { affected_rows } if affected_rows == expected)
        );
    }
    let stats = result_rows(execute_materialized(&engine, &mut session,
        "SELECT COUNT_STAR,SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'UPDATE%guard_jobs%guard_keys%'").unwrap());
    let sum = |i: usize| {
        stats
            .iter()
            .map(|row| row[i].to_display_string().parse::<u64>().unwrap())
            .sum::<u64>()
    };
    assert_eq!(sum(0), 5);
    // One scan of the small key table and a handful of primary-key probes per UPDATE.
    assert!(sum(1) < 100, "{stats:?}");
    let changed = "SELECT id,v FROM guard_jobs WHERE v<>0 ORDER BY id";
    assert_eq!(
        result_rows(execute_materialized(&engine, &mut session, changed).unwrap()),
        vec![
            vec![Value::String("k1".into()), Value::Int(2)],
            vec![Value::String("k2".into()), Value::Int(2)]
        ]
    );
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert!(result_rows(execute_materialized(&engine, &mut session, changed).unwrap()).is_empty());
}

#[test]
fn correlated_write_bigint_text_comparisons_preserve_the_column_domain() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let mut run = |sql: &str| execute_materialized(&engine, &mut session, sql).unwrap();
    run("CREATE TABLE amounts(id INT PRIMARY KEY, qty BIGINT, u BIGINT UNSIGNED, v INT)");
    run("CREATE TABLE picks(id INT PRIMARY KEY, batch INT)");
    run("INSERT INTO amounts VALUES(1,9007199254740992,18446744073709551614,0),(2,9007199254740993,18446744073709551615,0),(3,9223372036854775807,0,0),(4,NULL,NULL,0),(5,-9223372036854775808,1,0),(6,-9223372036854775807,2,0)");
    run("INSERT INTO picks VALUES(1,1),(2,1),(3,1),(4,1),(5,1),(6,1)");
    for (guard, ids) in [
        ("qty='9007199254740993'", vec![2]),
        ("qty='9223372036854775808'", vec![]),
        ("u='18446744073709551615'", vec![2]),
        ("qty='-9223372036854775808'", vec![5]),
        ("qty='-9223372036854775809'", vec![]),
        ("u='18446744073709551616'", vec![]),
        ("qty='9007199254740993.0'", vec![2]),
        ("qty='9007199254740993e0'", vec![2]),
        // Reversed operands and non-equalities retain the per-row evaluator.
        ("'9007199254740993'=a.qty", vec![2]),
        ("a.qty<'9007199254740993'", vec![1, 5, 6]),
        ("a.qty='9007199254740993' OR a.qty IS NULL", vec![2, 4]),
    ] {
        let expected = ids
            .into_iter()
            .map(|id| vec![Value::Int(id)])
            .collect::<Vec<_>>();
        for predicate in [
            format!("a.id IN (SELECT p.id FROM picks p WHERE p.batch=1 AND ({guard}))"),
            format!("({guard}) AND a.id IN (SELECT p.id FROM picks p WHERE p.batch=1)"),
        ] {
            run("BEGIN");
            run(&format!("UPDATE amounts a SET v=1 WHERE {predicate}"));
            assert_eq!(
                result_rows(run("SELECT id FROM amounts WHERE v=1 ORDER BY id")),
                expected,
                "{predicate}"
            );
            run("ROLLBACK");
        }
    }
}

#[test]
fn correlated_write_guard_keeps_diagnostics_and_inner_name_resolution() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE jobs(id INT PRIMARY KEY, qty BIGINT, v INT)",
        "CREATE TABLE keys_in(id INT PRIMARY KEY, batch INT)",
        "INSERT INTO jobs VALUES(1,0,0),(2,1,0)",
        "INSERT INTO keys_in VALUES(1,1),(2,1)",
        "SET sql_mode='STRICT_TRANS_TABLES'",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let invalid =
        "UPDATE jobs SET v=1 WHERE id IN (SELECT id FROM keys_in WHERE batch=1 AND qty='0x')";
    let err = engine
        .execute_with_session(&mut session, invalid)
        .unwrap_err();
    assert_eq!(err.code(), 1292);
    let mut run = |sql: &str| execute_materialized(&engine, &mut session, sql).unwrap();
    assert!(result_rows(run("SELECT id FROM jobs WHERE v=1")).is_empty());
    run("SET sql_mode=''");
    run("BEGIN");
    run(invalid);
    let warnings = result_rows(run("SHOW WARNINGS"));
    assert!(!warnings.is_empty());
    assert!(warnings.iter().all(|w| w[1].to_display_string() == "1292"));
    assert_eq!(
        result_rows(run("SELECT id FROM jobs WHERE v=1")),
        vec![vec![Value::Int(1)]]
    );
    run("ROLLBACK");
    run("ALTER TABLE keys_in ADD COLUMN qty BIGINT DEFAULT 0");
    run("UPDATE jobs SET v=1 WHERE id IN (SELECT id FROM keys_in WHERE batch=1 AND qty='0')");
    assert_eq!(
        result_rows(run("SELECT id FROM jobs WHERE v=1 ORDER BY id")),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
}

#[test]
fn correlated_write_prepared_fallback_accounts_for_session_memory() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE jobs(id INT PRIMARY KEY, qty BIGINT, v INT)")
        .unwrap();
    engine
        .execute("CREATE TABLE picks(id INT PRIMARY KEY, batch INT)")
        .unwrap();
    engine
        .execute("INSERT INTO jobs SELECT n,0,0 FROM generate_series(1,64) g(n)")
        .unwrap();
    engine.execute("INSERT INTO picks VALUES(1,1)").unwrap();
    let mut session = SessionContext::default();
    let sql = "UPDATE jobs SET v=1 WHERE id IN (SELECT id FROM picks WHERE batch=? AND qty>=0)";
    let stmt = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let handle = engine.registry().register(
        session.connection_id,
        "root".into(),
        "localhost".into(),
        "test".into(),
    );
    session.set_cancel_handle(Some(handle.cancel_handle()));
    let response = crate::engine::params::with_params(vec![Value::Int(1)], || {
        engine
            .execute_prepared_statement(&mut session, sql, (*stmt).clone())
            .unwrap()
            .unwrap()
    });
    assert!(matches!(
        response,
        QueryResponse::OkAffected { affected_rows: 1 }
    ));
    let snapshot = engine
        .registry()
        .memory_snapshot(Some(session.connection_id));
    assert!(snapshot[0].session_peak_bytes > 0);
    assert_eq!(snapshot[0].exec_current_bytes, 0);
    assert!(snapshot[0].query_id.is_none());
}
