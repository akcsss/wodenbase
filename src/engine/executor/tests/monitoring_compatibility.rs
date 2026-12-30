use super::*;

fn fixture() -> tempfile::TempDir {
    let base = std::path::Path::new("/tmp/mydb/monitoring-adaptation");
    std::fs::create_dir_all(base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

fn rows(engine: &StorageQueryEngine, session: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    match engine
        .execute_with_session(session, sql)
        .unwrap()
        .materialize()
        .unwrap()
    {
        QueryResponse::ResultSet(result) => result.rows,
        other => panic!("expected rows for {sql}: {other:?}"),
    }
}

#[test]
fn monitoring_commented_status_keeps_storage_context() {
    let dir = fixture();
    let engine = open_test_engine_with_buffer_pool_pages(dir.path(), 128);
    let mut session = SessionContext::default();
    for sql in [
        "SHOW GLOBAL STATUS",
        "SHOW /*!50000 GLOBAL*/ STATUS",
        "SHOW GLOBAL /*!50000 STATUS */",
        "/*!50000 SHOW GLOBAL STATUS */",
        "SHOW /*!99999 GLOBAL*/ STATUS",
        "SHOW /* ordinary */ GLOBAL STATUS",
        "/* leading */ /*!80046 SHOW GLOBAL STATUS */",
        "SHOW/**/GLOBAL/**/STATUS",
        "SHOW -- scope follows\n GLOBAL STATUS",
        "SHOW GLOBAL STATUS /* trailing */",
    ] {
        let values: std::collections::BTreeMap<_, _> = rows(&engine, &mut session, sql)
            .into_iter()
            .map(|row| (row[0].to_display_string(), row[1].to_display_string()))
            .collect();
        assert!(
            values.contains_key("Uptime"),
            "missing runtime counters for {sql}: {values:?}"
        );
        assert_eq!(
            values
                .get("Innodb_buffer_pool_pages_total")
                .map(String::as_str),
            Some("128"),
            "{sql}"
        );
    }
}

#[test]
fn monitoring_unknown_information_schema_tables_use_mysql_error() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SELECT * FROM information_schema.replica_host_status",
        "SELECT SERVER_ID FROM INFORMATION_SCHEMA.REPLICA_HOST_STATUS",
        "DESCRIBE information_schema.missing_monitor_table",
    ] {
        let error = engine.execute_with_session(&mut session, sql).unwrap_err();
        assert_eq!(error.code(), 1109, "{sql}: {error}");
    }
    assert_eq!(
        engine
            .execute_with_session(&mut session, "SELECT * FROM missing_monitor_table")
            .unwrap_err()
            .code(),
        1146
    );
    assert_eq!(
        engine
            .execute_with_session(&mut session, "SELECT * FROM information_schema.TABLESPACES")
            .unwrap_err()
            .code(),
        1235
    );
}

#[test]
fn monitoring_sql_prepare_commands_have_distinct_live_counters() {
    use crate::engine::status_counters::{classify_query_com, ComKind, SessionStatus};
    let status = SessionStatus::new_untracked();
    for (sql, kind, name) in [
        (
            "PREPARE s FROM 'SELECT 1'",
            ComKind::PrepareSql,
            "Com_prepare_sql",
        ),
        ("EXECUTE s", ComKind::ExecuteSql, "Com_execute_sql"),
        (
            "DEALLOCATE PREPARE s",
            ComKind::DeallocSql,
            "Com_dealloc_sql",
        ),
    ] {
        assert_eq!(classify_query_com(sql), Some(kind));
        status.record_com(kind);
        assert_eq!(status.snapshot().com_counter_by_name(name), Some(1));
    }
    assert_eq!(
        status.snapshot().com_counter_by_name("Com_stmt_prepare"),
        Some(0)
    );
    assert_eq!(
        status.snapshot().com_counter_by_name("Com_stmt_execute"),
        Some(0)
    );
}

#[test]
fn monitoring_statement_sort_temporary_and_cpu_measurements_are_real() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE mon_sort(id INT PRIMARY KEY,v INT,note VARCHAR(20))",
        "INSERT INTO mon_sort VALUES(1,2,'b'),(2,1,'a'),(3,NULL,NULL),(4,1,'c')",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let result = rows(
        &engine,
        &mut session,
        "SELECT id,note FROM mon_sort ORDER BY note DESC,id",
    );
    assert_eq!(result.len(), 4);
    let summary = rows(&engine, &mut session, "SELECT SUM_SORT_ROWS,SUM_SORT_SCAN,SUM_CPU_TIME FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE 'SELECT%mon_sort%ORDER BY%'");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0][0].to_display_string(), "4");
    assert_eq!(summary[0][1].to_display_string(), "1");
    #[cfg(unix)]
    assert!(summary[0][2].to_display_string().parse::<u64>().unwrap() > 0);
    let status = rows(&engine, &mut session, "SHOW GLOBAL STATUS LIKE 'Sort_rows'");
    assert!(status[0][1].to_display_string().parse::<u64>().unwrap() >= 4);
    let joined = rows(
        &engine,
        &mut session,
        "SELECT a.id,b.id FROM mon_sort a JOIN mon_sort b ON a.note=b.note",
    );
    assert_eq!(joined.len(), 3, "NULL join keys must not match");
    let join_work=rows(&engine,&mut session,"SELECT SUM_SELECT_FULL_JOIN FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'SELECT%mon_sort%JOIN%'");
    assert_eq!(join_work.len(), 1);
    assert!(
        join_work[0][0].to_display_string().parse::<u64>().unwrap() > 0,
        "{join_work:?}"
    );
    let result = rows(&engine, &mut session, "WITH RECURSIVE mon_seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM mon_seq WHERE n<3) SELECT SUM(n) FROM mon_seq");
    assert_eq!(result[0][0].to_display_string(), "6");
    let summary = rows(&engine, &mut session, "SELECT SUM_CREATED_TMP_TABLES,MAX_CONTROLLED_MEMORY,MAX_TOTAL_MEMORY FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE 'WITH RECURSIVE%mon_seq%'");
    assert_eq!(summary.len(), 1);
    let temporary = summary[0][0].to_display_string().parse::<u64>().unwrap();
    let controlled = summary[0][1].to_display_string().parse::<u64>().unwrap();
    let total = summary[0][2].to_display_string().parse::<u64>().unwrap();
    assert!(
        temporary > 0,
        "recursive relation materialization must be measured"
    );
    assert!(
        total > 0 && total >= controlled,
        "invalid memory peaks: {summary:?}"
    );
}

#[test]
fn monitoring_buffer_capacity_uses_live_storage_and_real_budgeted_resize() {
    let dir = fixture();
    let engine = open_test_engine_with_buffer_pool_pages(dir.path(), 128);
    let mut session = SessionContext::default();
    let page_size = rows(
        &engine,
        &mut session,
        "SHOW GLOBAL STATUS LIKE 'Innodb_page_size'",
    );
    assert_eq!(
        page_size[0][1].to_display_string(),
        crate::storage::PAGE_SIZE.to_string()
    );
    assert_eq!(
        rows(&engine, &mut session, "SELECT @@innodb_page_size")[0][0].to_display_string(),
        page_size[0][1].to_display_string()
    );

    let expected = (128 * crate::storage::PAGE_SIZE).to_string();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT @@GLOBAL.innodb_buffer_pool_size"
        )[0][0]
            .to_display_string(),
        expected
    );
    for sql in [
        "SHOW GLOBAL VARIABLES LIKE 'innodb_buffer_pool_size'",
        "SHOW /*!40100 GLOBAL*/ VARIABLES LIKE 'innodb_buffer_pool_size'",
        "SELECT VARIABLE_NAME,VARIABLE_VALUE FROM performance_schema.global_variables WHERE VARIABLE_NAME='innodb_buffer_pool_size'",
    ] {
        assert_eq!(rows(&engine, &mut session, sql)[0][1].to_display_string(), expected, "{sql}");
    }
    engine
        .execute_with_session(&mut session, "SET GLOBAL innodb_buffer_pool_size=4194304")
        .unwrap();
    assert_eq!(engine.db.buffer_pool_pages(), 256);
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT @@GLOBAL.innodb_buffer_pool_size"
        )[0][0]
            .to_display_string(),
        "4194304"
    );
    for invalid in [0, 16385] {
        let error = engine
            .execute_with_session(
                &mut session,
                &format!("SET GLOBAL innodb_buffer_pool_size={invalid}"),
            )
            .unwrap_err();
        assert_eq!(error.code(), 1231);
        assert_eq!(engine.db.buffer_pool_pages(), 256);
    }
    engine
        .execute_with_session(&mut session, "SET GLOBAL wb_buffer_pool_pages=384")
        .unwrap();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT @@GLOBAL.innodb_buffer_pool_size"
        )[0][0]
            .to_display_string(),
        "6291456"
    );
}

#[test]
fn monitoring_dml_rows_examined_covers_point_scan_and_insert_select() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for table in [
        "mon_update_point",
        "mon_update_scan",
        "mon_delete_point",
        "mon_delete_scan",
        "mon_insert_source",
        "mon_insert_dest",
    ] {
        engine
            .execute_with_session(
                &mut session,
                &format!(
                    "CREATE TABLE {table}(id INT PRIMARY KEY,v INT,note VARCHAR(20),INDEX(v))"
                ),
            )
            .unwrap();
        if table != "mon_insert_dest" {
            engine
                .execute_with_session(
                    &mut session,
                    &format!("INSERT INTO {table} VALUES(1,1,'one'),(2,2,'two'),(3,3,NULL)"),
                )
                .unwrap();
        }
    }
    for (sql, examined) in [
        ("UPDATE mon_update_point SET v=v+1 WHERE id=1", 1),
        ("UPDATE mon_update_scan SET v=v+1 WHERE note IS NOT NULL", 3),
        ("DELETE FROM mon_delete_point WHERE id=1", 1),
        ("DELETE FROM mon_delete_scan WHERE note IS NOT NULL", 3),
        (
            "INSERT INTO mon_insert_dest SELECT * FROM mon_insert_source WHERE v>1",
            2,
        ),
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
        let table = sql
            .split_whitespace()
            .find(|word| word.starts_with("mon_"))
            .unwrap();
        let summary = rows(&engine, &mut session, &format!("SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE '%{table}%' AND DIGEST_TEXT LIKE '{}%'", sql.split_whitespace().next().unwrap()));
        assert_eq!(summary.len(), 1, "{sql}: {summary:?}");
        assert_eq!(
            summary[0][0].to_display_string(),
            examined.to_string(),
            "{sql}"
        );
    }
}

fn enable_slow_file(
    engine: &StorageQueryEngine,
    session: &mut SessionContext,
    path: &std::path::Path,
) {
    for sql in [
        format!("SET GLOBAL slow_query_log_file='{}'", path.display()),
        "SET GLOBAL log_output='FILE'".to_owned(),
        "SET GLOBAL slow_query_log=ON".to_owned(),
        "SET SESSION long_query_time=0".to_owned(),
    ] {
        engine.execute_with_session(session, &sql).unwrap();
    }
}

#[test]
fn monitoring_slow_file_has_parseable_mysql_time_and_seconds() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let path = dir.path().join("slow.log");
    enable_slow_file(&engine, &mut session, &path);
    rows(&engine, &mut session, "SELECT 'monitor; value',NULL");
    let log = std::fs::read_to_string(path).unwrap();
    let mut events = 0;
    for line in log.lines() {
        if let Some(timestamp) = line.strip_prefix("# Time: ") {
            let parsed = chrono::DateTime::parse_from_rfc3339(timestamp).unwrap();
            assert!(parsed.timestamp() > 0);
            events += 1;
        }
        if let Some(metrics) = line.strip_prefix("# Query_time: ") {
            let values = metrics.split_whitespace().collect::<Vec<_>>();
            assert!(values[0].parse::<f64>().unwrap().is_finite());
            assert_eq!(values[1], "Lock_time:");
            assert!(values[2].parse::<f64>().unwrap().is_finite());
        }
    }
    assert!(events > 0);
    assert!(log.contains("monitor; value"));
}

#[test]
fn monitoring_slow_log_observes_real_row_lock_waits() {
    let dir = fixture();
    let engine = Arc::new(open_test_engine(dir.path()));
    let mut owner = SessionContext::default();
    owner.connection_id = 101;
    let path = dir.path().join("slow-lock.log");
    enable_slow_file(&engine, &mut owner, &path);
    for sql in [
        "CREATE TABLE mon_lock(id INT PRIMARY KEY,v INT)",
        "INSERT INTO mon_lock VALUES(1,1)",
        "BEGIN",
        "UPDATE mon_lock SET v=v+1 WHERE id=1",
    ] {
        engine.execute_with_session(&mut owner, sql).unwrap();
    }
    let waiter_engine = Arc::clone(&engine);
    let waiter = std::thread::spawn(move || {
        let mut session = SessionContext::default();
        session.connection_id = 102;
        waiter_engine
            .execute_with_session(&mut session, "SET SESSION long_query_time=0")
            .unwrap();
        waiter_engine
            .execute_with_session(&mut session, "UPDATE mon_lock SET v=v+1 WHERE id=1")
            .unwrap();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.db.mysql_status().active_lock_waits == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let observed = engine.db.mysql_status().active_lock_waits > 0;
    std::thread::sleep(Duration::from_millis(10));
    engine.execute_with_session(&mut owner, "ROLLBACK").unwrap();
    waiter.join().unwrap();
    assert!(observed, "the fixture must create a real storage lock wait");
    let log = std::fs::read_to_string(path).unwrap();
    let lock_times = log
        .lines()
        .filter_map(|line| {
            let (_, metrics) = line.split_once(" Lock_time: ")?;
            Some(
                metrics
                    .split_whitespace()
                    .next()
                    .unwrap()
                    .parse::<f64>()
                    .unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        lock_times.iter().any(|value| *value > 0.0),
        "lost lock wait in slow log: {log}"
    );
}

#[test]
fn monitoring_dml_ranges_partitions_nulls_and_rollback_are_counted() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (name,partition) in [("mon_range_update",""),("mon_range_delete",""),("mon_partition_update"," PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN(3),PARTITION p1 VALUES LESS THAN MAXVALUE)"),("mon_partition_delete"," PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN(3),PARTITION p1 VALUES LESS THAN MAXVALUE)")] {
        engine.execute_with_session(&mut session,&format!("CREATE TABLE {name}(id INT PRIMARY KEY,v INT,note VARCHAR(20),INDEX(v)){partition}")).unwrap();
        engine.execute_with_session(&mut session,&format!("INSERT INTO {name} VALUES(1,1,'a'),(2,2,'b'),(3,3,NULL),(4,4,'d')")).unwrap();
    }
    for (sql, table, expected) in [
        (
            "UPDATE mon_range_update SET note='range' WHERE v BETWEEN 2 AND 3",
            "mon_range_update",
            2,
        ),
        (
            "DELETE FROM mon_range_delete WHERE v BETWEEN 2 AND 3",
            "mon_range_delete",
            2,
        ),
        (
            "UPDATE mon_partition_update SET v=v+1 WHERE note IS NOT NULL",
            "mon_partition_update",
            4,
        ),
        (
            "DELETE FROM mon_partition_delete WHERE note IS NULL",
            "mon_partition_delete",
            4,
        ),
    ] {
        engine.execute_with_session(&mut session, "BEGIN").unwrap();
        engine.execute_with_session(&mut session, sql).unwrap();
        engine
            .execute_with_session(&mut session, "ROLLBACK")
            .unwrap();
        let metric=rows(&engine,&mut session,&format!("SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE '{}%{table}%'",sql.split_whitespace().next().unwrap()));
        assert_eq!(metric.len(), 1, "{sql}: {metric:?}");
        assert_eq!(
            metric[0][0].to_display_string(),
            expected.to_string(),
            "{sql}"
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                &format!("SELECT COUNT(*) FROM {table}")
            )[0][0]
                .to_display_string(),
            "4"
        );
    }
}

#[test]
fn monitoring_native_io_and_sys_producers_follow_real_activity_and_controls() {
    let dir = fixture();
    let engine = open_test_engine_with_buffer_pool_pages(dir.path(), 64);
    let mut session = SessionContext::default();
    for sql in [
        "UPDATE performance_schema.setup_instruments SET ENABLED='YES',TIMED='YES' WHERE NAME IN ('wait/io/table/sql/handler','wait/lock/table/sql/handler','wait/io/file/innodb/innodb_data_file')",
        "CREATE TABLE mon_io(id INT PRIMARY KEY,v INT,note VARCHAR(20),INDEX(v))",
        "INSERT INTO mon_io VALUES(1,1,'a'),(2,2,'b'),(3,3,NULL),(4,4,'d')",
        "UPDATE mon_io SET note='changed' WHERE v BETWEEN 2 AND 3",
    ] {engine.execute_with_session(&mut session,sql).unwrap();}
    rows(
        &engine,
        &mut session,
        "SELECT * FROM mon_io WHERE note IS NOT NULL ORDER BY note",
    );
    rows(
        &engine,
        &mut session,
        "SELECT * FROM mon_io FORCE INDEX(v) WHERE v BETWEEN 1 AND 3",
    );
    let metric=rows(&engine,&mut session,"SELECT COUNT_FETCH,COUNT_INSERT,COUNT_UPDATE,SUM_TIMER_WAIT,MIN_TIMER_WAIT,AVG_TIMER_WAIT,MAX_TIMER_WAIT FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_SCHEMA='test' AND OBJECT_NAME='mon_io'");
    assert_eq!(metric.len(), 1);
    let numbers: Vec<u64> = metric[0]
        .iter()
        .map(|v| v.to_display_string().parse().unwrap())
        .collect();
    assert!(numbers[..4].iter().all(|v| *v > 0), "{metric:?}");
    assert!(
        numbers[4] <= numbers[5] && numbers[5] <= numbers[6],
        "{metric:?}"
    );
    for sql in [
        "SELECT * FROM performance_schema.table_io_waits_summary_by_index_usage WHERE OBJECT_NAME='mon_io'",
        "SELECT * FROM performance_schema.table_lock_waits_summary_by_table WHERE OBJECT_NAME='mon_io'",
        "SELECT * FROM sys.x$schema_table_statistics WHERE table_name='mon_io'",
        "SELECT * FROM sys.x$schema_index_statistics WHERE table_name='mon_io'",
        "SELECT * FROM sys.x$user_summary WHERE user='root'",
        "SELECT * FROM sys.x$user_summary_by_statement_latency WHERE user='root'",
    ] {assert!(!rows(&engine,&mut session,sql).is_empty(),"{sql}");}
    let table = engine.db.table("test.mon_io").unwrap();
    let txn = engine.db.begin_txn().unwrap();
    for mode in [
        crate::storage::TableLockMode::IntentShared,
        crate::storage::TableLockMode::Shared,
        crate::storage::TableLockMode::IntentExclusive,
        crate::storage::TableLockMode::Exclusive,
    ] {
        engine
            .db
            .acquire_table_lock_sharded(txn.txn_id, table.id, mode)
            .unwrap();
    }
    engine.db.rollback_txn(txn.txn_id).unwrap();
    let locks=rows(&engine,&mut session,"SELECT COUNT_STAR,COUNT_READ,COUNT_WRITE,COUNT_READ_NORMAL,COUNT_READ_WITH_SHARED_LOCKS,COUNT_WRITE_ALLOW_WRITE,COUNT_WRITE_NORMAL FROM performance_schema.table_lock_waits_summary_by_table WHERE OBJECT_NAME='mon_io'");
    let values: Vec<u64> = locks[0]
        .iter()
        .map(|v| v.to_display_string().parse().unwrap())
        .collect();
    assert_eq!(values[0], values[1] + values[2]);
    assert_eq!(values[1], values[3] + values[4]);
    assert_eq!(values[2], values[5] + values[6]);
    assert!(values[3..].iter().all(|count| *count > 0), "{locks:?}");
    let row_counts=rows(&engine,&mut session,"SELECT rows_inserted,rows_updated,rows_fetched FROM sys.x$schema_table_statistics WHERE table_name='mon_io'");
    assert_eq!(row_counts[0][0].to_display_string(), "4");
    assert_eq!(row_counts[0][1].to_display_string(), "2");
    assert!(row_counts[0][2].to_display_string().parse::<u64>().unwrap() >= 4);
    engine.execute_with_session(&mut session,"UPDATE performance_schema.setup_consumers SET ENABLED='NO' WHERE NAME='global_instrumentation'").unwrap();
    let paused=rows(&engine,&mut session,"SELECT COUNT_STAR FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'");
    rows(
        &engine,
        &mut session,
        "SELECT * FROM mon_io WHERE note IS NOT NULL",
    );
    assert_eq!(paused,rows(&engine,&mut session,"SELECT COUNT_STAR FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'"));
    engine.execute_with_session(&mut session,"UPDATE performance_schema.setup_consumers SET ENABLED='YES' WHERE NAME='global_instrumentation'").unwrap();
    // Disable the actual table, then exercise the warmed handle/cache.
    engine.execute_with_session(&mut session,"INSERT INTO performance_schema.setup_objects VALUES('TABLE','test','mon_io','NO','NO')").unwrap();
    let before=rows(&engine,&mut session,"SELECT COUNT_STAR FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'");
    rows(
        &engine,
        &mut session,
        "SELECT note FROM mon_io WHERE note IS NULL",
    );
    let after=rows(&engine,&mut session,"SELECT COUNT_STAR FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'");
    assert_eq!(before, after);
    engine
        .execute_with_session(
            &mut session,
            "TRUNCATE TABLE performance_schema.table_io_waits_summary_by_table",
        )
        .unwrap();
    let reset=rows(&engine,&mut session,"SELECT COUNT_STAR FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'");
    assert!(reset.iter().all(|row| row[0].to_display_string() == "0"));
    engine
        .execute_with_session(&mut session, "DROP TABLE mon_io")
        .unwrap();
    assert!(rows(&engine,&mut session,"SELECT * FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'").is_empty());
    for sql in [
        "UPDATE performance_schema.setup_objects SET ENABLED='YES',TIMED='YES' WHERE OBJECT_SCHEMA='test' AND OBJECT_NAME='mon_io'",
        "CREATE TABLE mon_io(id INT PRIMARY KEY,note VARCHAR(20))",
        "INSERT INTO mon_io VALUES(9,'new identity')",
        "RENAME TABLE mon_io TO mon_io_renamed",
    ] {engine.execute_with_session(&mut session,sql).unwrap();}
    rows(
        &engine,
        &mut session,
        "SELECT * FROM mon_io_renamed WHERE note IS NOT NULL",
    );
    assert!(rows(&engine,&mut session,"SELECT * FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io'").is_empty());
    let renamed=rows(&engine,&mut session,"SELECT COUNT_FETCH FROM performance_schema.table_io_waits_summary_by_table WHERE OBJECT_NAME='mon_io_renamed'");
    assert_eq!(renamed.len(), 1);
    assert!(renamed[0][0].to_display_string().parse::<u64>().unwrap() > 0);
}

#[test]
fn monitoring_engine_text_alias_reports_real_pinned_read_views() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let pin = engine
        .db
        .register_statement_snapshot(engine.db.visible_scn());
    let expected = engine.db.active_snapshot_count();
    let monitor = rows(&engine, &mut session, "SHOW ENGINE INNODB STATUS");
    let text = monitor[0][2].to_display_string();
    assert!(text.contains("Native workload admission"));
    assert!(
        text.contains(&format!("{expected} read views open inside InnoDB")),
        "{text}"
    );
    drop(pin);
    let native = rows(&engine, &mut session, "SHOW ENGINE WB STATUS");
    assert!(!native[0][2]
        .to_display_string()
        .contains("queries inside InnoDB"));
}

#[test]
fn review_file_event_totals_survive_instance_limit() {
    std::env::set_var("WB_PERFORMANCE_SCHEMA_MAX_FILE_INSTANCES", "0");
    let dir = fixture();
    let engine = open_relaxed_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "UPDATE performance_schema.setup_instruments SET ENABLED='YES',TIMED='YES' WHERE NAME='wait/io/file/innodb/innodb_data_file'",
        "CREATE TABLE mon_no_instances(id INT PRIMARY KEY,body VARCHAR(200))",
        "INSERT INTO mon_no_instances VALUES(1,REPEAT('a',150)),(2,REPEAT('b',150))",
    ] { engine.execute_with_session(&mut session,sql).unwrap(); }
    engine.db.checkpoint().unwrap();
    assert!(rows(
        &engine,
        &mut session,
        "SELECT * FROM performance_schema.file_summary_by_instance"
    )
    .is_empty());
    let totals = rows(&engine,&mut session,"SELECT COUNT_WRITE, SUM_NUMBER_OF_BYTES_WRITE FROM performance_schema.file_summary_by_event_name");
    assert_eq!(totals.len(), 1);
    assert!(totals[0][0].to_display_string().parse::<u64>().unwrap() > 0);
    assert!(
        totals[0][1].to_display_string().parse::<u64>().unwrap()
            >= crate::storage::PAGE_SIZE as u64
    );
    engine
        .execute_with_session(
            &mut session,
            "TRUNCATE TABLE performance_schema.file_summary_by_event_name",
        )
        .unwrap();
    assert!(rows(
        &engine,
        &mut session,
        "SELECT * FROM performance_schema.file_summary_by_event_name"
    )
    .is_empty());
}

#[test]
fn review_file_event_counts_concurrent_misses_and_respects_disabled_instrument() {
    let dir = fixture();
    let engine = open_relaxed_test_engine(dir.path());
    let mut session = SessionContext::default();
    let set = |session: &mut SessionContext, value: &str| {
        let sql = format!(
            "UPDATE performance_schema.setup_instruments SET ENABLED='{value}',TIMED='NO' \
             WHERE NAME='wait/io/file/innodb/innodb_data_file'"
        );
        engine.execute_with_session(session, &sql).unwrap();
    };
    set(&mut session, "YES");
    engine
        .execute_with_session(
            &mut session,
            "TRUNCATE TABLE performance_schema.file_summary_by_event_name",
        )
        .unwrap();
    std::thread::scope(|scope| {
        for _ in 0..12 {
            scope.spawn(|| {
                for _ in 0..1000 {
                    crate::engine::perf_io::Observation::file(None, 1).completed(42);
                }
            });
        }
    });
    set(&mut session, "NO");
    crate::engine::perf_io::Observation::file(None, 1).completed(100);
    let totals = rows(
        &engine,
        &mut session,
        "SELECT COUNT_WRITE, SUM_NUMBER_OF_BYTES_WRITE, SUM_TIMER_WRITE \
         FROM performance_schema.file_summary_by_event_name",
    );
    assert_eq!(totals.len(), 1);
    assert_eq!(totals[0][0].to_display_string(), "12000");
    assert_eq!(totals[0][1].to_display_string(), "504000");
    assert_eq!(totals[0][2].to_display_string(), "0");
}

#[test]
fn monitoring_file_io_reports_real_transfers_and_sys_byte_totals() {
    let dir = fixture();
    let engine = open_relaxed_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "UPDATE performance_schema.setup_instruments SET ENABLED='YES',TIMED='YES' WHERE NAME='wait/io/file/innodb/innodb_data_file'",
        "CREATE TABLE mon_file(id INT PRIMARY KEY,body VARCHAR(200))",
        "INSERT INTO mon_file VALUES(1,REPEAT('a',150)),(2,REPEAT('b',150)),(3,NULL)",
    ] {engine.execute_with_session(&mut session,sql).unwrap();}
    engine.db.checkpoint().unwrap();
    let transfers = rows(
        &engine,
        &mut session,
        "SELECT SUM(SUM_NUMBER_OF_BYTES_WRITE) FROM performance_schema.file_summary_by_instance",
    );
    assert!(
        transfers[0][0].to_display_string().parse::<u64>().unwrap()
            >= crate::storage::PAGE_SIZE as u64,
        "{transfers:?}"
    );
    let files = rows(
        &engine,
        &mut session,
        "SELECT total,total_read,total_written FROM sys.x$io_global_by_file_by_bytes",
    );
    assert!(!files.is_empty());
    for file in files {
        let values: Vec<u64> = file
            .iter()
            .map(|value| value.to_display_string().parse().unwrap())
            .collect();
        assert_eq!(
            values[0],
            values[1] + values[2],
            "byte totals cannot be handler call counts"
        );
    }
}

#[test]
fn monitoring_user_summary_counts_clients_and_normalizes_retired_hosts() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let registry = engine.session_registry();
    let _first = registry.register(
        101,
        "stats_user".into(),
        "127.0.0.1:51001".into(),
        "test".into(),
    );
    let _second = registry.register(
        102,
        "stats_user".into(),
        "127.0.0.1:51002".into(),
        "test".into(),
    );
    let _background = registry.register_background(
        "stats_user".into(),
        "127.0.0.1".into(),
        None,
        "Connect",
        crate::engine::session_registry::ProcessState::ReadingRelayLog,
        None,
    );
    let mut session = SessionContext::default();
    let sql="SELECT current_connections,total_connections,unique_hosts FROM sys.x$user_summary WHERE user='stats_user'";
    for (remove, expected) in [
        (None, [2, 2, 1]),
        (Some(101), [1, 2, 1]),
        (Some(102), [0, 2, 1]),
    ] {
        if let Some(id) = remove {
            registry.unregister(id);
        }
        let actual = rows(&engine, &mut session, sql);
        assert_eq!(actual.len(), 1);
        assert_eq!(
            actual[0],
            expected.into_iter().map(Value::UInt).collect::<Vec<_>>()
        );
    }
}

#[test]
fn monitoring_native_index_tracks_rename_and_reused_names() {
    let dir = fixture();
    let engine = open_test_engine_with_buffer_pool_pages(dir.path(), 64);
    let mut session = SessionContext::default();
    for (ddl, name, value) in [
        (
            "CREATE TABLE origin_idx(id INT PRIMARY KEY)",
            "origin_idx",
            1,
        ),
        ("RENAME TABLE origin_idx TO target_idx", "target_idx", 2),
        (
            "CREATE TABLE origin_idx(id INT PRIMARY KEY)",
            "origin_idx",
            3,
        ),
    ] {
        engine.execute_with_session(&mut session, ddl).unwrap();
        engine
            .execute_with_session(&mut session, &format!("INSERT INTO {name} VALUES({value})"))
            .unwrap();
        let found = rows(
            &engine,
            &mut session,
            &format!("SELECT id FROM {name} WHERE id={value}"),
        );
        assert_eq!(found.len(), 1);
        let observed = rows(&engine, &mut session, &format!(
            "SELECT COUNT_FETCH FROM performance_schema.table_io_waits_summary_by_index_usage WHERE OBJECT_SCHEMA='test' AND OBJECT_NAME='{name}' AND INDEX_NAME='PRIMARY' AND COUNT_FETCH>0"
        ));
        assert_eq!(observed.len(), 1, "{name}");
    }
}

#[test]
fn empty_in_subquery_dml_skips_target_scan() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE mon_src(k VARCHAR(64), grp INT, KEY(grp))",
        "CREATE TABLE mon_dst(id INT PRIMARY KEY, k VARCHAR(64), v INT)",
        "INSERT INTO mon_dst VALUES(1,'a',0),(2,'b',0),(3,NULL,0)",
        "INSERT INTO mon_src VALUES(NULL,1),('a',2),('a',2),(NULL,2)",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    for verb in ["UPDATE mon_dst SET v=1", "DELETE FROM mon_dst"] {
        for group in [0, 1] {
            let sql = format!("{verb} WHERE k IN (SELECT k FROM mon_src WHERE grp={group})");
            let response = engine.execute_with_session(&mut session, &sql).unwrap();
            assert!(matches!(
                response,
                QueryResponse::OkAffected { affected_rows: 0 }
            ));
            let summary = rows(&engine, &mut session, &format!(
                "SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE '{}%mon_dst%mon_src%'",
                verb.split_whitespace().next().unwrap()
            ));
            assert_eq!(summary.len(), 1);
            // The two subqueries read zero and one row respectively.
            assert_eq!(
                summary[0][0].to_display_string(),
                group.to_string(),
                "{sql}"
            );
        }
    }
    for (sql, expected) in [
        (
            "UPDATE mon_dst SET v=1 WHERE k IN (SELECT k FROM mon_src WHERE grp=2)",
            1,
        ),
        (
            "UPDATE mon_dst SET v=2 WHERE k IN (SELECT k FROM mon_src WHERE grp=0) OR id=2",
            1,
        ),
        (
            "DELETE FROM mon_dst WHERE k NOT IN (SELECT k FROM mon_src WHERE grp=1)",
            0,
        ),
        (
            "DELETE FROM mon_dst WHERE id NOT IN (SELECT grp FROM mon_src WHERE grp=0)",
            3,
        ),
    ] {
        let response = engine.execute_with_session(&mut session, sql).unwrap();
        assert!(
            matches!(response, QueryResponse::OkAffected { affected_rows } if affected_rows == expected),
            "{sql}"
        );
    }
}

#[test]
fn update_in_with_outer_only_guard_uses_materialized_keys_and_rechecks_rows() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE mon_jobs(id VARCHAR(64) PRIMARY KEY, batch VARCHAR(64), flag BIGINT, v INT) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "CREATE TABLE mon_keys(id VARCHAR(64), batch VARCHAR(64), deleted VARCHAR(64), KEY(batch,deleted)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "INSERT INTO mon_jobs SELECT CONCAT('K',n),'other',n%2,0 FROM generate_series(1,100) g(n)",
        "UPDATE mon_jobs SET flag=NULL WHERE id='K4'",
        "INSERT INTO mon_keys VALUES('k1','a',''),('k2','a',''),('k2','a',''),('k4','a',''),('k6','a','x'),('k8','b','')",
        "BEGIN",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    for (batch, expected) in [("missing", 0), ("a", 1)] {
        let sql=format!("UPDATE mon_jobs SET v=v+1 WHERE id IN (SELECT id FROM mon_keys WHERE batch='{batch}' AND flag=0 AND deleted='')");
        let response = engine.execute_with_session(&mut session, &sql).unwrap();
        assert!(
            matches!(response,QueryResponse::OkAffected {affected_rows} if affected_rows==expected)
        );
        let summary=rows(&engine,&mut session,"SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'UPDATE%mon_jobs%mon_keys%'");
        assert_eq!(summary.len(), 1);
        assert!(
            summary[0][0].to_display_string().parse::<usize>().unwrap() < 20,
            "{summary:?}"
        );
    }
    let response=engine.execute_with_session(&mut session,"UPDATE mon_jobs j SET v=v+1 WHERE j.id IN (SELECT k.id FROM mon_keys k WHERE k.batch='a' AND j.flag=1 AND k.deleted='')").unwrap();
    assert!(matches!(
        response,
        QueryResponse::OkAffected { affected_rows: 1 }
    ));
    let changed = rows(
        &engine,
        &mut session,
        "SELECT id,v FROM mon_jobs WHERE v<>0 ORDER BY id",
    );
    assert_eq!(changed.len(), 2);
    assert_eq!(changed[0][0].to_display_string(), "K1");
    assert_eq!(changed[1][0].to_display_string(), "K2");
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert!(rows(&engine, &mut session, "SELECT id FROM mon_jobs WHERE v<>0").is_empty());
}

#[test]
fn left_join_write_probes_preserve_unmatched_rows_and_residuals() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE lprobe(id VARCHAR(32) PRIMARY KEY, org VARCHAR(20), rid INT, v INT) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "CREATE TABLE rprobe(id BIGINT PRIMARY KEY, v INT)",
        "INSERT INTO lprobe VALUES ('a','x',7,0),('b','x',99,0),('c','x',NULL,0)",
        "INSERT INTO rprobe VALUES (6,0),(7,0),(8,0)",
        "INSERT INTO lprobe SELECT CONCAT('z',n),'y',n,0 FROM generate_series(20,119) g(n)",
        "INSERT INTO rprobe SELECT n,0 FROM generate_series(20,119) g(n)",
        "BEGIN",
        "UPDATE lprobe l LEFT JOIN rprobe r ON l.rid=r.id SET l.v=1,r.v=2 WHERE l.org='x' AND l.id='A'",
    ] { engine.execute_with_session(&mut session,sql).unwrap(); }
    let examined=rows(&engine,&mut session,"SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE 'UPDATE %lprobe%'");
    assert_eq!(examined.len(), 1);
    // Per participant: one index candidate, one snapshot heap read and
    // one locked current-row read. Neither 103-row table is scanned.
    assert_eq!(examined[0][0].to_display_string(), "6");
    for sql in [
        "UPDATE lprobe l LEFT JOIN rprobe r ON r.id=l.rid SET l.v=3,r.v=9 WHERE l.id='b'",
        "UPDATE lprobe l LEFT JOIN rprobe r ON r.id=l.rid SET l.v=4,r.v=9 WHERE l.id='c'",
        "UPDATE lprobe l LEFT JOIN rprobe r ON l.rid=r.id SET l.v=9,r.v=9 WHERE l.id='a' AND l.org='wrong'",
        "UPDATE lprobe l LEFT JOIN rprobe r ON l.rid=r.id AND l.id='b' SET l.v=5 WHERE l.id='a' AND r.id IS NULL",
    ] {engine.execute_with_session(&mut session,sql).unwrap();}
    let vals = |nums: [i64; 3]| nums.map(|n| vec![Value::Int(n)]).to_vec();
    for (left, right) in [([5, 3, 4], [0, 2, 0]), ([0; 3], [0; 3])] {
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT v FROM lprobe WHERE org='x' ORDER BY id"
            ),
            vals(left)
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT v FROM rprobe WHERE id<20 ORDER BY id"
            ),
            vals(right)
        );
        if left[0] != 0 {
            engine
                .execute_with_session(&mut session, "ROLLBACK")
                .unwrap();
        }
    }
}

#[test]
fn covering_text_group_count_tracks_visible_runs_and_index_work() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE mon_runs(id BIGINT PRIMARY KEY,k VARCHAR(64),ts BIGINT,pad VARCHAR(128),KEY kt(k,ts)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "INSERT INTO mon_runs SELECT n,CASE WHEN n<=500 THEN NULL WHEN n<=2500 THEN 'a' WHEN n<=3500 THEN 'A' ELSE 'b' END,n,'x' FROM generate_series(1,5000) g(n)",
        "ANALYZE TABLE mon_runs",
    ] {engine.execute_with_session(&mut session, sql).unwrap();}
    let sql = "SELECT k, COUNT(*) FROM mon_runs GROUP BY k HAVING COUNT(*)>499";
    let mut got = rows(&engine, &mut session, sql);
    got.sort_by_key(|r| r[1].to_display_string().parse::<usize>().unwrap());
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], vec![Value::Null, Value::Int(500)]);
    assert_eq!(got[1][0].to_display_string(), "b");
    assert_eq!(got[1][1], Value::Int(1500));
    assert_eq!(got[2][0].to_display_string().to_ascii_lowercase(), "a");
    assert_eq!(got[2][1], Value::Int(3000));
    let summary=rows(&engine,&mut session,"SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE 'SELECT %FROM %mon_runs%GROUP%'");
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0][0].to_display_string(), "5000");
}

#[test]
fn covering_repeated_prefix_count_respects_snapshot_and_having() {
    let dir = fixture();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE prefix_runs(id INT PRIMARY KEY,k VARCHAR(64),v BIGINT,KEY kv(k,v)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "INSERT INTO prefix_runs SELECT n,CASE WHEN n<=35000 THEN 'Å' WHEN n<=35500 THEN 'a' WHEN n<=36000 THEN '' WHEN n<=36500 THEN NULL ELSE '测试🙂' END,IF(n%2=0,n,NULL) FROM generate_series(1,37000) g(n)",
        "ANALYZE TABLE prefix_runs",
    ] { engine.execute_with_session(&mut session, sql).unwrap(); }
    let counts = |s: &mut SessionContext| {
        let mut result = rows(
            &engine,
            s,
            "SELECT COUNT(*) FROM prefix_runs FORCE INDEX(kv) GROUP BY k HAVING COUNT(*)>499",
        );
        result.sort_by_key(|r| r[0].to_display_string().parse::<i64>().unwrap());
        result
    };
    let expected = [500, 500, 500, 35500].map(|n| vec![Value::Int(n)]).to_vec();
    assert_eq!(counts(&mut session), expected);
    engine.execute_with_session(&mut session, "BEGIN").unwrap();
    engine
        .execute_with_session(&mut session, "UPDATE prefix_runs SET k=NULL WHERE id=1")
        .unwrap();
    engine
        .execute_with_session(&mut session, "DELETE FROM prefix_runs WHERE id=37000")
        .unwrap();
    assert_eq!(
        counts(&mut session),
        [500, 501, 35499].map(|n| vec![Value::Int(n)]).to_vec()
    );
    assert_eq!(counts(&mut SessionContext::default()), expected);
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert_eq!(counts(&mut session), expected);
}
