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
