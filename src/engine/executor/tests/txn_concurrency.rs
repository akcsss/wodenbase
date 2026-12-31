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
fn locking_join_primary_in_bounds_source_reads() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for sql in [
        "CREATE TABLE work_items(id BIGINT UNSIGNED PRIMARY KEY, state VARCHAR(16), ctx JSON)",
        "CREATE TABLE leases(item_id BIGINT PRIMARY KEY, expires DATETIME)",
        "INSERT INTO work_items SELECT n,'ready',JSON_OBJECT('owner','worker') FROM generate_series(1,512) g(n)",
        "INSERT INTO leases SELECT n,'2099-01-01' FROM generate_series(1,64) g(n)",
        "BEGIN",
    ] {
        run(&db, &mut a, sql);
    }
    let sql =
        "SELECT w.id, JSON_UNQUOTE(JSON_EXTRACT(w.ctx,'$.owner')), NOW(3) + INTERVAL 30 SECOND
               FROM work_items w FORCE INDEX (PRIMARY)
               STRAIGHT_JOIN leases l ON l.item_id=w.id
               WHERE w.id IN (42) AND l.expires>NOW(3) AND w.state IN ('ready','busy','new')
               FOR UPDATE SKIP LOCKED";
    let rows = run(&db, &mut a, sql);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0].to_display_string(), "42");
    assert_eq!(rows[0][1].to_display_string(), "worker");
    let summary = run(&db, &mut a, "SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest
        WHERE SCHEMA_NAME='test' AND DIGEST_TEXT LIKE 'SELECT%work_items%STRAIGHT_JOIN%leases%SKIP LOCKED%'");
    assert_eq!(summary.len(), 1, "{summary:?}");
    let examined = summary[0][0].to_display_string().parse::<usize>().unwrap();
    assert!((1..=8).contains(&examined), "examined {examined} rows");
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_join_primary_in_rechecks_visible_keys_and_releases_skipped_pairs() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    let mut other = client(13);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE tb SET id=9 WHERE id=1");
    run(&db, &mut b, "BEGIN");
    let select = "SELECT x.id FROM ta x JOIN tb y ON x.id=y.id
                  WHERE y.id IN (9,1,2,2,3,NULL) AND x.v<30 ORDER BY x.id";
    // The old and new index entries may both refer to the same visible row.
    assert_eq!(
        run(&db, &mut b, &format!("{select} FOR UPDATE OF x")),
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
    run(&db, &mut b, "ROLLBACK");
    run(&db, &mut b, "BEGIN");
    assert_eq!(
        run(
            &db,
            &mut b,
            &format!("{select} LIMIT 1 FOR UPDATE SKIP LOCKED")
        ),
        vec![vec![Value::Int(2)]]
    );
    run(
        &db,
        &mut other,
        "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
    );
    for table in ["ta", "tb"] {
        reject(
            &db,
            &mut other,
            &format!("SELECT id FROM {table} WHERE id=2 FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(&db, &mut b, "ROLLBACK");
    run(&db, &mut a, "ROLLBACK");
    for (predicate, expected) in [
        ("x.id IN (1,'2',NULL)", vec![1, 2]),
        ("x.id IN (1) OR y.v=30", vec![1, 3]),
        ("x.id NOT IN (1,3)", vec![2]),
        ("x.id IN (NULL)", vec![]),
        ("x.id IN (2,3) AND y.id IN (1,2)", vec![2]),
    ] {
        let sql = format!("SELECT x.id FROM ta x JOIN tb y ON y.id=x.id WHERE {predicate} ORDER BY x.id FOR SHARE");
        assert_eq!(
            run(&db, &mut a, &sql),
            expected
                .into_iter()
                .map(|n| vec![Value::Int(n)])
                .collect::<Vec<_>>(),
            "{predicate}"
        );
    }
}

#[test]
fn locking_join_outer_and_chained_probes_bound_source_reads() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for sql in [
        "CREATE TABLE messages(id BIGINT UNSIGNED PRIMARY KEY, org_id BIGINT, account_id INT, session_id VARCHAR(16))",
        "CREATE TABLE executions(message_id BIGINT PRIMARY KEY, detail JSON)",
        "CREATE TABLE workers(id BIGINT PRIMARY KEY)",
        "INSERT INTO messages SELECT n,2,3,'abc' FROM generate_series(1,512) g(n)",
        "INSERT INTO executions SELECT n,JSON_OBJECT('owner','worker') FROM generate_series(1,64) g(n)",
        "INSERT INTO workers SELECT n FROM generate_series(1,128) g(n)",
        "BEGIN",
    ] {
        run(&db, &mut a, sql);
    }
    let left = "messages m LEFT JOIN executions c ON c.message_id=m.id";
    for (tag, from, key, locking, expected) in [
        ("matched", left, 42, "FOR UPDATE", "worker"),
        ("absent", left, 200, "FOR UPDATE", "NULL"),
        ("reversed", "executions c RIGHT JOIN messages m ON m.id=c.message_id", 42, "FOR SHARE", "worker"),
        ("both", "messages m FULL JOIN executions c ON m.id=c.message_id", 200, "FOR UPDATE", "NULL"),
        ("chained", "messages m LEFT JOIN executions c ON m.id=c.message_id LEFT JOIN workers w ON w.id=c.message_id", 42, "FOR UPDATE OF m,c", "worker"),
        ("innerchain", "messages m JOIN executions c ON m.id=c.message_id JOIN workers w ON w.id=c.message_id", 42, "FOR UPDATE SKIP LOCKED", "worker"),
        ("repeated", "messages m LEFT JOIN messages b ON b.id=m.id JOIN executions c ON c.message_id=m.id", 42, "FOR UPDATE", "worker"),
        ("related", "messages m LEFT JOIN executions c ON c.message_id=m.org_id", 200, "FOR UPDATE", "worker"),
    ] {
        let sql = format!("SELECT JSON_UNQUOTE(JSON_EXTRACT(c.detail,'$.owner')) AS probe_{tag}
            FROM {from} WHERE m.id={key} AND m.org_id=2 AND m.account_id=3 AND m.session_id='abc' {locking}");
        let rows = run(&db, &mut a, &sql);
        assert_eq!(rows.len(), 1, "{sql}");
        if expected == "NULL" {
            assert_eq!(rows[0][0], Value::Null, "{sql}");
        } else {
            assert_eq!(rows[0][0].to_display_string(), expected, "{sql}");
        }
        let summary = run(&db, &mut a, &format!("SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest
            WHERE DIGEST_TEXT LIKE 'SELECT%probe_{tag}%FROM%messages%'"));
        assert_eq!(summary.len(), 1, "{sql}: {summary:?}");
        let examined = summary[0][0].to_display_string().parse::<usize>().unwrap();
        assert!((1..=8).contains(&examined), "{sql}: examined {examined} rows");
    }
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_join_outer_preserves_unmatched_rows_and_lock_targets() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "DELETE FROM tb WHERE id=3");
    run(&db, &mut a, "BEGIN");
    let sql = "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.id AND x.id=1
               WHERE x.id IN (1,1,2,3,NULL) ORDER BY x.id FOR UPDATE";
    assert_eq!(
        run(&db, &mut a, sql),
        vec![
            vec![Value::Int(1), Value::Int(1)],
            vec![Value::Int(2), Value::Null],
            vec![Value::Int(3), Value::Null],
        ]
    );
    reject(
        &db,
        &mut b,
        "SELECT id FROM tb WHERE id=1 FOR UPDATE NOWAIT",
        3572,
    );
    reject(
        &db,
        &mut b,
        "SELECT id FROM ta WHERE id=3 FOR UPDATE NOWAIT",
        3572,
    );
    run(
        &db,
        &mut b,
        "SELECT id FROM tb WHERE id=2 FOR UPDATE NOWAIT",
    );
    run(&db, &mut a, "ROLLBACK");
    for sql in [
        "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.id AND y.id=2 WHERE x.v>0 ORDER BY x.id",
        "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.id WHERE y.id IS NULL ORDER BY x.id",
        "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.id OR y.v=20 WHERE x.id=1 ORDER BY y.id",
        "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.id WHERE y.id=2 ORDER BY x.id",
        "SELECT x.id,y.id FROM ta x FULL JOIN tb y ON y.id=x.id AND x.v=20 WHERE x.id IN (1,3) ORDER BY x.id",
        "SELECT x.id,y.id FROM ta x CROSS JOIN tb y WHERE y.id=x.id AND x.id=2",
    ] {
        let expected = run(&db,&mut a,sql);
        assert!(!expected.is_empty(),"{sql}");
        assert_eq!(run(&db,&mut a,&format!("{sql} FOR UPDATE")),expected,"{sql}");
    }
    run(&db, &mut a, "UPDATE ta SET v=IF(id=3,NULL,1)");
    assert_eq!(run(&db,&mut a,"SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.id=x.v WHERE x.id IN (1,2,3) ORDER BY x.id FOR UPDATE"),vec![
       vec![Value::Int(1),Value::Int(1)],
       vec![Value::Int(2),Value::Int(1)],
       vec![Value::Int(3),Value::Null],
    ]);
}

#[test]
fn locking_join_skip_preserves_outer_matches_and_prior_lock_modes() {
    let (_dir, db) = fixture();
    let (mut a, mut b, mut c) = (client(11), client(12), client(13));
    run(&db, &mut a, "DELETE FROM tb WHERE id=3");
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT id FROM tb WHERE id=1 FOR UPDATE");
    for join in [
        "ta x LEFT JOIN tb y",
        "tb y RIGHT JOIN ta x",
        "ta x FULL JOIN tb y",
    ] {
        for clause in [
            "FOR UPDATE OF y SKIP LOCKED",
            "FOR SHARE SKIP LOCKED",
            "FOR UPDATE SKIP LOCKED",
            "FOR UPDATE OF x NOWAIT FOR UPDATE OF y SKIP LOCKED",
        ] {
            run(&db, &mut b, "BEGIN");
            let sql = format!("SELECT x.id,y.id FROM {join} ON x.id=y.id WHERE x.id IN (1,2,3) ORDER BY x.id {clause}");
            assert_eq!(
                run(&db, &mut b, &sql),
                vec![
                    vec![Value::Int(2), Value::Int(2)],
                    vec![Value::Int(3), Value::Null]
                ],
                "{sql}"
            );
            run(
                &db,
                &mut c,
                "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
            );
            reject(
                &db,
                &mut c,
                "SELECT id FROM tb WHERE id=2 FOR UPDATE NOWAIT",
                3572,
            );
            run(&db, &mut b, "ROLLBACK");
        }
    }
    run(&db, &mut b, "BEGIN");
    run(&db, &mut b, "SELECT id FROM ta WHERE id=1 FOR SHARE");
    assert!(run(
        &db,
        &mut b,
        "SELECT x.id FROM ta x JOIN tb y ON x.id=y.id WHERE x.id=1 FOR UPDATE SKIP LOCKED"
    )
    .is_empty());
    // The failed tuple must undo the upgrade, but not the inherited S lock.
    run(&db, &mut c, "SELECT id FROM ta WHERE id=1 FOR SHARE NOWAIT");
    reject(
        &db,
        &mut c,
        "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT",
        3572,
    );
    run(&db, &mut b, "ROLLBACK");
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_join_contended_page_bounds_reads_and_locks() {
    let (_dir, db) = fixture();
    let (mut a, mut b, mut c) = (client(11), client(12), client(13));
    for sql in [
        "CREATE TABLE tickets(id INT PRIMARY KEY)",
        "CREATE TABLE claims(id INT PRIMARY KEY)",
        "INSERT INTO tickets SELECT n FROM generate_series(1,50) s(n)",
        "INSERT INTO claims SELECT n FROM generate_series(1,50) s(n)",
        "BEGIN",
        "SELECT id FROM claims WHERE id<=40 FOR UPDATE",
    ] {
        run(&db, &mut a, sql);
    }
    run(&db, &mut b, "BEGIN");
    let sql="SELECT x.id AS pagecheck FROM tickets x JOIN claims y ON x.id=y.id WHERE x.id>=1 AND x.id<=50 ORDER BY x.id LIMIT 1 OFFSET 1 FOR UPDATE SKIP LOCKED";
    assert_eq!(run(&db, &mut b, sql), vec![vec![Value::Int(42)]]);
    let summary = run(&db,&mut b,"SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'SELECT%pagecheck%FROM%'");
    assert_eq!(summary.len(), 1);
    let n = summary[0][0].to_display_string().parse::<usize>().unwrap();
    assert!((1..=200).contains(&n), "examined {n}");
    for table in ["tickets", "claims"] {
        run(
            &db,
            &mut c,
            &format!("SELECT id FROM {table} WHERE id IN (41,43) FOR UPDATE NOWAIT"),
        );
        reject(
            &db,
            &mut c,
            &format!("SELECT id FROM {table} WHERE id=42 FOR UPDATE NOWAIT"),
            3572,
        );
    }
    run(
        &db,
        &mut c,
        "SELECT id FROM tickets WHERE id<=40 FOR UPDATE NOWAIT",
    );
    run(&db, &mut b, "ROLLBACK");
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn join_access_mixed_integer_domains_do_not_force_scans() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for sql in [
        "CREATE TABLE refs_signed(id BIGINT PRIMARY KEY, fk BIGINT UNSIGNED)",
        "CREATE TABLE refs_unsigned(id BIGINT UNSIGNED PRIMARY KEY, fk BIGINT)",
        "INSERT INTO refs_signed SELECT n,n FROM generate_series(1,256) s(n)",
        "INSERT INTO refs_unsigned SELECT n,n FROM generate_series(1,256) s(n)",
        "UPDATE refs_signed SET fk=18446744073709551615 WHERE id=1",
        "UPDATE refs_unsigned SET fk=-1 WHERE id=1",
        "BEGIN",
    ] {
        run(&db, &mut a, sql);
    }
    for name in ["refs_signed", "refs_unsigned"] {
        let sql=format!("SELECT x.id AS domaincheck,y.id FROM {name} x LEFT JOIN {name} y ON x.fk=y.id WHERE x.id IN (1,2) ORDER BY x.id FOR UPDATE");
        let rows = run(&db, &mut a, &sql);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][1], Value::Null);
        assert_eq!(rows[1][1].to_display_string(), "2");
        let summary=run(&db,&mut a,&format!("SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'SELECT%domaincheck%FROM%{name}%'"));
        assert_eq!(summary.len(), 1);
        let n = summary[0][0].to_display_string().parse::<usize>().unwrap();
        assert!((1..=6).contains(&n), "{sql} examined {n}");
    }
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_join_outer_rebuilds_dependent_probe_after_wait() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(&db, &mut a, "UPDATE ta SET v=1 WHERE id=3");
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE ta SET v=2 WHERE id=3");
    let worker = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut b = client(12);
        run(&worker, &mut b, "SET innodb_lock_wait_timeout=5");
        run(&worker, &mut b, "BEGIN");
        let rows = run(
            &worker,
            &mut b,
            "SELECT y.id FROM ta x LEFT JOIN tb y ON x.v=y.id WHERE x.id=3 FOR UPDATE",
        );
        (b, rows)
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
    let (mut b, rows) = waiter.join().unwrap();
    assert_eq!(rows, vec![vec![Value::Int(2)]]);
    reject(
        &db,
        &mut a,
        "SELECT id FROM tb WHERE id=2 FOR UPDATE NOWAIT",
        3572,
    );
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn join_access_handles_skipped_duplicates_and_moving_index_entries() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "INSERT INTO tb VALUES(4,10,400),(5,10,500)");
    let select="SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.v=x.v WHERE x.id IN (1,2,2) ORDER BY x.id,y.id";
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE tb SET v=20 WHERE id=4");
    run(&db, &mut b, "BEGIN");
    let q = format!("{select} FOR UPDATE OF y SKIP LOCKED");
    assert_eq!(
        run(&db, &mut b, &q),
        [(1, 1), (1, 5), (2, 2)].map(|(i, j)| vec![Value::Int(i), Value::Int(j)])
    );
    run(&db, &mut a, "SELECT * FROM ta WHERE id=1 FOR UPDATE NOWAIT");
    reject(
        &db,
        &mut a,
        "SELECT * FROM tb WHERE id=5 FOR UPDATE NOWAIT",
        3572,
    );
    run(&db, &mut a, "COMMIT");
    assert_eq!(
        run(&db, &mut b, &q),
        [(1, 1), (1, 5), (2, 2), (2, 4)].map(|(i, j)| vec![Value::Int(i), Value::Int(j)])
    );
    run(&db, &mut b, "ROLLBACK");
}

#[test]
fn join_access_explain_reports_the_materialized_inputs() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let using = "SELECT x.id,y.id FROM ta x LEFT JOIN tb y USING(id) WHERE x.id=1 FOR UPDATE";
    let plan = run(&db, &mut a, &format!("EXPLAIN {using}"));
    assert_eq!(plan[1][6].to_display_string(), "PRIMARY", "{plan:?}");
    assert_eq!(run(&db, &mut a, using), vec![vec![Value::Int(1); 2]]);
    let q =
        "SELECT x.id,y.id FROM ta x LEFT JOIN tb y ON y.v=x.v WHERE x.id>=1 AND x.id<=2 FOR UPDATE";
    let plan = run(&db, &mut a, &format!("EXPLAIN {q}"));
    assert_eq!(plan[0][4].to_display_string(), "range", "{plan:?}");
    assert_eq!(plan[1][4].to_display_string(), "ref", "{plan:?}");
    let json = run(&db, &mut a, &format!("EXPLAIN FORMAT=JSON {q}"));
    let doc: serde_json::Value = serde_json::from_str(&json[0][0].to_display_string()).unwrap();
    let inputs = &doc["query_block"]["locking_inputs"];
    assert_eq!(inputs[0]["key"], "PRIMARY", "{doc}");
    assert_eq!(inputs[1]["key"], "kv", "{doc}");
    let scan = q.replace("tb y ON", "tb y IGNORE INDEX(kv) ON");
    assert_eq!(run(&db, &mut a, q), run(&db, &mut a, &scan));
    let plan = run(&db, &mut a, &format!("EXPLAIN {scan}"));
    assert_eq!(plan[0][4].to_display_string(), "range");
    assert_eq!(plan[1][4].to_display_string(), "ALL");
}

#[test]
fn join_access_explains_materialized_write_sources() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    run(
        &db,
        &mut a,
        "CREATE VIEW totals AS SELECT id, MAX(v) AS amount FROM tb GROUP BY id",
    );
    for sql in [
        "UPDATE ta x JOIN totals t ON t.id=x.id SET x.k=t.amount WHERE x.id=2",
        "DELETE x FROM ta x JOIN totals t ON t.id=x.id WHERE x.id=2",
    ] {
        let plan = run(&db, &mut a, &format!("EXPLAIN {sql}"));
        assert_eq!(plan[1][4].to_display_string(), "ALL", "{plan:?}");
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, sql);
        let rows = run(&db, &mut a, "SELECT k FROM ta WHERE id=2");
        if sql.starts_with("UPDATE") {
            assert_eq!(rows, vec![vec![Value::Int(20)]])
        } else {
            assert!(rows.is_empty())
        }
        run(&db, &mut a, "ROLLBACK");
    }
}

#[test]
fn join_access_limits_each_source_independently() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for sql in [
        "CREATE TABLE parents(id INT PRIMARY KEY, group_id INT)",
        "CREATE TABLE children(id INT PRIMARY KEY, parent_id INT, v INT, KEY by_parent(parent_id))",
        "INSERT INTO parents SELECT n,n FROM generate_series(1,256) g(n)",
        "INSERT INTO children SELECT n,n,0 FROM generate_series(1,256) g(n)",
        "INSERT INTO children VALUES(257,42,1)",
        "BEGIN",
    ] {
        run(&db, &mut a, sql);
    }
    for (tag, source, cond, limit) in [
        ("fanout", "children c", "c.parent_id=p.id", 6),
        ("dependent", "children c", "c.parent_id=p.group_id", 6),
        (
            "partial",
            "children c IGNORE INDEX(by_parent)",
            "c.parent_id=p.id",
            516,
        ),
    ] {
        let q=format!("SELECT p.id AS bounded_{tag},c.id FROM parents p LEFT JOIN {source} ON {cond} WHERE p.id=42 ORDER BY c.id FOR UPDATE OF c");
        assert_eq!(
            run(&db, &mut a, &q),
            vec![
                vec![Value::Int(42), Value::Int(42)],
                vec![Value::Int(42), Value::Int(257)]
            ]
        );
        let summary=run(&db,&mut a,&format!("SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'SELECT%bounded_{tag}%FROM%parents%'"));
        assert_eq!(summary.len(), 1);
        let n = summary[0][0].to_display_string().parse::<usize>().unwrap();
        assert!((1..=limit).contains(&n), "{q} examined {n}");
    }
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn join_access_non_unique_writes_explain_and_recheck() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(&db, &mut a, "INSERT INTO tb VALUES(4,10,400),(5,10,500)");
    let join = "ta x LEFT JOIN tb y ON y.v=x.v";
    let update = format!("UPDATE {join} SET y.v=y.v+10 WHERE x.id=1 AND y.id<>4");
    let delete = format!("DELETE y FROM {join} WHERE x.id=1 AND y.id<>4");
    for sql in [update.as_str(), delete.as_str()] {
        let plan = run(&db, &mut a, &format!("EXPLAIN {sql}"));
        assert_eq!(plan[1][4].to_display_string(), "ref", "{plan:?}");
        assert_eq!(plan[1][6].to_display_string(), "kv");
        run(&db, &mut a, "BEGIN");
        run(&db, &mut a, sql);
        assert_eq!(
            run(&db, &mut a, "SELECT id FROM tb WHERE v=10"),
            vec![vec![Value::Int(4)]]
        );
        reject(
            &db,
            &mut b,
            "SELECT id FROM tb WHERE id=5 FOR UPDATE NOWAIT",
            3572,
        );
        run(&db, &mut a, "ROLLBACK");
        assert_eq!(
            run(&db, &mut a, "SELECT id FROM tb WHERE v=10 ORDER BY id").len(),
            3
        );
    }
}

#[test]
fn locking_join_unique_inputs_bound_both_reads() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    for (prefix, index) in [
        ("pair", "PRIMARY KEY(tenant,seq)"),
        ("textkey", "PRIMARY KEY(code)"),
        (
            "secondary",
            "PRIMARY KEY(seq), UNIQUE KEY code_key(code), UNIQUE KEY pair_key(tenant,ext)",
        ),
        ("mixed", "PRIMARY KEY(tenant,code)"),
    ] {
        for suffix in ["_a", "_b"] {
            let t = format!("{prefix}{suffix}");
            run(
                &db,
                &mut a,
                &format!(
                    "CREATE TABLE {t}(tenant INT,seq BIGINT,code VARCHAR(32),ext INT,{index}) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci"
                ),
            );
            run(
                &db,
                &mut a,
                &format!(
                    "INSERT INTO {t} SELECT 3,n,CONCAT('item',n),n+1 FROM generate_series(1,256) g(n)"
                ),
            );
        }
    }
    run(&db, &mut a, "BEGIN");
    for (tag, table, kind, on, filter, ids) in [
        (
            "composite",
            "pair",
            "LEFT",
            "x.tenant=y.tenant AND y.seq=x.seq",
            "x.tenant=3 AND x.seq IN (42,43,NULL,43)",
            vec![42, 43],
        ),
        (
            "strpk",
            "textkey",
            "INNER",
            "x.code=y.code",
            "x.code IN ('ITEM42','item42','item99',NULL)",
            vec![42, 99],
        ),
        (
            "strpair",
            "mixed",
            "LEFT",
            "x.tenant=y.tenant AND y.code=x.code",
            "x.tenant=3 AND x.code='ITEM42'",
            vec![42],
        ),
        (
            "codekey",
            "secondary",
            "LEFT",
            "x.code=y.code",
            "x.code='ITEM42'",
            vec![42],
        ),
        (
            "secondpair",
            "secondary",
            "INNER",
            "x.tenant=y.tenant AND y.ext=x.ext",
            "x.tenant=3 AND x.ext=43",
            vec![42],
        ),
        (
            "relatedpair",
            "secondary",
            "LEFT",
            "x.tenant=y.tenant AND y.ext=x.ext",
            "x.seq=42",
            vec![42],
        ),
        (
            "fixedpart",
            "secondary",
            "LEFT",
            "y.tenant=3 AND y.ext=x.ext",
            "x.seq=42",
            vec![42],
        ),
        (
            "reversekey",
            "secondary",
            "RIGHT",
            "x.code=y.code",
            "y.code='ITEM42'",
            vec![42],
        ),
    ] {
        let sql = format!(
            "SELECT x.seq AS probe_{tag},y.seq FROM {table}_a x {kind} JOIN {table}_b y ON {on} WHERE {filter} ORDER BY x.seq FOR UPDATE SKIP LOCKED"
        );
        assert_eq!(
            run(&db, &mut a, &sql),
            ids.into_iter()
                .map(|i| vec![Value::Int(i); 2])
                .collect::<Vec<_>>(),
            "{sql}"
        );
        let summary = run(
            &db,
            &mut a,
            &format!(
                "SELECT SUM_ROWS_EXAMINED FROM performance_schema.events_statements_summary_by_digest WHERE DIGEST_TEXT LIKE 'SELECT%probe_{tag}%FROM%{table}_a%'"
            ),
        );
        assert_eq!(summary.len(), 1, "{sql}: {summary:?}");
        let examined = summary[0][0].to_display_string().parse::<usize>().unwrap();
        assert!(
            (1..=8).contains(&examined),
            "{sql}: examined {examined} rows"
        );
    }
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn locking_join_unique_keys_preserve_nulls_aliases_and_lock_ownership() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    for sql in [
        "CREATE TABLE records(id INT PRIMARY KEY, tenant INT, code VARCHAR(24), peer VARCHAR(24), UNIQUE KEY by_code(tenant,code)) DEFAULT CHARSET utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "INSERT INTO records VALUES (1,1,'A','b'),(2,1,'B','A'),(3,1,NULL,'A'),(4,1,NULL,NULL),(5,2,'A','a')",
        "BEGIN",
    ] {
        run(&db, &mut a, sql);
    }
    let sql = "SELECT x.id,y.id FROM records x FORCE INDEX(PRIMARY) LEFT JOIN records y FORCE INDEX(by_code)
               ON y.code=x.peer AND x.tenant=y.tenant WHERE x.id IN (1,3,4) ORDER BY x.id FOR UPDATE OF y";
    assert_eq!(
        run(&db, &mut a, sql),
        vec![
            vec![Value::Int(1), Value::Int(2)],
            vec![Value::Int(3), Value::Int(1)],
            vec![Value::Int(4), Value::Null],
        ]
    );
    reject(
        &db,
        &mut b,
        "SELECT id FROM records WHERE id=2 FOR UPDATE NOWAIT",
        3572,
    );
    run(
        &db,
        &mut b,
        "SELECT id FROM records WHERE id IN (3,4,5) FOR UPDATE NOWAIT",
    );
    run(&db, &mut a, "ROLLBACK");
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "UPDATE records SET code='C' WHERE id=2");
    run(&db, &mut b, "BEGIN");
    let q = "SELECT x.id,y.id FROM records x JOIN records y ON x.tenant=y.tenant AND x.code=y.code
           WHERE x.tenant=1 AND x.code IN ('B','b','C') ORDER BY x.id";
    assert!(run(&db, &mut b, &format!("{q} FOR UPDATE OF y SKIP LOCKED")).is_empty());
    run(&db, &mut a, "ROLLBACK");
    assert_eq!(
        run(&db, &mut b, &format!("{q} FOR UPDATE NOWAIT")),
        vec![vec![Value::Int(2); 2]]
    );
    run(&db, &mut b, "ROLLBACK");
    for (on, filter) in [
        (
            "x.code=y.code AND x.tenant=y.tenant",
            "x.tenant=1 AND x.code IS NULL",
        ),
        ("x.code=y.code", "x.code='A'"),
        (
            "x.code=y.code AND x.tenant=y.tenant",
            "x.tenant=1 AND (x.code='A' OR x.code IS NULL)",
        ),
        (
            "x.code=y.code AND x.tenant=y.tenant",
            "x.tenant=1 AND x.code IN ('A',NULL,'a')",
        ),
        (
            "x.code=y.code AND x.peer=y.code AND x.tenant=y.tenant",
            "x.tenant=1 AND x.code='A'",
        ),
    ] {
        let select = format!(
            "SELECT x.id,y.id FROM records x LEFT JOIN records y ON {on} WHERE {filter} ORDER BY x.id,y.id"
        );
        let expected = run(&db, &mut a, &select);
        assert!(!expected.is_empty(), "{select}");
        assert_eq!(
            run(&db, &mut a, &format!("{select} FOR UPDATE")),
            expected,
            "{select}"
        );
    }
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
    assert_waits_in_order("SELECT x.id FROM (SELECT 2 AS id UNION ALL SELECT 1) r JOIN ta x ON x.id=r.id ORDER BY x.id DESC FOR UPDATE", &[2,1]);
}

#[test]
fn locking_join_waits_in_physical_order_across_aliases() {
    for mode in ["UPDATE", "SHARE"] {
        assert_waits_in_order(
            &format!("SELECT x.id FROM ta x JOIN ta y ON x.id=y.id+1 WHERE x.id=2 FOR {mode}"),
            &[2],
        );
        assert_waits_in_order(&format!("SELECT x.id FROM ta x JOIN tb y ON x.id=y.id WHERE x.id IN (1,2) ORDER BY x.id FOR {mode}"), &[1,2]);
    }
}

#[test]
fn locking_join_self_aliases_request_exclusive_before_shared() {
    let (_dir, db) = fixture();
    let mut owner = client(11);
    for clauses in [
        "FOR SHARE OF x FOR UPDATE OF y",
        "FOR UPDATE OF x FOR SHARE OF y",
    ] {
        run(&db, &mut owner, "BEGIN");
        run(&db, &mut owner, "SELECT id FROM ta WHERE id=1 FOR SHARE");
        let sql = format!("SELECT x.id FROM ta x JOIN ta y ON x.id=y.id WHERE x.id=1 {clauses}");
        let waiter = start_join_waiter(&db, &sql);
        // A second S holder would prevent the current owner from upgrading.
        let upgraded = db
            .execute_with_session(&mut owner, "SELECT id FROM ta WHERE id=1 FOR UPDATE NOWAIT")
            .and_then(QueryResponse::materialize);
        run(&db, &mut owner, "ROLLBACK");
        assert_eq!(waiter.join().unwrap(), vec![vec![Value::Int(1)]]);
        upgraded.unwrap();
    }
}

fn start_join_waiter(
    db: &Arc<StorageQueryEngine>,
    sql: &str,
) -> std::thread::JoinHandle<Vec<Vec<Value>>> {
    let worker = db.clone();
    let sql = sql.to_owned();
    let waiter = std::thread::spawn(move || {
        let mut b = client(12);
        run(&worker, &mut b, "SET innodb_lock_wait_timeout=5");
        run(&worker, &mut b, "BEGIN");
        let rows = run(&worker, &mut b, &sql);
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
    waiter
}

fn assert_waits_in_order(sql: &str, expected: &[i64]) {
    let (_dir, db) = fixture();
    let mut blocker = client(11);
    run(&db, &mut blocker, "BEGIN");
    run(&db, &mut blocker, "SELECT id FROM ta WHERE id=1 FOR UPDATE");
    let waiter = start_join_waiter(&db, sql);
    // An eager batch would already own row 2 while waiting for row 1.
    let free = run(
        &db,
        &mut client(13),
        "SELECT id FROM ta WHERE id=2 FOR UPDATE SKIP LOCKED",
    );
    run(&db, &mut blocker, "ROLLBACK");
    assert_eq!(
        waiter.join().unwrap(),
        expected
            .iter()
            .map(|&id| vec![Value::Int(id)])
            .collect::<Vec<_>>()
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

#[test]
fn limited_update_does_not_wait_on_excluded_correlated_rows() {
    let (_dir, db) = fixture();
    let mut owner = client(11);
    let mut worker = client(12);
    run(&db, &mut owner, "UPDATE ta SET v=10 WHERE id=2");
    run(&db, &mut owner, "UPDATE tb SET k=NULL WHERE id=2");
    run(&db, &mut owner, "BEGIN");
    run(&db, &mut owner, "SELECT * FROM ta WHERE id=1 FOR UPDATE");
    run(&db, &mut worker, "BEGIN");
    let update = "UPDATE ta SET v=v+1 WHERE v=10 AND NOT EXISTS
        (SELECT 1 FROM tb b WHERE b.id=ta.id AND b.k IS NOT NULL)
        AND IS_FREE_LOCK(CONCAT('pending-',id))=1 LIMIT 1";
    run(&db, &mut worker, update);
    assert_eq!(
        run(&db, &mut worker, "SELECT id FROM ta WHERE v=11"),
        vec![vec![Value::Int(2)]]
    );
    run(&db, &mut worker, "ROLLBACK");
    // A genuine hit must still wait and cannot be silently skipped.
    reject(
        &db,
        &mut worker,
        "UPDATE ta SET v=99 WHERE v=10 AND EXISTS
        (SELECT 1 FROM tb b WHERE b.id=ta.id AND b.k IS NOT NULL) LIMIT 1",
        1205,
    );
    run(&db, &mut owner, "ROLLBACK");
    run(&db, &mut worker, update);
    assert_eq!(
        run(&db, &mut worker, "SELECT id FROM ta WHERE v=11"),
        vec![vec![Value::Int(2)]]
    );
}

#[test]
fn joined_update_waits_once_and_rechecks_the_current_pair() {
    let (_dir, db) = fixture();
    let mut owner = client(11);
    run(&db, &mut owner, "BEGIN");
    run(&db, &mut owner, "UPDATE ta SET v=20 WHERE id=1");
    let worker = db.clone();
    let waiter = std::thread::spawn(move || {
        let mut b = client(12);
        run(&worker, &mut b, "SET innodb_lock_wait_timeout=5");
        run(
            &worker,
            &mut b,
            "UPDATE ta a JOIN tb b ON a.id=b.id SET a.v=99,b.v=99 WHERE a.id=1 AND a.v=10",
        );
    });
    let start = std::time::Instant::now();
    while db.db.storage_status().active_lock_waits == 0 {
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    run(&db, &mut owner, "COMMIT");
    waiter.join().unwrap();
    assert_eq!(
        run(
            &db,
            &mut owner,
            "SELECT a.v,b.v FROM ta a JOIN tb b ON a.id=b.id WHERE a.id=1"
        ),
        vec![vec![Value::Int(20), Value::Int(10)]]
    );
}

#[test]
fn locking_grouped_derived_join_locks_only_physical_targets() {
    let (_dir, db) = fixture();
    let mut a = client(11);
    let mut b = client(12);
    run(
        &db,
        &mut a,
        "CREATE TABLE prefs (scope_id INT, name VARCHAR(16), doc JSON)",
    );
    run(
        &db,
        &mut a,
        r#"INSERT INTO prefs VALUES (1,'cap','{"v":"10"}'),(1,'cap','{"v":"42"}'),(1,'used','{"v":"9"}')"#,
    );
    let query="SELECT x.id,IFNULL(d.cap,0),d.used,y.v FROM ta x
        LEFT JOIN (SELECT scope_id,MAX(CASE WHEN name='cap' THEN CAST(JSON_UNQUOTE(JSON_EXTRACT(doc,'$.v')) AS UNSIGNED) END) cap,
        MAX(CASE WHEN name='used' THEN CAST(JSON_UNQUOTE(JSON_EXTRACT(doc,'$.v')) AS UNSIGNED) END) used
        FROM prefs WHERE name IN ('cap','used') GROUP BY scope_id) d ON d.scope_id=x.id
        JOIN tb y ON y.id=x.id WHERE x.id<=2 ORDER BY x.id";
    let expected = run(&db, &mut a, query);
    assert_eq!(expected.len(), 2);
    assert_eq!(expected[0][1].to_display_string(), "42");
    assert_eq!(expected[0][2].to_display_string(), "9");
    assert_eq!(expected[1][2], Value::Null);
    run(&db, &mut a, "BEGIN");
    assert_eq!(run(&db, &mut a, &format!("{query} FOR UPDATE")), expected);
    // A nonlocking derived query reads its own snapshot. Its aggregate is
    // not a row identity, and the backing rows remain writable.
    run(
        &db,
        &mut b,
        "UPDATE prefs SET name='other' WHERE scope_id=1",
    );
    for table in ["ta", "tb"] {
        reject(
            &db,
            &mut b,
            &format!("SELECT * FROM {table} WHERE id=1 FOR UPDATE NOWAIT"),
            3572,
        );
        run(
            &db,
            &mut b,
            &format!("SELECT * FROM {table} WHERE id=3 FOR UPDATE NOWAIT"),
        );
    }
    run(&db, &mut a, "ROLLBACK");
    reject(&db, &mut a, &format!("{query} FOR UPDATE OF d"), 1235);
    run(&db, &mut a, "BEGIN");
    run(&db, &mut a, "SELECT id FROM tb WHERE id=1 FOR UPDATE");
    let rows = run(&db, &mut b, &format!("{query} FOR UPDATE SKIP LOCKED"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::Int(2));
    run(&db, &mut a, "ROLLBACK");
}

#[test]
fn limited_update_keeps_one_conversion_warning_per_candidate() {
    let (_dir, db) = fixture();
    let mut worker = client(12);
    for stmt in [
        "SET sql_mode=''",
        "CREATE TABLE labels(k VARCHAR(20))",
        "INSERT INTO labels VALUES('1abc')",
        "UPDATE ta SET v=99 WHERE v=10 AND EXISTS
         (SELECT 1 FROM labels l WHERE l.k=ta.id) LIMIT 1",
    ] {
        run(&db, &mut worker, stmt);
    }
    let warnings = run(&db, &mut worker, "SHOW WARNINGS");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0][1].to_display_string(), "1292");
    assert_eq!(
        run(&db, &mut worker, "SELECT id FROM ta WHERE v=99"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn limited_update_checks_mixed_signed_keys_without_wrapping() {
    let (_dir, db) = fixture();
    let mut owner = client(11);
    let mut worker = client(12);
    for s in [
        "CREATE TABLE jobs(id BIGINT UNSIGNED PRIMARY KEY, state INT, ctx LONGTEXT, KEY(state))",
        "CREATE TABLE leases(job BIGINT PRIMARY KEY,expiry DATETIME(3))",
        r#"INSERT INTO jobs VALUES(1,1,'{"owner":"x"}'),(18446744073709551615,1,'{"owner":"y"}')"#,
        "INSERT INTO leases VALUES(1,NOW(3)),(-1,NOW(3))",
        "BEGIN",
        "SELECT id FROM jobs WHERE id=1 FOR UPDATE",
    ] {
        run(&db, &mut owner, s);
    }
    run(
        &db,
        &mut worker,
        "UPDATE jobs SET state=2 WHERE state=1
        AND JSON_UNQUOTE(JSON_EXTRACT(ctx,'$.owner')) IS NOT NULL
        AND NOT EXISTS(SELECT 1 FROM leases l WHERE l.job=jobs.id AND l.expiry IS NOT NULL)
        AND IS_FREE_LOCK(CONCAT('w-',id))=1 LIMIT 2",
    );
    let results = run(&db, &mut worker, "SELECT id FROM jobs WHERE state=2");
    assert_eq!(results, vec![vec![Value::UInt(u64::MAX)]]);
    run(&db, &mut owner, "ROLLBACK");
}
