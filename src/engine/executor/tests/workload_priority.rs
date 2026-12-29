use super::*;
use crate::engine::api::QueryEngine;
use crate::util::workload::{self, Priority};

#[test]
fn workload_large_literal_insert_keeps_movable_source_and_executes_once() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE bulk_source(id INT PRIMARY KEY,v DECIMAL(12,2),s VARCHAR(96))")
        .unwrap();
    let values = (1..=256)
        .map(|id| format!("({id},NULL,'escaped''{}中{id}')", "x".repeat(48)))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("INSERT INTO bulk_source VALUES {values}");
    assert!(sql.len() > super::super::TEXT_DML_SHAPE_MAX_BYTES);
    let before = engine.statement_cache.stats().size;
    let mut session = SessionContext::default();
    let prepared = engine
        .prepare_execution(&mut session, &sql, None, &[])
        .unwrap()
        .unwrap();
    assert!(
        session.current_txn.is_none(),
        "admission must not write rows"
    );
    assert!(prepared.cost.is_some());
    assert_eq!(
        engine.statement_cache.stats().size,
        before,
        "large write payloads must not occupy the reusable AST cache"
    );
    assert_eq!(
        Arc::strong_count(prepared.original_source.lock().as_ref().unwrap()),
        1,
        "execution must be able to move the admitted payload"
    );
    let _permit = prepared.ticket.acquire_sync(|| Ok(())).unwrap();
    session.workload = Some(prepared);
    session.workload_external = true;
    engine.execute_with_session(&mut session, &sql).unwrap();
    assert_eq!(
        rows_of(engine.execute("SELECT COUNT(*) FROM bulk_source").unwrap()),
        vec![vec![Value::Int(256)]]
    );
    assert_eq!(
        rows_of(
            engine
                .execute("SELECT v,s FROM bulk_source WHERE id=1")
                .unwrap()
        ),
        vec![vec![
            Value::Null,
            Value::String(format!("escaped'{}中1", "x".repeat(48)))
        ]]
    );
}

#[test]
fn workload_literal_insert_cost_matches_canonical_binding_and_fallbacks() {
    use super::super::workload_execution::{estimate_statement_cost, literal_insert_cost};
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE wl(id BIGINT PRIMARY KEY,v DECIMAL(20,4),s VARCHAR(80),b VARBINARY(8),KEY(v))").unwrap();
    let mut session = SessionContext::default();
    for sql in [
        "INSERT INTO wl VALUES(1,NULL,'中',X'0001')",
        "INSERT IGNORE INTO wl VALUES(-1,-2.1250,'a''b',X'FF'),(2,0,'',NULL)",
        "REPLACE INTO wl VALUES(9223372036854775807,9.9,'tail',X'')",
    ] {
        let source = parse_statement(sql).unwrap();
        let (cost, deps) = literal_insert_cost(&engine.db, &session, &source).unwrap();
        let mut canonical = source.clone();
        super::super::qualify_statement_tables(&engine.db, &session, &mut canonical).unwrap();
        assert_eq!(
            Some(cost),
            estimate_statement_cost(&engine.db, &canonical).unwrap()
        );
        assert_eq!(deps.len(), 1);
        assert_eq!(
            source,
            parse_statement(sql).unwrap(),
            "borrowed costing must not qualify the executable source in place"
        );
    }
    for sql in [
        "INSERT INTO wl VALUES(1,ABS(-2),'x',NULL)",
        "INSERT INTO wl VALUES(1,(SELECT COUNT(*) FROM wl),'x',NULL)",
        "INSERT INTO wl VALUES(1,0,'x',NULL) ON DUPLICATE KEY UPDATE v=SLEEP(0)",
        "INSERT INTO wl SELECT id,v,s,b FROM wl",
    ] {
        assert!(
            literal_insert_cost(&engine.db, &session, &parse_statement(sql).unwrap()).is_none(),
            "{sql}"
        );
    }
    engine
        .execute_with_session(&mut session, "CREATE TEMPORARY TABLE wl(id BIGINT,v INT)")
        .unwrap();
    let source = parse_statement("INSERT INTO wl VALUES(1,NULL),(2,-7)").unwrap();
    let (cost, deps) = literal_insert_cost(&engine.db, &session, &source).unwrap();
    assert!(
        deps.is_empty(),
        "temporary bindings must be resolved by execution"
    );
    let mut canonical = source.clone();
    super::super::qualify_statement_tables(&engine.db, &session, &mut canonical).unwrap();
    assert_eq!(
        Some(cost),
        estimate_statement_cost(&engine.db, &canonical).unwrap()
    );
    engine
        .execute("CREATE TRIGGER wl_bi BEFORE INSERT ON wl FOR EACH ROW SET NEW.v=0")
        .unwrap();
    assert!(literal_insert_cost(
        &engine.db,
        &SessionContext::default(),
        &parse_statement("INSERT INTO wl VALUES(1,NULL,'x',NULL)").unwrap()
    )
    .is_none());
}

#[test]
fn workload_literal_cost_proof_preserves_external_expression_and_trigger_routing() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE effects(id INT PRIMARY KEY,s TEXT)")
        .unwrap();
    let prepare = |sql: &str| {
        engine
            .prepare_execution(&mut SessionContext::default(), sql, None, &[])
            .unwrap()
            .unwrap()
    };
    assert!(
        !prepare("INSERT INTO effects VALUES(1,NULL)")
            .ticket
            .external_io
    );
    for sql in [
        "INSERT INTO effects VALUES(1,HTTP_GET(NULL))",
        "INSERT INTO effects VALUES(1,AI_GENERATE('model','prompt'))",
    ] {
        assert!(prepare(sql).ticket.external_io, "{sql}");
    }
    engine.execute("CREATE TRIGGER effects_bi BEFORE INSERT ON effects FOR EACH ROW SET NEW.s=HTTP_GET(NULL)").unwrap();
    assert!(
        prepare("INSERT INTO effects VALUES(1,NULL)")
            .ticket
            .external_io
    );
    assert_eq!(
        rows_of(engine.execute("SELECT COUNT(*) FROM effects").unwrap()),
        vec![vec![Value::Int(0)]]
    );
}

#[test]
fn workload_embedded_batch_admits_each_child_and_preserves_write_prefix() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY,v TINYINT)")
        .unwrap();
    engine.execute("INSERT INTO wl VALUES(1,0),(2,0)").unwrap();
    let before = workload::global().status(Priority::High);
    assert_eq!(
        rows_of(engine.execute("SELECT 1; SELECT 2").unwrap()),
        vec![vec![Value::Int(2)]]
    );
    assert_eq!(
        workload::global().status(Priority::High).classified,
        before.classified + 2
    );
    let before = workload::global().status(Priority::High);
    engine
        .execute("UPDATE wl SET v=v+1 WHERE id=1; UPDATE wl SET v=v+2 WHERE id=2")
        .unwrap();
    assert_eq!(
        workload::global().status(Priority::High).classified,
        before.classified + 2
    );
    assert_eq!(
        rows_of(engine.execute("SELECT v FROM wl ORDER BY id").unwrap()),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
    let result = engine.execute("UPDATE wl SET v=v+3 WHERE id=1; UPDATE wl SET v=128 WHERE id=2");
    assert!(result.is_err());
    assert_eq!(
        rows_of(engine.execute("SELECT v FROM wl WHERE id=1").unwrap()),
        vec![vec![Value::Int(4)]]
    );
    for priority in Priority::ALL {
        assert_eq!(workload::global().status(priority).active, 0);
        assert_eq!(workload::global().status(priority).queued, 0);
    }
}

#[test]
fn workload_completed_unique_metadata_is_reused_but_shared_metadata_is_immutable() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let first = engine
        .prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .unwrap();
    first.ticket.finish(false);
    let address = Arc::as_ptr(&first);
    session.workload_spare = Some(first);
    let second = engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(2)])
        .unwrap()
        .unwrap();
    assert_eq!(
        Arc::as_ptr(&second),
        address,
        "completed private metadata should not allocate again"
    );
    second.ticket.finish(false);
    session.workload_spare = Some(Arc::clone(&second));
    let third = engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(3)])
        .unwrap()
        .unwrap();
    assert!(
        !Arc::ptr_eq(&second, &third),
        "an outstanding consumer must retain immutable metadata"
    );
    assert_eq!(second.ticket.priority, Priority::High);
}

#[test]
fn workload_preparation_reuses_executable_cost_and_revalidates_catalog() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES (1,10),(2,NULL),(3,30)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let prepared = engine
        .prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .unwrap();
    let memo = prepared.select.as_ref().expect("physical SELECT artifact");
    assert_eq!(
        prepared.cost,
        Some(crate::planner::plan_cost(&memo.compiled.physical).total)
    );
    assert_eq!(prepared.ticket.priority, Priority::High);
    let next = engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(2)])
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(
        &memo.compiled,
        &next.select.as_ref().unwrap().compiled
    ));
    assert!(engine.prepared_execution_is_current(&next));
    engine
        .execute("ALTER TABLE wl ADD COLUMN extra INT")
        .unwrap();
    assert!(!engine.prepared_execution_is_current(&next));
    assert!(engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(2)])
        .unwrap()
        .is_none());
}

#[test]
fn workload_costs_only_proven_locking_points_on_the_inline_path() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, k VARCHAR(8) UNIQUE, v INT, KEY(v))")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES (1,'1',10),(2,'01',10)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=? FOR UPDATE";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let execution = engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .expect("a proven point read should not require a planning worker");
    assert_eq!(execution.ticket.priority, Priority::High);
    assert!(execution.cost.unwrap() > 0.0);
    assert!(session.current_txn.is_none());
    assert!(execution.select.is_none());
    let rows = rows_of(
        engine
            .execute("EXPLAIN FORMAT=JSON SELECT v FROM wl WHERE id=1 FOR UPDATE")
            .unwrap(),
    );
    let Value::String(json) = &rows[0][0] else {
        panic!("expected JSON EXPLAIN");
    };
    let json: serde_json::Value = serde_json::from_str(json).unwrap();
    assert_eq!(json["query_block"]["workload"]["priority"], "HIGH");

    for sql in [
        "SELECT id FROM wl WHERE v=? FOR UPDATE",
        "SELECT v FROM wl WHERE id>? FOR UPDATE",
        "SELECT v FROM wl WHERE k=? FOR UPDATE",
        "SELECT v FROM wl WHERE id=? FOR UPDATE SKIP LOCKED",
    ] {
        let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
        assert!(
            engine
                .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
                .unwrap()
                .is_none(),
            "{sql}"
        );
    }
}

#[test]
fn workload_reuses_active_prepared_select_memo_until_its_dependencies_change() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES (1,10),(2,20)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let mut state = crate::engine::api::PreparedSelectMemoState::default();
    let response = engine
        .execute_prepared_select(&mut session, &mut state, &parsed, sql, &[Value::Int(1)])
        .unwrap()
        .unwrap();
    assert_eq!(rows_of(response), vec![vec![Value::Int(10)]]);
    let crate::engine::api::PreparedSelectMemoState::Ready(memo) = state else {
        panic!("prepared SELECT should retain a compiled plan");
    };
    let execution = engine
        .try_prepare_execution_from_select_memo(&mut session, sql, &[Value::Int(2)], &memo)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(execution.select.as_ref().unwrap(), &memo));
    engine.execute("ANALYZE TABLE wl").unwrap();
    assert!(engine
        .try_prepare_execution_from_select_memo(&mut session, sql, &[Value::Int(2)], &memo)
        .unwrap()
        .is_none());
}

#[test]
fn inline_prepared_read_reuses_writer_admission_and_sees_own_changes() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE stockroom (id INT PRIMARY KEY, qty INT)")
        .unwrap();
    engine
        .execute("INSERT INTO stockroom VALUES (1, 12), (2, NULL)")
        .unwrap();
    let mut session = SessionContext::default();
    session.connection_id = 109;
    let sql = "SELECT qty FROM stockroom WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let mut state = crate::engine::api::PreparedSelectMemoState::default();
    let first = engine
        .execute_prepared_select(&mut session, &mut state, &parsed, sql, &[Value::Int(1)])
        .unwrap()
        .unwrap();
    assert_eq!(rows_of(first), vec![vec![Value::Int(12)]]);
    let crate::engine::api::PreparedSelectMemoState::Ready(mut memo) = state else {
        panic!("expected a cached point lookup");
    };
    engine.execute_with_session(&mut session, "BEGIN").unwrap();
    engine
        .execute_with_session(&mut session, "UPDATE stockroom SET qty=9 WHERE id=1")
        .unwrap();
    session.workload_spare = session.workload.take();
    let mut permit = None;
    for (id, expected) in [(1, Value::Int(9)), (2, Value::Null)] {
        let _catalog = engine.db.catalog_admission().try_read().unwrap();
        let result = engine
            .try_execute_prepared_select_inline(
                &mut session,
                &mut memo,
                &parsed,
                sql,
                &[Value::Int(id)],
                &mut permit,
            )
            .expect("an admitted writer can execute a warm read without queueing")
            .unwrap();
        assert_eq!(rows_of(result), vec![vec![expected]]);
        assert!(permit.is_none());
    }
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert_eq!(
        rows_of(
            engine
                .execute("SELECT qty FROM stockroom WHERE id=1")
                .unwrap()
        ),
        vec![vec![Value::Int(12)]]
    );
}

#[test]
fn inline_prepared_select_retains_admission_on_mdl_retry_and_rejects_stale_memos() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE inline_read(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO inline_read VALUES (1,10),(2,20)")
        .unwrap();
    let mut reader = SessionContext::default();
    reader.connection_id = 102;
    let sql = "SELECT v FROM inline_read WHERE id=?";
    let parsed = engine.prepare_cached(&mut reader, sql, 1).unwrap();
    let mut state = crate::engine::api::PreparedSelectMemoState::default();
    engine
        .execute_prepared_select(&mut reader, &mut state, &parsed, sql, &[Value::Int(1)])
        .unwrap()
        .unwrap();
    let crate::engine::api::PreparedSelectMemoState::Ready(signed) = &state else {
        panic!("expected primary key SELECT memo");
    };
    let signed = Arc::clone(signed);
    engine
        .execute_prepared_select(&mut reader, &mut state, &parsed, sql, &[Value::UInt(1)])
        .unwrap()
        .unwrap();
    reader.workload_spare = reader.workload.take();
    let crate::engine::api::PreparedSelectMemoState::Ready(mut memo) = state else {
        panic!("expected primary key SELECT memo");
    };
    assert!(!Arc::ptr_eq(&memo, &signed));
    let params = [Value::Int(2)];
    let mut permit = None;
    let attempt = |reader: &mut SessionContext, memo: &mut _, permit: &mut _| {
        let _catalog = engine.db.catalog_admission().try_read().unwrap();
        engine.try_execute_prepared_select_inline(reader, memo, &parsed, sql, &params, permit)
    };
    let result = attempt(&mut reader, &mut memo, &mut permit)
        .unwrap()
        .unwrap();
    assert_eq!(rows_of(result), vec![vec![Value::Int(20)]]);
    assert!(Arc::ptr_eq(&memo, &signed));
    assert!(permit.take().is_some());
    assert!(reader.workload.is_none());

    let mut blocker = SessionContext::default();
    blocker.connection_id = 103;
    engine
        .execute_with_session(&mut blocker, "LOCK TABLES inline_read WRITE")
        .unwrap();
    let error = attempt(&mut reader, &mut memo, &mut permit)
        .unwrap()
        .unwrap_err();
    assert!(crate::storage::is_lock_wait_pending_error(&error));
    let ticket = Arc::clone(&reader.workload.as_ref().unwrap().ticket);
    assert_eq!(ticket.priority, Priority::High);
    assert!(reader.workload_external);
    assert!(permit.is_some());
    // The inline attempt has returned, so a catalog publisher can take write
    // admission while the conflicting metadata lock is still held.
    drop(engine.db.catalog_admission().write());
    engine
        .execute_with_session(&mut blocker, "UNLOCK TABLES")
        .unwrap();
    let result = engine
        .execute_parsed_with_params(
            &mut reader,
            sql,
            Arc::clone(&parsed),
            params.to_vec(),
            Arc::from(sql),
        )
        .unwrap();
    assert_eq!(rows_of(result), vec![vec![Value::Int(20)]]);
    assert!(Arc::ptr_eq(
        &ticket,
        &reader.workload.as_ref().unwrap().ticket
    ));
    drop(permit.take());
    reader.workload_spare = reader.workload.take();
    reader.workload_external = false;

    reader.sysvars.max_execution_time_ms = 1000;
    assert!(attempt(&mut reader, &mut memo, &mut permit).is_none());
    reader.sysvars.max_execution_time_ms = 0;
    engine
        .execute("ALTER TABLE inline_read ADD COLUMN extra INT")
        .unwrap();
    assert!(attempt(&mut reader, &mut memo, &mut permit).is_none());
    assert!(permit.is_none());
}

#[test]
fn admitted_range_selectivity_is_scoped_to_exact_bindings_and_catalog() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE bindings(id BIGINT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO bindings VALUES (1,10),(2,20),(3,30)")
        .unwrap();
    engine.execute("ANALYZE TABLE bindings").unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM bindings WHERE id BETWEEN ? AND ?";
    let parsed = engine.prepare_cached(&mut session, sql, 2).unwrap();
    let mut state = crate::engine::api::PreparedSelectMemoState::default();
    let params = [Value::Int(1), Value::Int(2)];
    engine
        .execute_prepared_select(&mut session, &mut state, &parsed, sql, &params)
        .unwrap()
        .unwrap();
    let crate::engine::api::PreparedSelectMemoState::Ready(memo) = &state else {
        panic!("expected prepared range memo");
    };
    let memo = Arc::clone(memo);
    let execution = engine
        .try_prepare_execution_from_select_memo(&mut session, sql, &params, &memo)
        .unwrap()
        .unwrap();
    assert!(execution.matches_select_bindings(&engine.db, sql, &memo, &params));
    for changed in [
        [Value::Int(2), Value::Int(3)],
        [Value::UInt(1), Value::Int(2)],
        [Value::Null, Value::Int(2)],
    ] {
        assert!(!execution.matches_select_bindings(&engine.db, sql, &memo, &changed));
    }
    session.workload_external = true;
    session.workload = Some(Arc::clone(&execution));
    let result = engine
        .execute_prepared_select(&mut session, &mut state, &parsed, sql, &params)
        .unwrap()
        .unwrap();
    assert_eq!(
        rows_of(result),
        vec![vec![Value::Int(10)], vec![Value::Int(20)]]
    );
    engine
        .execute("ALTER TABLE bindings ADD COLUMN extra INT")
        .unwrap();
    assert!(!execution.matches_select_bindings(&engine.db, sql, &memo, &params));
}

#[test]
fn workload_bare_transaction_controls_skip_ast_lookup() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let before = engine.statement_cache.stats();
    for sql in ["BEGIN", " Commit; ", "ROLLBACK"] {
        let prepared = engine
            .prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(prepared.cost, Some(0.0));
        assert_eq!(prepared.ticket.priority, Priority::High);
        assert!(prepared.ticket.bypass);
    }
    let after = engine.statement_cache.stats();
    assert_eq!(after.hits, before.hits);
    assert_eq!(after.misses, before.misses);
}

#[test]
fn workload_simple_session_assignments_are_high_without_planning() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SET SESSION sql_select_limit=1",
        "SET sql_select_limit=DEFAULT",
        "SET @v=1",
    ] {
        let prepared = engine
            .try_prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(prepared.ticket.priority, Priority::High);
        assert_eq!(prepared.cost, Some(0.0));
    }
    for sql in [
        "SET GLOBAL sql_select_limit=1",
        "SET @v=(SELECT 1)",
        "SET @v=ABS(1)",
    ] {
        assert!(engine
            .try_prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .is_none());
    }
}

#[test]
fn workload_missing_cost_uses_high_without_bypassing_admission() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SHOW TABLES",
        "EXPLAIN SELECT 1",
        "SET @v=ABS(1)",
        "SELECT TABLE_NAME FROM information_schema.TABLES",
        "SELECT SLEEP(1)",
    ] {
        let parsed = Arc::new(parse_statement(sql).unwrap());
        for source in [None, Some(&parsed)] {
            let prepared = engine
                .prepare_execution(&mut session, sql, source, &[])
                .unwrap()
                .unwrap();
            assert_eq!(prepared.cost, None, "{sql}");
            assert_eq!(
                prepared.fallback,
                Some("complete_cost_unavailable"),
                "{sql}"
            );
            assert_eq!(prepared.ticket.priority, Priority::High, "{sql}");
            assert!(!prepared.ticket.bypass, "{sql}");
        }
    }
}

#[test]
fn workload_literal_select_rebinds_after_parameterized_admission() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES (1,10),(2,20)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl WHERE id=2 ORDER BY id";
    let parameterized = engine
        .prepare_cached(&mut session, "SELECT v FROM wl WHERE id=? ORDER BY id", 1)
        .unwrap();
    let admission = engine
        .prepare_execution(&mut session, sql, Some(&parameterized), &[Value::Int(2)])
        .unwrap()
        .unwrap();
    assert!(admission.select.is_some());
    let _permit = admission.ticket.acquire_sync(|| Ok(())).unwrap();
    session.workload = Some(admission);
    session.workload_external = true;
    let literal = engine.prepare_cached(&mut session, sql, 0).unwrap();
    let mut state = crate::engine::api::PreparedSelectMemoState::default();
    let response = engine
        .execute_prepared_select(&mut session, &mut state, &literal, sql, &[])
        .unwrap()
        .unwrap();
    assert_eq!(rows_of(response), vec![vec![Value::Int(20)]]);
}

#[test]
fn workload_statistics_refresh_rebinds_admitted_statements_before_execution() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES (1,10),(2,20)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "UPDATE wl SET v=v+? WHERE id=?";
    let params = [Value::Int(5), Value::Int(2)];
    let parsed = engine
        .prepare_cached(&mut session, sql, params.len())
        .unwrap();
    let mut state = crate::engine::api::PreparedDmlState::default();
    assert!(matches!(
        engine.execute_prepared_dml(&mut session, &mut state, &parsed, sql, &params),
        Some(Ok(QueryResponse::OkAffected { affected_rows: 1 }))
    ));
    let prepared = engine
        .try_prepare_execution(&mut session, sql, Some(&parsed), &params)
        .unwrap()
        .unwrap();
    let permit = prepared.ticket.acquire_sync(|| Ok(())).unwrap();
    session.workload = Some(Arc::clone(&prepared));
    session.workload_external = true;
    engine.execute("ANALYZE TABLE wl").unwrap();
    assert!(!prepared.is_current(&engine));
    assert!(matches!(
        engine.execute_prepared_dml(&mut session, &mut state, &parsed, sql, &params),
        Some(Ok(QueryResponse::OkAffected { affected_rows: 1 }))
    ));
    drop(permit);

    let sql = "SELECT v FROM wl ORDER BY id";
    let prepared = engine
        .prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    assert!(prepared.select.is_some());
    let permit = prepared.ticket.acquire_sync(|| Ok(())).unwrap();
    session.workload = Some(Arc::clone(&prepared));
    session.workload_external = true;
    engine.execute("ANALYZE TABLE wl").unwrap();
    assert!(!prepared.is_current(&engine));
    assert_eq!(
        rows_of(engine.execute_with_session(&mut session, sql).unwrap()),
        vec![vec![Value::Int(10)], vec![Value::Int(30)]]
    );
    drop(permit);
}

#[test]
fn workload_dml_cost_tracks_points_ranges_batches_and_hidden_queries() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT, KEY(v))")
        .unwrap();
    engine
        .execute("INSERT INTO wl SELECT n,n FROM generate_series(1,1000) g(n)")
        .unwrap();
    engine.execute("ANALYZE TABLE wl").unwrap();
    let mut session = SessionContext::default();
    let mut prepare = |sql: &str| {
        engine
            .prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .unwrap()
    };
    let point = prepare("UPDATE wl SET v=20 WHERE id=1");
    let range = prepare("UPDATE wl SET v=20 WHERE id BETWEEN 1 AND 900");
    assert!(point.cost.unwrap() < range.cost.unwrap());
    let single = prepare("INSERT INTO wl VALUES(1001,1)");
    let batch = prepare("INSERT INTO wl VALUES(1001,1),(1002,2),(1003,NULL)");
    assert!(single.cost.unwrap() < batch.cost.unwrap());
    let hidden = prepare("SELECT (SELECT SUM(v) FROM wl)");
    assert!(hidden.cost.is_none());
    assert_eq!(hidden.ticket.priority, Priority::High);
    assert!(hidden.fallback.is_some());
    let hidden = prepare("SELECT id,(SELECT SUM(v) FROM wl) FROM wl WHERE id=1");
    assert_eq!(
        hidden.cost, None,
        "a small outer lookup cannot hide an uncosted scalar producer"
    );
    assert_eq!(hidden.ticket.priority, Priority::High);
}

#[test]
fn workload_admitted_execution_preserves_nulls_warnings_and_cursor_release() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine
        .execute("INSERT INTO wl VALUES(1,NULL),(2,20),(3,-1)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT id,v FROM wl ORDER BY id";
    let prepared = engine
        .prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    let permit = prepared.ticket.acquire_sync(|| Ok(())).unwrap();
    session.workload = Some(Arc::clone(&prepared));
    session.workload_external = true;
    let response = engine.execute_with_session(&mut session, sql).unwrap();
    drop(permit);
    let actual = rows_of(response);
    assert_eq!(
        actual,
        vec![
            vec![Value::Int(1), Value::Null],
            vec![Value::Int(2), Value::Int(20)],
            vec![Value::Int(3), Value::Int(-1)]
        ]
    );
    assert_eq!(
        workload::global().status(prepared.ticket.priority).active,
        0
    );
}

#[test]
fn workload_existing_writer_and_transaction_completion_never_wait_for_analytics() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    engine.execute("INSERT INTO wl VALUES(1,10)").unwrap();
    let mut session = SessionContext::default();
    engine.execute_with_session(&mut session, "BEGIN").unwrap();
    engine
        .execute_with_session(&mut session, "UPDATE wl SET v=20 WHERE id=1")
        .unwrap();
    let query = engine
        .prepare_execution(&mut session, "SELECT SUM(v) FROM wl", None, &[])
        .unwrap()
        .unwrap();
    assert_eq!(query.ticket.priority, Priority::High);
    assert!(query.ticket.bypass);
    let sql = "SELECT /*+ MAX_EXECUTION_TIME(75) */ SUM(v) FROM wl";
    let parsed = engine.prepare_cached(&mut session, sql, 0).unwrap();
    session.workload.take();
    assert!(engine
        .try_admit_prepared_transaction_progress(&mut session, sql, &parsed)
        .unwrap());
    let admitted = session.workload.take().unwrap();
    assert!(admitted.ticket.bypass);
    assert_eq!(admitted.timeout_ms, Some(75));
    session.workload_external = false;
    for sql in ["COMMIT", "ROLLBACK", "XA ROLLBACK 'missing'"] {
        let prepared = engine
            .prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(prepared.ticket.priority, Priority::High);
        assert!(prepared.ticket.bypass);
    }
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert_eq!(
        rows_of(engine.execute("SELECT v FROM wl").unwrap()),
        vec![vec![Value::Int(10)]]
    );
}

#[test]
fn workload_json_explain_reports_the_same_cost_classification() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl(id INT PRIMARY KEY, v INT)")
        .unwrap();
    let rows = rows_of(
        engine
            .execute("EXPLAIN FORMAT=JSON SELECT v FROM wl WHERE id=1")
            .unwrap(),
    );
    let Value::String(json) = &rows[0][0] else {
        panic!("JSON EXPLAIN")
    };
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let cost = json["query_block"]["workload"]["estimated_cost"]
        .as_f64()
        .unwrap();
    assert_eq!(
        json["query_block"]["workload"]["priority"],
        workload::config().classify(Some(cost)).name()
    );
}

fn rows_of(response: QueryResponse) -> Vec<Vec<Value>> {
    match response.materialize().unwrap() {
        QueryResponse::ResultSet(result) => result.rows,
        QueryResponse::SharedResultSet(result) => result.rows,
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn workload_columns_probes_only_cost_bounded_identity_queries() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let probe = "SELECT TABLE_NAME,COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' AND COLUMN_NAME IN ('user','host')";
    let prepared = engine
        .prepare_execution(&mut session, probe, None, &[])
        .unwrap()
        .unwrap();
    assert_eq!(prepared.ticket.priority, Priority::Normal, "{prepared:?}");
    let rows = rows_of(engine.execute(probe).unwrap());
    assert!(!rows.is_empty());
    let mut residual = rows_of(engine.execute(
        "SELECT TABLE_NAME,COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' AND (COLUMN_NAME='user' OR COLUMN_NAME='host')"
    ).unwrap());
    let mut rows = rows;
    rows.sort_by_key(|r| format!("{r:?}"));
    residual.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(rows, residual);
    for sql in [
        "SELECT TABLE_NAME FROM information_schema.COLUMNS",
        "SELECT TABLE_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' OR COLUMN_NAME='user'",
        "SELECT TABLE_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' AND COLUMN_NAME IN ('user',0)",
        "SELECT TABLE_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' AND COLUMN_NAME NOT IN ('user','host')",
        "SELECT TABLE_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='app' AND COLUMN_NAME='user'",
        "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='mysql' AND COLUMN_NAME='user'",
    ] {
        let prepared = engine.prepare_execution(&mut session, sql, None, &[]).unwrap().unwrap();
        assert_eq!(prepared.cost, None, "{sql}");
        assert_eq!(prepared.ticket.priority, Priority::High, "{sql}");
    }
    engine
        .execute("CREATE TABLE mysql.local_meta(user INT, host INT)")
        .unwrap();
    let prepared = engine
        .prepare_execution(&mut session, probe, None, &[])
        .unwrap()
        .unwrap();
    assert_eq!(prepared.cost, None);
    assert_eq!(prepared.ticket.priority, Priority::High);
    assert_eq!(
        rows_of(engine.execute(probe).unwrap()).len(),
        rows.len() + 2
    );
    let memory = engine
        .prepare_execution(&mut session, "SHOW WB MEMORY", None, &[])
        .unwrap()
        .unwrap();
    assert_eq!(memory.ticket.priority, Priority::High);
}

#[test]
fn workload_derived_text_reuses_syntax_with_conservative_admission() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    e.execute("CREATE TABLE history(id INT PRIMARY KEY, cat INT, v INT, KEY ix(cat,v))")
        .unwrap();
    e.execute("INSERT INTO history VALUES (1,1,7),(2,1,9)")
        .unwrap();
    let sql="SELECT id FROM history a, (SELECT MAX(v) AS peak FROM history WHERE cat=1) d WHERE a.cat=1 AND a.v=d.peak";
    let first = e
        .prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    let again = e
        .try_prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    for ticket in [first, again] {
        assert!(ticket.cost.is_none());
        assert_eq!(ticket.fallback, Some("complete_cost_unavailable"));
        assert_eq!(ticket.ticket.priority, workload::config().classify(None));
        assert!(!ticket.ticket.bypass);
        assert!(ticket.select.is_none());
        assert!(ticket.original_source.lock().is_some());
    }
    e.execute("ALTER TABLE history DROP INDEX ix, ADD UNIQUE KEY uq(cat,v)")
        .unwrap();
    let endpoint = e
        .try_prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    assert!(endpoint.cost.is_some());
    assert!(endpoint.fallback.is_none());
    assert!(!endpoint.ticket.bypass);
    assert!(session.current_txn.is_none());
}

#[test]
fn workload_derived_text_rebinds_independent_string_slots() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut ctx = SessionContext::default();
    e.execute(
        "CREATE TABLE readings (id INT PRIMARY KEY, k VARCHAR(8), rev INT, UNIQUE KEY uq(k, rev))",
    )
    .unwrap();
    let q="SELECT id FROM readings a, (SELECT MAX(rev) AS last_rev FROM readings WHERE k='west') d WHERE a.k='west' AND a.rev=d.last_rev";
    e.prepare_execution(&mut ctx, q, None, &[])
        .unwrap()
        .unwrap();
    for sql in [q.replace("west", "east"), q.replacen("west", "east", 1)] {
        let ticket = e
            .try_prepare_execution(&mut ctx, &sql, None, &[])
            .unwrap()
            .unwrap();
        let source = ticket.original_source.lock();
        assert_eq!(
            source.as_deref(),
            Some(&crate::parser::parse_statement(&sql).unwrap())
        );
    }
    // An extra predicate, an escape or a different literal domain must
    // never inherit the previous admission's syntax.
    for sql in [
        q.replace("west", "e' s"),
        q.replace("west", "e\\st"),
        q.replace("'west'", "12"),
        format!("{q} AND a.id=7"),
    ] {
        assert!(e
            .try_prepare_execution(&mut ctx, &sql, None, &[])
            .unwrap()
            .is_none());
    }
}

#[test]
fn workload_nested_derived_join_reuses_only_syntax_and_checks_live_tables() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine
        .execute("CREATE TABLE driver(k INT, label VARCHAR(8))")
        .unwrap();
    engine
        .execute("CREATE TABLE detail(k INT, tag INT)")
        .unwrap();
    engine
        .execute("INSERT INTO driver VALUES (1,'west'),(2,NULL),(3,'east')")
        .unwrap();
    engine
        .execute("INSERT INTO detail VALUES (1,1),(1,1),(2,1),(3,NULL)")
        .unwrap();
    let sql = "SELECT COUNT(*) FROM (SELECT d.k, v.tag FROM driver d
        LEFT JOIN (SELECT * FROM detail WHERE tag=1) v ON d.k=v.k
        WHERE d.label LIKE '%es%' ORDER BY d.k) x";
    let first = engine
        .prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    let again = engine
        .try_prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .expect("cached nested join needs no second planning job");
    for ticket in [first, again] {
        assert!(ticket.cost.is_none());
        assert_eq!(ticket.fallback, Some("complete_cost_unavailable"));
        assert_eq!(ticket.ticket.priority, workload::config().classify(None));
        assert!(!ticket.ticket.bypass);
        assert!(ticket.select.is_none());
        let source = ticket.original_source.lock();
        assert_eq!(
            source.as_deref(),
            Some(&crate::parser::parse_statement(sql).unwrap())
        );
    }
    let bound_sql = sql.replace("'%es%'", "?");
    let parsed = engine.prepare_cached(&mut session, &bound_sql, 1).unwrap();
    for pattern in [Value::String("%as%".into()), Value::Null] {
        let ticket = engine
            .try_prepare_execution(&mut session, &bound_sql, Some(&parsed), &[pattern])
            .unwrap()
            .expect("prepared join should not need a second planning job");
        assert!(ticket.original_source.lock().is_none());
        assert!(ticket.select.is_none());
        assert!(ticket.cost.is_none());
    }
    // An inner locking clause cannot inherit the read-only shortcut.
    let locked = sql.replace("tag=1)", "tag=1 FOR UPDATE)");
    let parsed = Arc::new(parse_statement(&locked).unwrap());
    assert!(engine
        .try_prepare_execution(&mut session, &locked, Some(&parsed), &[])
        .unwrap()
        .is_none());
    assert_eq!(
        rows_of(engine.execute(sql).unwrap()),
        vec![vec![Value::Int(2)]]
    );
    engine.execute("DELETE FROM detail").unwrap();
    assert_eq!(
        rows_of(engine.execute(sql).unwrap()),
        vec![vec![Value::Int(1)]]
    );
    engine
        .execute("ALTER TABLE detail DROP COLUMN tag")
        .unwrap();
    assert_eq!(engine.execute(sql).unwrap_err().code(), 1054);
}

#[test]
fn workload_join_text_preserves_filter_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut ctx = SessionContext::default();
    e.execute("CREATE TABLE labels(id INT, name VARCHAR(32))")
        .unwrap();
    let sql = "SELECT COUNT(1) FROM (SELECT a.id, b.name FROM labels a
      LEFT JOIN (SELECT * FROM labels WHERE id=3) b ON a.id=b.id
      WHERE a.name LIKE '%es%' OR b.name LIKE '%north%') r";
    e.prepare_execution(&mut ctx, sql, None, &[])
        .unwrap()
        .unwrap();
    let memo = ctx.derived_text.clone().expect("parser-proven search");
    let bits = crate::engine::api::parse_temporal_sql_mode_bits(&ctx.sql_mode);
    let next = sql.replace("%es%", "%新%").replace("%north%", "%a_b%");
    let (template, values, shape) = memo.join_binding(&next, bits).unwrap();
    assert_eq!(
        values,
        [Value::String("%新%".into()), Value::String("%a_b%".into())]
    );
    assert_eq!(*template, parse_statement(&shape).unwrap());
    let ticket = e
        .try_prepare_execution(&mut ctx, &next, None, &[])
        .unwrap()
        .unwrap();
    // A template is not an exact source. Ordinary dispatch must parse
    // the original SQL if the protocol does not take the bound path.
    assert!(ticket.original_source.lock().is_none());
    assert!(ticket.select.is_none());
    ctx.workload = Some(ticket);
    let parsed = e.parse_cached_statement(&ctx, &next).unwrap();
    assert_eq!(parsed.as_ref(), &parse_statement(&next).unwrap());
    assert!(memo.join_binding(sql, bits ^ 1).is_none());
    for other in [
        sql.replace("%es%", "es%"),
        sql.replace("%es%", "%e''s%"),
        sql.replace("%es%", "%e\\s%"),
        sql.replace("id=3", "id=4"),
        sql.replace("%es%", "%' OR 1=1 OR 'x"),
    ] {
        assert!(memo.join_binding(&other, bits).is_none(), "{other}");
    }
}

#[test]
fn interleaved_derived_text_recovers_each_parser_checked_template() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut ctx = SessionContext::default();
    engine
        .execute("CREATE TABLE items(k INT, label VARCHAR(40))")
        .unwrap();
    engine
        .execute("CREATE TABLE labels(k INT, kind INT)")
        .unwrap();
    let page="SELECT i.k FROM items i JOIN (SELECT k FROM labels WHERE kind=1) d ON i.k=d.k WHERE !ISNULL(i.label) AND i.label LIKE '%abc%'";
    let count = format!("SELECT COUNT(*) FROM ({page}) q");
    let mode = crate::engine::api::parse_temporal_sql_mode_bits(&ctx.sql_mode);
    let mut sources = Vec::new();
    for sql in [page, count.as_str()] {
        engine
            .prepare_execution(&mut ctx, sql, None, &[])
            .unwrap()
            .unwrap();
        sources.push(
            ctx.derived_text
                .as_ref()
                .unwrap()
                .join_binding(sql, mode)
                .unwrap()
                .0,
        );
    }
    assert!(!Arc::ptr_eq(&sources[0], &sources[1]));
    let mut other = SessionContext::default();
    for pattern in ["%中文%", "%new!", "%abc%"] {
        for (sql, expected) in [page, count.as_str()].into_iter().zip(&sources) {
            let query = sql.replace("%abc%", pattern);
            engine
                .try_prepare_execution(&mut other, &query, None, &[])
                .unwrap()
                .expect("each template should support conservative admission");
            let (source, values, _) = other
                .derived_text
                .as_ref()
                .unwrap()
                .join_binding(&query, mode)
                .unwrap();
            assert!(Arc::ptr_eq(&source, expected));
            assert_eq!(values, vec![Value::String(pattern.into())]);
        }
    }
}

#[test]
fn workload_wildcard_locking_points_preserve_the_key_proof() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE slots (region VARCHAR(30), code VARCHAR(16), v INT, PRIMARY KEY(region,code))").unwrap();
    let mut session = SessionContext::default();
    for sql in [
        "SELECT * FROM slots WHERE region=? AND code=? FOR UPDATE",
        "SELECT s.* FROM slots s WHERE code=? AND region=? FOR UPDATE",
    ] {
        let parsed = engine.prepare_cached(&mut session, sql, 2).unwrap();
        let prepared = engine
            .prepare_execution(
                &mut session,
                sql,
                Some(&parsed),
                &[Value::String("a".into()), Value::String("b".into())],
            )
            .unwrap()
            .unwrap();
        assert_eq!(prepared.ticket.priority, Priority::High, "{sql}");
        assert!(prepared.cost.is_some());
    }
    for (predicate, costed) in [
        ("region='r' AND code='c'", true),
        ("region='r'", false),
        ("region='r' AND code='c' AND v>1", false),
        ("region='r' AND code=1", false),
    ] {
        let rows = rows_of(
            engine
                .execute(&format!(
                    "EXPLAIN FORMAT=JSON SELECT * FROM slots WHERE {predicate} FOR UPDATE"
                ))
                .unwrap(),
        );
        let Value::String(json) = &rows[0][0] else {
            panic!("expected JSON")
        };
        let plan: serde_json::Value = serde_json::from_str(json).unwrap();
        let workload = &plan["query_block"]["workload"];
        assert_eq!(workload["priority"], "HIGH", "{predicate}");
        assert_eq!(
            workload["estimated_cost"].is_number(),
            costed,
            "{predicate}"
        );
        assert_eq!(workload["fallback_reason"].is_null(), costed, "{predicate}");
    }
}

#[test]
fn workload_parsed_lock_wait_lends_the_protocol_permit() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = Arc::new(open_test_engine(dir.path()));
    let mut owner = SessionContext {
        connection_id: 6101,
        ..Default::default()
    };
    for sql in [
        "CREATE TABLE jobs(id INT PRIMARY KEY, v INT)",
        "INSERT INTO jobs VALUES (1,4),(2,5)",
        "BEGIN",
        "SELECT * FROM jobs WHERE id=1 FOR UPDATE",
    ] {
        engine.execute_with_session(&mut owner, sql).unwrap();
    }
    // Only NORMAL and LOW lend their class slot while waiting on a lock.
    let sql = "SELECT v FROM jobs WHERE id=1 FOR UPDATE";
    engine
        .execute(
            "SET GLOBAL workload_high_cost_limit=0, GLOBAL workload_normal_cost_limit=0.000001",
        )
        .unwrap();
    let mut session = SessionContext {
        connection_id: 6102,
        ..Default::default()
    };
    let execution = engine
        .prepare_execution(&mut session, sql, None, &[])
        .unwrap()
        .unwrap();
    engine.execute("SET GLOBAL wb_workload_high_cost_limit=DEFAULT, GLOBAL workload_normal_cost_limit=DEFAULT").unwrap();
    assert!(execution.cost.is_some());
    assert_eq!(execution.ticket.priority, Priority::Low);
    let active = || workload::global().status(Priority::Low).active;
    let before = active();
    // The adapter owns the permit outside the executor's dispatch scope.
    let permit = execution.ticket.acquire_sync(|| Ok(())).unwrap().unwrap();
    session.workload = Some(execution);
    session.workload_external = true;
    let other = Arc::clone(&engine);
    let worker = std::thread::spawn(move || {
        let stmt = Arc::new(parse_statement("SELECT v FROM jobs WHERE id=? FOR UPDATE").unwrap());
        other.execute_parsed_with_params(
            &mut session,
            sql,
            stmt,
            vec![Value::Int(1)],
            Arc::from("SELECT v FROM jobs WHERE id=? FOR UPDATE"),
        )
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut lent = false;
    while !worker.is_finished() && Instant::now() < deadline {
        if !engine.db_for_tests().data_lock_wait_snapshot().is_empty() && active() == before {
            lent = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    engine.execute_with_session(&mut owner, "ROLLBACK").unwrap();
    let response = worker.join().unwrap().unwrap();
    assert!(lent, "adapter permit remained charged during the row wait");
    assert_eq!(rows_of(response), vec![vec![Value::Int(4)]]);
    assert_eq!(active(), before + 1);
    drop(permit);
    assert_eq!(active(), before);
}

#[test]
fn dynamic_cost_thresholds_reclassify_new_tickets_on_the_same_plan() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE wl_cost(id INT PRIMARY KEY, v INT)")
        .unwrap();
    let mut session = SessionContext::default();
    let sql = "SELECT v FROM wl_cost WHERE id=?";
    let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let first = engine
        .prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .unwrap();
    let cost = first.cost.unwrap();
    assert!(cost > 0.0);
    let original = first.ticket.priority;
    for (high, normal, expected) in [
        (cost, cost * 2.0, Priority::High),
        (0.0, cost, Priority::Normal),
        (0.0, cost / 2.0, Priority::Low),
    ] {
        engine.execute(&format!(
            "SET GLOBAL workload_high_cost_limit='{high}', GLOBAL wb_workload_normal_cost_limit='{normal}'"
        )).unwrap();
        let next = engine
            .try_prepare_execution(&mut session, sql, Some(&parsed), &[Value::Int(1)])
            .unwrap()
            .unwrap();
        assert_eq!(next.ticket.priority, expected);
        assert_eq!(first.ticket.priority, original);
        assert!(Arc::ptr_eq(
            &first.select.as_ref().unwrap().compiled,
            &next.select.as_ref().unwrap().compiled
        ));
    }
    engine.execute("SET GLOBAL wb_workload_high_cost_limit=DEFAULT, GLOBAL workload_normal_cost_limit=DEFAULT").unwrap();
}

#[test]
fn phase4_sql_execute_routes_provider_waits_off_cpu_admission() {
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (body, external) in [
        ("SELECT HTTP_GET(?)", true),
        ("SELECT AI_GENERATE(?,?)", true),
        ("SELECT 42", false),
    ] {
        engine
            .execute_with_session(&mut session, &format!("PREPARE ex FROM '{body}'"))
            .unwrap();
        let ticket = engine
            .prepare_execution(&mut session, "EXECUTE ex", None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(ticket.ticket.external_io, external, "{body}");
        engine
            .execute_with_session(&mut session, "DEALLOCATE PREPARE ex")
            .unwrap();
    }
}

#[test]
fn workload_database_listing_only_prices_plain_and_like_forms() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine.execute("CREATE DATABASE listed_example").unwrap();
    for (sql, estimated) in [
        ("SHOW DATABASES", true),
        ("SHOW DATABASES LIKE 'listed%'", true),
        ("SHOW DATABASES WHERE `Database` = 'listed_example'", false),
    ] {
        let prepared = engine
            .prepare_execution(&mut session, sql, None, &[])
            .unwrap()
            .unwrap();
        assert_eq!(prepared.cost.is_some(), estimated, "{sql}");
        assert_eq!(prepared.ticket.priority, Priority::High, "{sql}");
        let rows = rows_of(engine.execute(sql).unwrap());
        assert!(rows
            .iter()
            .any(|r| r[0].to_display_string() == "listed_example"));
    }
}
