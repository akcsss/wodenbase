mod protocol;

use super::*;

fn fixture() -> (tempfile::TempDir, Arc<StorageQueryEngine>) {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let db = Arc::new(engine_with_lock_wait_ms(dir.path(), 100));
    for t in ["ta", "tb"] {
        db.execute(&format!(
            "CREATE TABLE {t}(id INT PRIMARY KEY,v INT,k INT UNIQUE,KEY kv(v))"
        ))
        .unwrap();
        db.execute(&format!(
            "INSERT INTO {t} VALUES(1,10,100),(2,20,200),(3,30,300)"
        ))
        .unwrap();
    }
    (dir, db)
}

fn client(id: u32) -> SessionContext {
    let mut s = short_lock_wait_session();
    s.connection_id = id;
    s
}

fn run(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    match db
        .execute_with_session(s, sql)
        .and_then(QueryResponse::materialize)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"))
    {
        QueryResponse::ResultSet(r) => r.rows,
        _ => vec![],
    }
}

fn reject(db: &StorageQueryEngine, s: &mut SessionContext, sql: &str, code: u16) {
    let err = db
        .execute_with_session(s, sql)
        .and_then(QueryResponse::materialize)
        .unwrap_err();
    assert_eq!(err.code(), code, "{sql}: {err:?}");
}

#[test]
fn materialized_cte_has_one_statement_view() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    for (iso, expected) in [("READ COMMITTED", 11), ("REPEATABLE READ", 10)] {
        for start in ["BEGIN", "START TRANSACTION READ ONLY"] {
            run(&db, &mut b, "UPDATE ta SET v=10 WHERE id=1");
            run(
                &db,
                &mut a,
                &format!("SET SESSION TRANSACTION ISOLATION LEVEL {iso}"),
            );
            run(&db, &mut a, start);
            run(&db, &mut a, "SELECT v FROM tb WHERE id=1");
            run(&db, &mut b, "UPDATE ta SET v=11 WHERE id=1");
            let rows=run(&db,&mut a,"WITH z AS (SELECT id,v FROM ta) SELECT x.v,y.v,t.v FROM z x JOIN z y ON x.id=y.id JOIN ta t ON t.id=x.id WHERE x.id=1");
            assert_eq!(rows, vec![vec![Value::Int(expected); 3]], "{iso} {start}");
            run(&db, &mut a, "ROLLBACK");
        }
    }
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    );
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT * FROM ta");
    run(&db, &mut b, "UPDATE ta SET v=19 WHERE id=1");
    run(&db,&mut a,"WITH z AS (SELECT v FROM ta WHERE id=1 LIMIT 1) UPDATE tb SET v=(SELECT v FROM z) WHERE id=1");
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(19)]]
    );
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(db.db.active_snapshot_count(), 0);
}

#[test]
fn serializable_protects_sources_and_empty_predicates() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    for sql in [
        "WITH z AS (SELECT id,v FROM ta) SELECT x.v FROM z x JOIN z y ON x.id=y.id",
        "INSERT INTO tb VALUES(4,(SELECT v FROM ta WHERE id=1),400)",
        "SELECT id FROM ta WHERE v=999 FOR UPDATE",
        "SELECT id FROM ta WHERE v=999 FOR SHARE",
        "DELETE FROM ta WHERE v=999",
        "UPDATE ta SET v=1 WHERE v=999",
        "SELECT id FROM ta WHERE id=999 FOR UPDATE",
    ] {
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, sql);
        reject(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
            3572,
        );
        run(&db, &mut a, "ROLLBACK");
        run(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
        );
    }
}

#[test]
fn insert_values_holds_source_metadata_until_completion() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "INSERT INTO tb VALUES(4,NULL,400),(5,(SELECT v FROM ta WHERE id=1),500)",
    );
    reject(&db, &mut b, "DROP TABLE ta", 1205);
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "DROP TABLE ta");
}

#[test]
fn locking_subqueries_keep_wait_policy_across_plans() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    for hint in ["", "IGNORE INDEX(PRIMARY)"] {
        let outer = format!("SELECT id FROM tb {hint} WHERE id IN");
        for mode in ["UPDATE", "SHARE"] {
            reject(
                &db,
                &mut a,
                &format!("{outer} (SELECT id FROM ta WHERE id=1 FOR {mode} NOWAIT)"),
                3572,
            );
            assert!(run(
                &db,
                &mut a,
                &format!("{outer} (SELECT id FROM ta WHERE id=1 FOR {mode} SKIP LOCKED)")
            )
            .is_empty());
        }
    }
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn exists_in_dml_checks_locks_before_changing_rows() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE tb SET v=42 WHERE id=1");
    for dml in ["UPDATE tb SET v=0", "DELETE FROM tb"] {
        reject(
            &db,
            &mut a,
            &format!("{dml} WHERE EXISTS(SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT)"),
            3572,
        );
        run(
            &db,
            &mut a,
            &format!("{dml} WHERE EXISTS(SELECT id FROM ta WHERE id=1 FOR UPDATE SKIP LOCKED)"),
        );
    }
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb ORDER BY id"),
        vec![
            vec![Value::Int(42)],
            vec![Value::Int(20)],
            vec![Value::Int(30)]
        ]
    );
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn self_join_page_keeps_physical_rows_across_aliases() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    assert_eq!(run(&db,&mut a,"SELECT x.id,y.id FROM ta x JOIN ta y ON x.id=y.id+1 ORDER BY x.id LIMIT 1 OFFSET 1 FOR UPDATE SKIP LOCKED"),vec![vec![Value::Int(3),Value::Int(2)]]);
    for id in [2, 3] {
        reject(
            &db,
            &mut b,
            &format!("SELECT id FROM ta WHERE id={id} FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(
        &db,
        &mut b,
        "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
    );
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn aggregate_locks_inputs_before_limit() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "UPDATE ta SET v=32 WHERE id=3");
    for expr in ["SUM(v)", "COUNT(*)", "MAX(v)"] {
        for mode in ["UPDATE", "SHARE"] {
            reject(
                &db,
                &mut a,
                &format!("SELECT {expr} FROM ta LIMIT 1 FOR {mode} NOWAIT"),
                3572,
            );
        }
    }
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn capacity_counts_new_resources_across_grant_paths() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    crate::util::env::with_vars(&[("WB_MAX_LOCKS", Some("2"))], || {
        for mode in [
            "FOR UPDATE",
            "FOR SHARE",
            "FOR UPDATE NOWAIT",
            "FOR UPDATE SKIP LOCKED",
        ] {
            run(&db, &mut a, "BEGIN");
            for i in [1, 2, 1] {
                run(
                    &db,
                    &mut a,
                    &format!("SELECT id FROM ta WHERE id={i} {mode}"),
                );
            }
            reject(
                &db,
                &mut a,
                &format!("SELECT id FROM ta WHERE id=3 {mode}"),
                1206,
            );
            run(&db, &mut a, "ROLLBACK");
        }
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, "UPDATE ta SET v=4 WHERE id=1");
        run(&db, &mut a, "UPDATE ta SET v=4 WHERE id=2");
        reject(&db, &mut a, "UPDATE ta SET v=4 WHERE id=3", 1206);
        run(&db, &mut a, "ROLLBACK");
    });
}

#[test]
fn lock_counters_and_unique_reservations_are_distinct() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let before = db.db.storage_status();
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=1 FOR SHARE");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut a, "SELECT * FROM ta WHERE id=2 FOR UPDATE NOWAIT");
    let after = db.db.storage_status();
    assert!(after.row_s_lock_acquires > before.row_s_lock_acquires);
    assert!(after.row_x_lock_acquires > before.row_x_lock_acquires);
    assert!(after.lock_upgrades > before.lock_upgrades);
    assert!(after.table_lock_acquires > before.table_lock_acquires);
    run(
        &db,
        &mut a,
        "INSERT INTO ta VALUES(4,NULL,400),(5,NULL,500),(6,NULL,600)",
    );
    let keys: std::collections::HashSet<_> = db
        .db
        .data_lock_snapshot()
        .into_iter()
        .filter(|r| r.index_name.as_deref() == Some("k"))
        .map(|r| r.engine_lock_id)
        .collect();
    assert_eq!(keys.len(), 3);
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn durability_setting_is_read_only() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    reject(
        &db,
        &mut a,
        "SET GLOBAL innodb_flush_log_at_trx_commit=2",
        1238,
    );
}

#[test]
fn queue_page_and_point_join_retain_only_returned_rows() {
    let (_dir, db) = fixture();
    let mut holder = client(11);
    let mut reader = client(12);
    let mut other = client(13);
    run(&db, &mut holder, "CREATE INDEX queue_idx ON ta(v,id)");
    run(&db, &mut holder, "UPDATE ta SET v=7");
    run(&db, &mut holder, "BEGIN");
    run(&db, &mut holder, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut reader, "BEGIN");
    assert_eq!(
        run(
            &db,
            &mut reader,
            "SELECT id FROM ta WHERE v=7 ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
        ),
        vec![vec![Value::Int(2)]]
    );
    reject(
        &db,
        &mut other,
        "SELECT id FROM ta WHERE id=2 FOR UPDATE NOWAIT",
        3572,
    );
    run(
        &db,
        &mut other,
        "SELECT id FROM ta WHERE id=3 FOR UPDATE NOWAIT",
    );
    run(&db, &mut holder, "ROLLBACK");
    run(&db, &mut reader, "ROLLBACK");
    run(&db, &mut reader, "BEGIN");
    assert_eq!(
        run(
            &db,
            &mut reader,
            "SELECT x.id FROM ta x JOIN tb y ON x.id=y.id WHERE x.id=1 FOR UPDATE"
        ),
        vec![vec![Value::Int(1)]]
    );
    for t in ["ta", "tb"] {
        reject(
            &db,
            &mut other,
            &format!("SELECT id FROM {t} WHERE id=1 FOR UPDATE NOWAIT"),
            3572,
        );
        run(
            &db,
            &mut other,
            &format!("SELECT id FROM {t} WHERE id=2 FOR UPDATE NOWAIT"),
        );
    }
    run(&db, &mut reader, "ROLLBACK");
}

#[test]
fn budget_counts_unique_and_shared_resources_once() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    crate::util::env::with_vars(&[("WB_MAX_LOCKS", Some("4"))], || {
        run(&db, &mut a, "BEGIN");
        run(&db, &mut b, "BEGIN");
        run(&db, &mut a, "SELECT id FROM ta WHERE id=1 FOR SHARE");
        run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR SHARE");
        run(&db, &mut a, "INSERT INTO tb VALUES(4,NULL,400)");
        reject(
            &db,
            &mut b,
            "SELECT id FROM ta WHERE id=2 FOR UPDATE NOWAIT",
            1206,
        );
        run(&db, &mut a, "ROLLBACK");
        run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
        run(&db, &mut b, "INSERT INTO tb VALUES(4,NULL,400)");
        run(&db, &mut b, "COMMIT");
    });
}

#[test]
fn explain_reports_lock_intent_and_analyze_owns_the_rows() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "BEGIN");
    let sql = "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT";
    let rows = run(&db, &mut a, &format!("EXPLAIN FORMAT=JSON {sql}"));
    let Value::String(plan) = &rows[0][0] else {
        panic!("expected JSON plan");
    };
    let plan: serde_json::Value = serde_json::from_str(plan).unwrap();
    let request = &plan["query_block"]["locking_reads"][0];
    assert_eq!(request["row_mode"], "X");
    assert_eq!(request["wait"], "NOWAIT");
    assert_eq!(request["table_intent"], "IX");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, sql);
    reject(&db, &mut a, &format!("EXPLAIN ANALYZE {sql}"), 3572);
    run(&db, &mut b, "ROLLBACK");
    let rows = run(&db, &mut a, &format!("EXPLAIN ANALYZE {sql}"));
    let Value::String(tree) = &rows[0][0] else {
        panic!("expected tree");
    };
    assert!(tree.contains("intent=IX wait=NOWAIT"), "{tree}");
    reject(&db, &mut b, sql, 3572);
    run(&db, &mut a, "COMMIT");
    run(&db, &mut b, sql);
}

#[test]
fn grouped_locking_read_skips_before_aggregation_and_honors_zero_limit() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    let mut c = client(13);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT * FROM ta WHERE id=2 FOR UPDATE");
    assert!(run(
        &db,
        &mut a,
        "SELECT COUNT(*) FROM ta LIMIT 0 FOR UPDATE NOWAIT"
    )
    .is_empty());
    run(
        &db,
        &mut c,
        "SELECT id FROM ta WHERE id=3 FOR UPDATE NOWAIT",
    );
    let rows = run(
        &db,
        &mut a,
        "SELECT COUNT(*) FROM ta LIMIT 1 FOR SHARE SKIP LOCKED",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(value_to_string(&rows[0][0]), "2");
    for i in [1, 3] {
        reject(
            &db,
            &mut c,
            &format!("SELECT id FROM ta WHERE id={i} FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn fulltext_locking_point_join_and_serializable_score_assignment() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE docs(id INT PRIMARY KEY,body TEXT,score DOUBLE DEFAULT 0,FULLTEXT ft(body))",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO docs(id,body) VALUES(1,'alpha beta'),(2,'beta'),(3,'alpha')",
    );
    let expected = run(
        &db,
        &mut a,
        "SELECT MATCH(body) AGAINST('alpha') FROM docs WHERE id=1",
    );
    assert!(matches!(expected[0][0], Value::Double(v) if v > 0.0));
    run(&db, &mut a, "BEGIN");
    let locked = run(
        &db,
        &mut a,
        "SELECT MATCH(d.body) AGAINST('alpha') FROM docs d JOIN tb t ON d.id=t.id WHERE d.id=1 FOR UPDATE",
    );
    assert_eq!(locked, expected);
    for table in ["docs", "tb"] {
        reject(
            &db,
            &mut b,
            &format!("SELECT id FROM {table} WHERE id=1 FOR UPDATE NOWAIT"),
            3572,
        );
        run(
            &db,
            &mut b,
            &format!("SELECT id FROM {table} WHERE id=2 FOR UPDATE NOWAIT"),
        );
    }
    run(&db, &mut a, "ROLLBACK");
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    );
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "UPDATE docs SET score=MATCH(body) AGAINST('alpha') WHERE id=99",
    );
    assert!(run(&db, &mut a, "SELECT id FROM docs WHERE score<>0").is_empty());
    run(
        &db,
        &mut a,
        "UPDATE docs SET score=MATCH(body) AGAINST('alpha') WHERE id=1",
    );
    assert_eq!(
        run(&db, &mut a, "SELECT score FROM docs WHERE id=1"),
        expected
    );
    run(&db, &mut a, "ROLLBACK");
    assert!(run(&db, &mut b, "SELECT id FROM docs WHERE score<>0").is_empty());
}

#[test]
fn multi_write_unique_probe_rechecks_guards_and_rolls_back() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db,&mut a,"CREATE TABLE u (id VARCHAR(10) PRIMARY KEY, k INT, v INT, UNIQUE KEY pair(k,v)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    run(
        &db,
        &mut a,
        "INSERT INTO u VALUES ('a',1,10),('1',1,20),('01',1,30),('c',NULL,10)",
    );
    let update = "UPDATE u x JOIN tb y ON x.k=y.id SET x.v=x.v+1,y.v=y.v+1 WHERE 'A'=x.id AND y.id=1 AND (x.v=10 OR x.v=15)";
    let plan = run(&db, &mut a, &format!("EXPLAIN {update}"));
    assert_eq!(plan.len(), 2);
    assert!(
        plan.iter().all(|r| r[4].to_display_string() == "const"),
        "{plan:?}"
    );
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, update);
    run(&db, &mut a, update);
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM u WHERE id='a'"),
        vec![vec![Value::Int(11)]]
    );
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(11)]]
    );
    assert_eq!(
        run(&db, &mut b, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(10)]]
    );
    reject(&db, &mut b, "UPDATE tb SET v=20 WHERE id=1", 1205);
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM u WHERE id='a'"),
        vec![vec![Value::Int(10)]]
    );
    reject(
        &db,
        &mut a,
        "UPDATE u x,tb y SET y.v=42,x.v=20 WHERE x.id='a' AND y.id=1",
        1062,
    );
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(10)]]
    );
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "DELETE x FROM u x JOIN tb y ON x.k=y.id WHERE x.k=1 AND x.v=10 AND y.id=1",
    );
    assert!(run(&db, &mut a, "SELECT v FROM u WHERE id='a'").is_empty());
    run(&db, &mut a, "ROLLBACK");
    let mixed = "UPDATE u x,tb y SET x.v=x.v+1 WHERE x.id=1 AND y.id=1";
    run(&db, &mut a, "SET sql_mode='STRICT_TRANS_TABLES'");
    reject(&db, &mut a, mixed, 1292);
    run(&db, &mut a, "SET sql_mode=''");
    run(&db, &mut a, mixed);
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM u ORDER BY v"),
        [10, 10, 21, 31].map(|i| vec![Value::Int(i)])
    );
    run(
        &db,
        &mut a,
        "UPDATE u x,tb y SET x.v=42 WHERE (x.id='a' OR x.id='c') AND y.id=1",
    );
    assert_eq!(run(&db, &mut a, "SELECT v FROM u WHERE v=42").len(), 2);
}

#[test]
fn locking_clock_rebinds_at_execution_and_skips_locked_rows() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE jobs(id INT PRIMARY KEY,s INT,d DATETIME(6), KEY due(s,d,id))",
    );
    run(&db,&mut a,"INSERT INTO jobs VALUES(1,1,'2020-01-01'),(2,1,'2022-01-01'),(3,1,NULL),(4,2,'2019-01-01')");
    let q =
        "SELECT id FROM jobs WHERE s=1 AND d<=NOW(6) ORDER BY d,id LIMIT 1 FOR UPDATE SKIP LOCKED";
    run(&db, &mut a, "SET timestamp=1546300800");
    assert!(run(&db, &mut a, q).is_empty());
    run(&db, &mut a, "SET timestamp=1609459200");
    run(&db, &mut a, "BEGIN");
    assert_eq!(run(&db, &mut a, q), vec![vec![Value::Int(1)]]);
    run(&db, &mut b, "SET timestamp=1672531200");
    run(&db, &mut b, "BEGIN");
    assert_eq!(run(&db, &mut b, q), vec![vec![Value::Int(2)]]);
    run(&db, &mut b, "ROLLBACK");
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(
        run(
            &db,
            &mut b,
            &q.replace("d<=NOW(6)", "CURRENT_TIMESTAMP(6)>=d")
        ),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn ordered_group_runs_preserve_collation_and_count() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db,&mut a,"CREATE TABLE grp(id INT PRIMARY KEY, k VARCHAR(64), v INT, KEY kv(k,v)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    run(&db,&mut a,"INSERT INTO grp VALUES(1,NULL,2),(2,NULL,2),(3,'red',2),(4,'red',2),(5,'RED',2),(6,'red',3),(7,'blue',2)");
    let r = run(
        &db,
        &mut a,
        "SELECT count(*) FROM grp FORCE INDEX(kv) GROUP BY k,v HAVING count(*)>1 ORDER BY count(*)",
    );
    assert_eq!(
        r.iter()
            .map(|v| v[0].to_display_string())
            .collect::<Vec<_>>(),
        ["2", "3"]
    );
}

#[test]
fn enum_filter_rebinds_text_ordinal_and_null() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db,&mut a,"CREATE TABLE states(id INT PRIMARY KEY,s ENUM('blue','1','red'),KEY by_state(s)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    run(
        &db,
        &mut a,
        "INSERT INTO states VALUES(1,'blue'),(2,'1'),(3,'red'),(4,NULL)",
    );
    run(
        &db,
        &mut a,
        "PREPARE find_state FROM 'SELECT id FROM states WHERE s=? OR s=? ORDER BY id'",
    );
    for (x, y, ids) in [
        ("'1'", "'RED'", vec![2, 3]),
        ("1", "NULL", vec![1]),
        ("NULL", "NULL", vec![]),
        ("'BLUE'", "2", vec![1, 2]),
    ] {
        run(&db, &mut a, &format!("SET @x={x},@y={y}"));
        assert_eq!(
            run(&db, &mut a, "EXECUTE find_state USING @x,@y"),
            ids.into_iter()
                .map(|id| vec![Value::Int(id)])
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn multi_write_uses_direct_on_keys_with_residuals() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db,&mut a,"CREATE TABLE jobs(id BIGINT UNSIGNED PRIMARY KEY,aid INT,active ENUM('ready','done'),doc LONGTEXT,lease DATETIME(3))");
    run(
        &db,
        &mut a,
        r#"INSERT INTO jobs VALUES(1,1,'ready','{"v":"x"}','2099-01-01'), (2,2,'done',NULL,NULL)"#,
    );
    let q="UPDATE ta x STRAIGHT_JOIN tb y FORCE INDEX(PRIMARY) ON y.id=1 STRAIGHT_JOIN jobs z ON z.id=y.id AND z.aid=x.id SET y.v=y.v+1 WHERE x.id=1 AND IFNULL(x.k,0)=100 AND z.id=1 AND z.active IN ('ready','done') AND (z.doc IS NULL OR JSON_UNQUOTE(JSON_EXTRACT(z.doc,'$.v'))='x') AND z.lease>NOW(3)";
    let plan = run(&db, &mut a, &format!("EXPLAIN {q}"));
    assert_eq!(plan.len(), 3);
    assert!(
        plan.iter().all(|r| r[4].to_display_string() == "const"),
        "{plan:?}"
    );
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, q);
    run(&db, &mut a, &q.replace("'x'", "'bad'"));
    run(&db, &mut a, &q.replace("ON y.id=1", "ON y.id=2"));
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb ORDER BY id"),
        [11, 20, 30].map(|v| vec![Value::Int(v)])
    );
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=1"),
        vec![vec![Value::Int(10)]]
    );
}

#[test]
fn nullable_datetime_upper_bound_with_an_active_writer() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE due(id INT PRIMARY KEY, k INT,d DATETIME(3),KEY idx(k,d,id))",
    );
    run(&db,&mut a,"INSERT INTO due VALUES (1,2,NULL),(2,2,'1999-01-01'),(3,2,'2099-01-01'),(4,1,'2000-01-01'),(5,2,'2000-01-01')");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "UPDATE due SET d=NULL WHERE id=2");
    run(&db, &mut a, "BEGIN");
    let q =
        "SELECT id FROM due WHERE k=2 AND d<=NOW(3) ORDER BY d,id LIMIT 3 FOR UPDATE SKIP LOCKED";
    assert_eq!(run(&db, &mut a, q), vec![vec![Value::Int(5)]]);
    run(&db, &mut b, "ROLLBACK");
    assert_eq!(
        run(&db, &mut a, q),
        vec![vec![Value::Int(2)], vec![Value::Int(5)]]
    );
    run(&db, &mut a, "DELETE FROM due WHERE k=2 AND d<'2000-01-01'");
    assert_eq!(
        run(&db, &mut a, "SELECT id FROM due WHERE k=2 ORDER BY id"),
        [1, 3, 5].map(|i| vec![Value::Int(i)])
    );
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_constant_input_keeps_only_real_origins() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    let q = "SELECT r.tag,x.id,y.k FROM (SELECT 2 AS id,'ok' AS tag) r STRAIGHT_JOIN ta x FORCE INDEX(PRIMARY) ON x.id=r.id STRAIGHT_JOIN tb y FORCE INDEX(PRIMARY) ON y.id=x.id WHERE y.v=20 FOR UPDATE SKIP LOCKED";
    run(&db, &mut a, "BEGIN");
    let rows = run(&db, &mut a, q);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].to_display_string(), "ok");
    assert_eq!(rows[0][2], Value::Int(200));
    run(&db, &mut b, "BEGIN");
    for table in ["ta", "tb"] {
        let locked = run(
            &db,
            &mut b,
            &format!("SELECT id FROM {table} ORDER BY id FOR UPDATE SKIP LOCKED"),
        );
        assert_eq!(locked, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);
    }
    assert!(run(&db, &mut b, q).is_empty());
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(run(&db, &mut b, q), rows);
    run(&db, &mut b, "ROLLBACK");
    assert!(run(&db, &mut a, &q.replace("2 AS id", "NULL AS id")).is_empty());
    reject(&db, &mut a, &q.replace("PRIMARY", "missing_index"), 1176);
}

#[test]
fn multi_update_rechecks_correlated_exists_per_input() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(
        &db,
        &mut a,
        "CREATE TABLE permit(id INT PRIMARY KEY,k INT,deleted INT)",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO permit VALUES(1,100,NULL),(2,200,1),(3,NULL,0)",
    );
    let q = "UPDATE ta x JOIN tb y ON x.id=y.id SET x.v=x.v+1 WHERE y.v>0 AND EXISTS(SELECT 1 FROM permit p WHERE p.id=y.id AND p.k=y.k AND IFNULL(p.deleted,0)=0) AND x.id>0";
    let read = "SELECT v FROM ta ORDER BY id";
    let expected = |vals: [i64; 3]| {
        vals.into_iter()
            .map(|v| vec![Value::Int(v)])
            .collect::<Vec<_>>()
    };
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, q);
    assert_eq!(run(&db, &mut a, read), expected([11, 20, 30]));
    run(&db, &mut a, "UPDATE permit SET deleted=0 WHERE id=2");
    run(&db, &mut a, q);
    assert_eq!(run(&db, &mut a, read), expected([12, 21, 30]));
    run(&db, &mut a, &q.replace("AND EXISTS", "AND NOT EXISTS"));
    assert_eq!(run(&db, &mut a, read), expected([12, 21, 31]));
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(run(&db, &mut a, read), expected([10, 20, 30]));
    reject(&db, &mut a, &q.replace("p.id=y.id", "p.id=y.missing"), 1054);
    assert_eq!(run(&db, &mut a, read), expected([10, 20, 30]));
}

#[test]
fn locking_literal_probes_rebind_and_skip_real_signed_keys() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db,&mut a,"CREATE TABLE jobs(id BIGINT UNSIGNED PRIMARY KEY, org VARCHAR(12),state ENUM('queued','running'))");
    run(
        &db,
        &mut a,
        "INSERT INTO jobs VALUES(1,'blue','running'),(2,'green','running'),(3,'blue','queued')",
    );
    run(&db,&mut a,"PREPARE pick FROM 'SELECT j.id FROM (SELECT ? AS task) r STRAIGHT_JOIN jobs j ON r.task=j.id STRAIGHT_JOIN ta x ON x.id=j.id WHERE x.v>0 FOR UPDATE SKIP LOCKED'");
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "UPDATE ta SET v=5 WHERE id=2");
    for (key, expected) in [
        ("1", Some(1)),
        ("2", None),
        ("3", Some(3)),
        ("NULL", None),
        ("-1", None),
        ("'01'", Some(1)),
    ] {
        run(&db, &mut a, &format!("SET @id={key}"));
        let got = run(&db, &mut a, "EXECUTE pick USING @id");
        assert_eq!(
            got.iter()
                .map(|r| r[0].to_display_string())
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
        );
    }
    run(&db, &mut b, "ROLLBACK");
    run(&db,&mut a,"CREATE TABLE allow_org(org VARCHAR(12) PRIMARY KEY) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    run(&db, &mut a, "INSERT INTO allow_org VALUES('blue')");
    let q="UPDATE ta x JOIN jobs j ON j.id=x.id SET x.v=50 WHERE EXISTS(SELECT 1 FROM allow_org p WHERE p.org=j.org) AND j.id=1 AND j.state='running'";
    run(&db, &mut a, q);
    run(&db, &mut a, &q.replace("j.id=1", "j.id=2"));
    assert_eq!(
        run(&db, &mut a, "SELECT id FROM ta WHERE v=50"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn nonnull_range_preserves_snapshot_and_order() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE events(id INT PRIMARY KEY, ts DATETIME(3), KEY ix(ts))",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO events VALUES(1,NULL),(2,'2026-01-01'),(3,'2026-01-01'),(4,NULL)",
    );
    let q = "SELECT id FROM events FORCE INDEX(ix) WHERE ts IS NOT NULL ORDER BY id";
    run(
        &db,
        &mut a,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    );
    run(&db, &mut a, "BEGIN");
    let expected = vec![vec![Value::Int(2)], vec![Value::Int(3)]];
    assert_eq!(run(&db, &mut a, q), expected);
    run(&db, &mut b, "UPDATE events SET ts=NULL WHERE id=2");
    run(&db, &mut b, "UPDATE events SET ts='2026-01-02' WHERE id=1");
    assert_eq!(run(&db, &mut a, q), expected);
    run(&db, &mut a, "COMMIT");
    assert_eq!(
        run(&db, &mut a, q),
        vec![vec![Value::Int(1)], vec![Value::Int(3)]]
    );
    assert_eq!(
        run(&db, &mut a, &q.replace("FORCE", "IGNORE")),
        run(&db, &mut a, q)
    );
}

#[test]
fn sql_execute_enum_domain_uses_index_and_rebinds() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db,&mut a,"CREATE TABLE palette(id INT PRIMARY KEY,k INT,s ENUM('blue','1','red','green'),KEY ks(k,s)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci");
    run(&db,&mut a,"INSERT INTO palette SELECT n,0,IF(n=1,'blue',IF(n=2,'1',IF(n=3,'red','green'))) FROM generate_series(1,1000) AS g(n)");
    run(
        &db,
        &mut a,
        "PREPARE enum_probe FROM 'SELECT id FROM palette WHERE (s=? OR s=?) AND k=? ORDER BY id'",
    );
    for (x, y, expected) in [
        ("'1'", "'RED'", vec![2, 3]),
        ("1", "NULL", vec![1]),
        ("NULL", "NULL", vec![]),
        ("'BLUE'", "'red'", vec![1, 3]),
    ] {
        run(&db, &mut a, &format!("SET @x={x},@y={y},@k=0"));
        assert_eq!(
            run(&db, &mut a, "EXECUTE enum_probe USING @x,@y,@k"),
            expected
                .into_iter()
                .map(|id| vec![Value::Int(id)])
                .collect::<Vec<_>>()
        );
        if x == "'1'" {
            let metrics=run(&db,&mut a,"SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'EXECUTE %enum_probe%'");
            assert_eq!(metrics.len(), 1);
            assert!(
                metrics[0][0].to_display_string().parse::<u64>().unwrap() < 100,
                "{metrics:?}"
            );
        }
    }
}

#[test]
fn joined_write_rebinds_dynamic_paths_without_scanning_both_inputs() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE owners(id VARCHAR(32) PRIMARY KEY, org INT)
         DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
    );
    run(
        &db,
        &mut a,
        "CREATE TABLE tasks(id BIGINT UNSIGNED PRIMARY KEY, owner_id VARCHAR(32),
         org INT, doc LONGTEXT, rev BIGINT)
         DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO owners SELECT CONCAT('k',n),n FROM generate_series(1,128) g(n)",
    );
    run(
        &db,
        &mut a,
        r#"INSERT INTO tasks SELECT n,CONCAT('k',n),n,'{"a":{"v":"yes"},"b":{"v":"no"}}',0 FROM generate_series(1,128) g(n)"#,
    );
    let sql = "UPDATE owners o STRAIGHT_JOIN tasks t ON t.owner_id=o.id AND t.org=o.org
        SET t.doc=JSON_SET(t.doc,'$.seen',CAST(? AS JSON)), t.rev=t.rev+1
        WHERE o.id=? AND t.id=? AND IFNULL(t.rev,0)=0
        AND JSON_UNQUOTE(JSON_EXTRACT(t.doc,CONCAT(?,'.v')))=?";
    run(
        &db,
        &mut a,
        &format!("PREPARE path_write FROM '{}'", sql.replace('\'', "''")),
    );
    let literal = r#"EXPLAIN UPDATE owners o STRAIGHT_JOIN tasks t ON t.owner_id=o.id
        SET t.rev=t.rev+1 WHERE o.id='k17' AND t.id=17
        AND JSON_UNQUOTE(JSON_EXTRACT(t.doc,CONCAT('$.a','.v')))='yes'"#;
    let plan = run(&db, &mut a, literal);
    assert_eq!(plan.len(), 2);
    assert!(
        plan.iter().all(|r| r[4].to_display_string() == "const"),
        "{plan:?}"
    );
    let execute = "EXECUTE path_write USING @doc,@owner,@id,@path,@expected";
    run(&db, &mut a, "BEGIN");
    run(
        &db,
        &mut a,
        "SET @doc='true',@owner='K17',@id=17,@path='$.a',@expected='yes'",
    );
    run(&db, &mut a, execute);
    let examined = |session: &mut SessionContext| {
        let rows = run(
            &db,
            session,
            "SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest
             WHERE DIGEST_TEXT LIKE 'EXECUTE %path_write%'",
        );
        assert_eq!(rows.len(), 1);
        rows[0][0].to_display_string().parse::<u64>().unwrap()
    };
    // Either input scan alone would examine at least 128 rows.
    let first = examined(&mut a);
    assert!((1..32).contains(&first), "rows examined: {first}");
    let changed =
        "SELECT rev,JSON_UNQUOTE(JSON_EXTRACT(doc,'$.seen')) FROM tasks WHERE rev>0 ORDER BY id";
    assert_eq!(
        run(&db, &mut a, changed),
        vec![vec![Value::Int(1), Value::String("true".into())]]
    );
    assert!(run(&db, &mut b, changed).is_empty());
    run(&db, &mut a, "SAVEPOINT first_write");
    for vars in [
        "@owner='k18',@id=18,@path='$.b'",
        "@path=NULL",
        "@owner='k17',@path='$.a'",
    ] {
        run(&db, &mut a, &format!("SET {vars}"));
        run(&db, &mut a, execute);
        assert_eq!(run(&db, &mut a, changed).len(), 1);
    }
    run(
        &db,
        &mut a,
        "SET @owner='k18',@id='18',@path='$.b',@expected='no',@doc='false'",
    );
    run(&db, &mut a, execute);
    assert_eq!(run(&db, &mut a, changed).len(), 2);
    let total = examined(&mut a);
    assert!(first < total && total < 64, "rows examined: {total}");
    run(&db, &mut a, "ROLLBACK TO SAVEPOINT first_write");
    run(&db, &mut a, "COMMIT");
    let committed = run(&db, &mut b, "SELECT id FROM tasks WHERE rev=1");
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0][0].to_display_string(), "17");
}

#[test]
fn joined_write_concat_keeps_residuals_and_guarded_fallbacks() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let join = "ta x JOIN tb y ON x.id=y.id";
    let filter = "x.id=2 AND y.id=2 AND CONCAT('v',y.v)='v20'";
    let update = format!("UPDATE {join} SET y.v=y.v+1 WHERE {filter}");
    let delete = format!("DELETE y FROM {join} WHERE {filter}");
    for stmt in [&update, &delete] {
        let plan = run(&db, &mut a, &format!("EXPLAIN {stmt}"));
        assert_eq!(plan.len(), 2);
        assert!(
            plan.iter().all(|r| r[4].to_display_string() == "const"),
            "{plan:?}"
        );
    }
    for unsafe_filter in [
        "x.id=2 AND y.id=2 AND CONCAT('v',LAST_INSERT_ID(y.v))='v20'",
        "(x.id=2 AND y.id=2) OR CONCAT('v',y.v)='v10'",
        "CONCAT('',x.id)='2' AND CONCAT('',y.id)='2'",
    ] {
        let plan = run(
            &db,
            &mut a,
            &format!("EXPLAIN UPDATE {join} SET y.v=1 WHERE {unsafe_filter}"),
        );
        assert!(
            plan.iter().all(|r| r[4].to_display_string() == "ALL"),
            "{plan:?}"
        );
    }
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, &update);
    run(&db, &mut a, &delete);
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=2"),
        vec![vec![Value::Int(21)]]
    );
    run(&db, &mut a, &delete.replace("v20", "v21"));
    assert!(run(&db, &mut a, "SELECT v FROM tb WHERE id=2").is_empty());
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(
        run(&db, &mut a, "SELECT v FROM tb WHERE id=2"),
        vec![vec![Value::Int(20)]]
    );
}

#[test]
fn joined_write_text_probes_require_unambiguous_integer_equality() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(
        &db,
        &mut a,
        "CREATE TABLE counters(id BIGINT UNSIGNED PRIMARY KEY, hits INT)",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO counters VALUES (1,0),(2,0),(9007199254740991,0),
         (9007199254740992,0),(9007199254740993,0)",
    );
    let prefix = "UPDATE ta x JOIN counters c ON x.id=1 SET c.hits=c.hits+1 WHERE c.id=";
    for (rhs, access) in [
        ("'2'", "const"),
        ("'9007199254740991'", "const"),
        ("'9007199254740992'", "ALL"),
        ("'9007199254740993'", "ALL"),
        ("'18446744073709551615'", "ALL"),
        ("'-1'", "ALL"),
        ("'2e0'", "ALL"),
        ("'2.1'", "ALL"),
        ("'2xyz'", "ALL"),
    ] {
        let plan = run(&db, &mut a, &format!("EXPLAIN {prefix}{rhs}"));
        assert_eq!(plan[1][4].to_display_string(), access, "{rhs}: {plan:?}");
    }
    // Compare with a scan of the same values, including adjacent integers
    // that need not be distinct under a floating-point comparison.
    run(
        &db,
        &mut a,
        "CREATE TABLE reference_rows(id BIGINT UNSIGNED, hits INT)",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO reference_rows SELECT * FROM counters",
    );
    for table in ["counters", "reference_rows"] {
        let stmt = prefix.replace("counters", table);
        run(&db, &mut a, &format!("PREPARE inc FROM '{stmt}?'"));
        for id in [
            "'1'",
            "'2'",
            "'9007199254740991'",
            "'9007199254740993'",
            "NULL",
        ] {
            run(&db, &mut a, &format!("SET @key_value={id}"));
            run(&db, &mut a, "EXECUTE inc USING @key_value");
        }
        run(&db, &mut a, "DEALLOCATE PREPARE inc");
    }
    let result = run(&db, &mut a, "SELECT id,hits FROM counters ORDER BY id");
    assert_eq!(
        result,
        run(
            &db,
            &mut a,
            "SELECT id,hits FROM reference_rows ORDER BY id"
        )
    );
    assert!(result[..3].iter().all(|row| row[1] == Value::Int(1)));
}

#[test]
fn locking_union_all_preserves_rows_and_locks_only_matching_keys() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE batch_jobs(id BIGINT PRIMARY KEY)",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO batch_jobs VALUES(70000000000001),(70000000000002),(70000000000003)",
    );
    let q = "SELECT m.id FROM (SELECT 70000000000001 AS id UNION ALL SELECT 70000000000002) r JOIN batch_jobs m ON m.id = r.id FOR UPDATE";
    run(&db, &mut a, "BEGIN");
    let mut rows = run(&db, &mut a, q);
    rows.sort_by_key(|row| row[0].to_display_string());
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(70000000000001)],
            vec![Value::Int(70000000000002)]
        ]
    );
    run(&db, &mut b, "BEGIN");
    reject(&db, &mut b, &format!("{q} NOWAIT"), 3572);
    assert_eq!(
        run(
            &db,
            &mut b,
            "SELECT id FROM batch_jobs FOR UPDATE SKIP LOCKED"
        ),
        vec![vec![Value::Int(70000000000003)]]
    );
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(run(&db, &mut b, &format!("{q} NOWAIT")).len(), 2);
    run(&db, &mut b, "COMMIT");
    let q = "SELECT r.tag,m.id FROM (SELECT 2 AS id,10 AS tag UNION ALL SELECT 2,20 UNION ALL SELECT 1,30 UNION ALL SELECT 99,40) r JOIN ta m ON m.id=r.id ORDER BY r.tag";
    let expected = vec![
        vec![Value::Int(10), Value::Int(2)],
        vec![Value::Int(20), Value::Int(2)],
        vec![Value::Int(30), Value::Int(1)],
    ];
    assert_eq!(run(&db, &mut a, &format!("{q} FOR UPDATE OF m")), expected);
    reject(&db, &mut a, &format!("{q} FOR UPDATE OF r"), 1235);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE ta SET v=50 WHERE id=2");
    assert_eq!(
        run(&db, &mut b, &format!("{q} LIMIT 1 FOR UPDATE SKIP LOCKED")),
        expected[2..]
    );
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_union_all_type_and_source_boundaries() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for input in [
        "SELECT NULL AS id UNION ALL SELECT 2",
        "SELECT '02' AS id UNION ALL SELECT '1'",
        "SELECT 1 AS id UNION ALL (SELECT 3 UNION ALL SELECT 2)",
        "SELECT 2 AS id UNION ALL SELECT 18446744073709551615",
    ] {
        let q = format!("SELECT r.id,x.id FROM ({input}) r JOIN ta x ON r.id=x.id ORDER BY x.id");
        let expected = run(&db, &mut a, &q);
        assert!(!expected.is_empty());
        assert_eq!(
            run(&db, &mut a, &format!("{q} FOR UPDATE")),
            expected,
            "{input}"
        );
    }
    for input in [
        "SELECT 1 AS id UNION SELECT 2",
        "SELECT 1 AS id UNION ALL SELECT id FROM tb",
        "SELECT 1 AS id UNION ALL SELECT 2 LIMIT 1",
    ] {
        reject(
            &db,
            &mut a,
            &format!("SELECT x.id FROM ({input}) r JOIN ta x ON x.id=r.id FOR UPDATE"),
            1235,
        );
    }
    reject(&db,&mut a,"SELECT x.id FROM (SELECT 1 AS id UNION ALL SELECT 2,3) r JOIN ta x ON x.id=r.id FOR UPDATE",1222);
}

#[test]
fn locking_union_all_rechecks_after_wait() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE ta SET v=40 WHERE id=2");
    let worker = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut b = client(12);
        run(&worker, &mut b, "SET innodb_lock_wait_timeout=5");
        run(&worker, &mut b, "BEGIN");
        let rows = run(&worker,&mut b,"SELECT x.id FROM (SELECT 1 AS id UNION ALL SELECT 2) r JOIN ta x ON x.id=r.id WHERE x.v<=20 FOR UPDATE");
        run(&worker, &mut b, "COMMIT");
        rows
    });
    let start = std::time::Instant::now();
    while db.db.storage_status().active_lock_waits == 0 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "expected a lock wait"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    run(&db, &mut a, "COMMIT");
    assert_eq!(waiter.join().unwrap(), vec![vec![Value::Int(1)]]);
}

#[test]
fn locking_union_all_waits_before_taking_later_rows() {
    let (_dir, db) = fixture();
    let mut blocker = client(11);
    run(&db, &mut blocker, "BEGIN");
    run(&db, &mut blocker, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    let worker = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut b = client(12);
        run(&worker, &mut b, "SET innodb_lock_wait_timeout=5");
        run(&worker, &mut b, "BEGIN");
        let rows = run(&worker,&mut b,"SELECT x.id FROM (SELECT 2 AS id UNION ALL SELECT 1) r JOIN ta x ON x.id=r.id ORDER BY x.id DESC FOR UPDATE");
        run(&worker, &mut b, "ROLLBACK");
        rows
    });
    let start = std::time::Instant::now();
    while db.db.storage_status().active_lock_waits == 0 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(3),
            "expected a lock wait"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // An eager batch would already own row 2 while waiting for row 1.
    let free = run(
        &db,
        &mut client(13),
        "SELECT id FROM ta WHERE id=2 FOR UPDATE SKIP LOCKED",
    );
    run(&db, &mut blocker, "ROLLBACK");
    assert_eq!(
        waiter.join().unwrap(),
        vec![vec![Value::Int(2)], vec![Value::Int(1)]]
    );
    assert_eq!(free, vec![vec![Value::Int(2)]]);
}

#[test]
fn locking_union_keys_leave_unreferenced_lobs_on_disk() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE wide_jobs(id BIGINT UNSIGNED PRIMARY KEY, state INT, payload LONGTEXT)",
    );
    run(
        &db,
        &mut a,
        "INSERT INTO wide_jobs SELECT n, n, REPEAT('x',24000) FROM generate_series(1,12) s(n)",
    );
    let input = "SELECT 2 AS id UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 99";
    let from = format!("FROM ({input}) r JOIN wide_jobs w ON w.id=r.id");
    let q = format!("SELECT w.id,r.id {from} WHERE w.state>1 ORDER BY w.id");
    let expected = run(&db, &mut a, &q);
    assert_eq!(expected.len(), 3);
    run(&db, &mut a, "BEGIN");
    let reads = crate::storage::lob_full_materializations_for_test();
    assert_eq!(run(&db, &mut a, &format!("{q} FOR UPDATE")), expected);
    assert_eq!(crate::storage::lob_full_materializations_for_test(), reads);
    reject(
        &db,
        &mut b,
        "SELECT id FROM wide_jobs WHERE id=3 FOR UPDATE NOWAIT",
        3572,
    );
    run(
        &db,
        &mut b,
        "SELECT id FROM wide_jobs WHERE id=1 FOR UPDATE NOWAIT",
    );
    run(&db, &mut a, "ROLLBACK");
    let rows = run(
        &db,
        &mut a,
        &format!("SELECT w.* {from} ORDER BY w.id FOR UPDATE"),
    );
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0][2].to_display_string().len(), 24000);
    assert!(crate::storage::lob_full_materializations_for_test() > reads);
}
