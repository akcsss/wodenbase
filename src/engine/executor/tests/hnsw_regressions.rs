//! Regression coverage for HNSW semantics, snapshots and lifecycle boundaries.
use super::*;

#[test]
fn vector_audit_duplicate_cluster_preserves_distinct_directions() {
    let metrics = [
        ("l2", "L2_DISTANCE"),
        ("cosine", "COSINE_DISTANCE"),
        ("dot", "MAX_INNER_PRODUCT_DISTANCE"),
    ];
    for (backend, mode, incremental) in [
        ("memory", "auto", false),
        ("memory", "auto", true),
        ("paged", "auto", false),
        ("paged", "chunked", false),
        ("paged", "auto", true),
    ] {
        let _env = HnswEnv::set(&[
            ("WB_VECTOR_STORAGE", backend),
            ("WB_HNSW_BULK_MODE", mode),
            ("WB_HNSW_BRUTE_THRESHOLD", "0"),
            ("WB_HNSW_BRUTE_FILTER_ROWS", "0"),
        ]);
        let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
        let preparation = crate::platform::fs::FixtureSyncBatch::new(dir.path()).unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE audit_dup(id INT PRIMARY KEY,v VECTOR(4) NOT NULL)")
            .unwrap();
        // Keep the full duplicate cluster, all build modes and construction
        // budgets. Three independent metric indexes share their input heap;
        // incremental cases still maintain each graph in twelve insert batches.
        let create = || {
            for (metric, _) in metrics {
                engine.execute(&format!("CREATE INDEX vi_{metric} ON audit_dup(v) USING HNSW WITH(metric={metric},m=8,ef_construction=64)")).unwrap();
            }
        };
        if incremental {
            create();
        }
        for start in (0..2400).step_by(200) {
            let values = (start..start + 200)
                .map(|id| {
                    let vector = if id < 2280 {
                        "1,0,0,0".into()
                    } else {
                        format!("0,{},{},{}", 50 + id % 40, 51 + id % 30, 52 + id % 20)
                    };
                    format!("({id},'[{vector}]')")
                })
                .collect::<Vec<_>>()
                .join(",");
            engine
                .execute(&format!("INSERT INTO audit_dup VALUES{values}"))
                .unwrap();
        }
        if !incremental {
            create();
        }
        preparation.finish().unwrap();
        let mut session = SessionContext::default();
        engine
            .execute_with_session(&mut session, "SET wb_hnsw_ef_search=256")
            .unwrap();
        engine
            .execute_with_session(&mut session, "SET wb_hnsw_ef_dynamic_factor=0")
            .unwrap();
        let check = |engine: &StorageQueryEngine, session: &mut SessionContext, stage: &str| {
            for (metric, distance) in metrics {
                let index = format!("vi_{metric}");
                let query = format!("SELECT id FROM audit_dup FORCE INDEX({index}) ORDER BY {distance}(v,'[0,60,60,60]') LIMIT 100");
                let QueryResponse::ResultSet(plan) = engine
                    .execute_with_session(session, &format!("EXPLAIN {query}"))
                    .unwrap()
                else {
                    panic!("expected EXPLAIN rows")
                };
                let key = plan
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case("key"))
                    .unwrap();
                assert!(
                    plan.rows
                        .iter()
                        .any(|row| row[key].to_display_string() == index),
                    "{index}: {:?}",
                    plan.rows
                );
                let found = id_list_session(engine, session, &query);
                assert_eq!(
                    found.len(),
                    100,
                    "{backend}/{mode}/{incremental}/{metric}/{stage}"
                );
                assert!(
                    found.iter().all(|&id| id >= 2280),
                    "{backend}/{mode}/{incremental}/{metric}/{stage}: {found:?}"
                );
            }
        };
        check(&engine, &mut session, "initial");
        engine.execute("OPTIMIZE TABLE audit_dup").unwrap();
        check(&engine, &mut session, "rebuilt");
        engine.checkpoint().unwrap();
        drop(engine);
        let engine = open_strict_test_engine(dir.path());
        check(&engine, &mut session, "reopened");
    }
}

#[test]
fn vector_audit_query_text_and_null_order_follow_scalar_semantics() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE audit_query(id INT PRIMARY KEY,v VECTOR(4))")
            .unwrap();
        engine.execute("INSERT INTO audit_query VALUES(1,'[1,0,0,0]'),(2,'[0,1,0,0]'),(3,NULL),(4,'[0,0,0,0]')").unwrap();
        for indexed in [false, true] {
            if indexed {
                engine
                    .execute("DELETE FROM audit_query WHERE v IS NULL")
                    .unwrap();
                engine
                    .execute("ALTER TABLE audit_query MODIFY v VECTOR(4) NOT NULL")
                    .unwrap();
                engine
                    .execute("CREATE INDEX vi ON audit_query(v) USING HNSW")
                    .unwrap();
            }
            for hint in ["", "/*+ NO_VECTOR_INDEX() */"] {
                assert!(engine.execute(&format!("SELECT {hint} id FROM audit_query ORDER BY L2_DISTANCE(v,'abcdefghijklmnop') LIMIT 2")).is_err(), "{backend}/{indexed}/{hint}: invalid text accepted");
                for distance in ["L2_DISTANCE", "COSINE_DISTANCE"] {
                    for nulls in ["FIRST", "LAST"] {
                        let order = format!("{distance}(v,'[1,0,0,0]') NULLS {nulls}");
                        let actual = id_list(
                            &engine,
                            &format!("SELECT {hint} id FROM audit_query ORDER BY {order} LIMIT 2"),
                        );
                        let expected = id_list(
                            &engine,
                            &format!(
                                "SELECT id FROM audit_query WHERE id>0 ORDER BY {order} LIMIT 2"
                            ),
                        );
                        assert_eq!(actual, expected, "{backend}/{indexed}/{hint}/{order}");
                    }
                }
            }
        }
        for sql in [
            "DROP INDEX vi ON audit_query",
            "DELETE FROM audit_query WHERE id=4",
            "CREATE INDEX vi ON audit_query(v) USING HNSW WITH(metric=cosine)",
        ] {
            engine.execute(sql).unwrap();
        }
        let cosine =
            "SELECT id FROM audit_query ORDER BY COSINE_DISTANCE(v,'[1,0,0,0]') NULLS LAST LIMIT 2";
        assert!(explain_mentions_vector_index(&engine, cosine));
        assert_eq!(id_list(&engine, cosine), [1, 2]);
    }
}

#[test]
fn vector_audit_rebuild_keeps_existing_reader_handle_valid() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE audit_rebuild(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
            .unwrap();
        engine
            .execute("INSERT INTO audit_rebuild VALUES(1,'[1,0]'),(2,'[2,0]')")
            .unwrap();
        engine
            .execute("CREATE INDEX vi ON audit_rebuild(v) USING HNSW")
            .unwrap();
        let table = engine.database().table("audit_rebuild").unwrap();
        let index = table
            .indexes
            .iter()
            .find(|index| index.is_vector())
            .unwrap();
        let old = engine
            .database()
            .vector_graph_get_or_build(&table, index)
            .unwrap();
        engine
            .database()
            .rebuild_vector_for_test(&table, index, table.id)
            .unwrap();
        old.ensure_valid().unwrap();
        engine.checkpoint().unwrap();
        let found = old
            .search(
                &crate::engine::vector::codec::from_f32(&[1.0, 0.0]),
                crate::engine::vector::VectorSearchRequest {
                    candidate_limit: 1,
                    rerank_limit: 1,
                    effort: crate::engine::vector::VectorSearchEffort::Hnsw { ef: 64 },
                },
            )
            .unwrap();
        assert_eq!(found.candidates.len(), 1);
        assert_eq!(found.candidates[0].1, 0.0);
    }
}

#[test]
fn vector_audit_cancelled_cold_load_preserves_finalized_file() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = std::sync::Arc::new(open_strict_test_engine(dir.path()));
    engine
        .execute("CREATE TABLE audit_cold(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    engine
        .execute("INSERT INTO audit_cold VALUES(1,'[1,0]'),(2,'[2,0]')")
        .unwrap();
    engine
        .execute("CREATE INDEX vi ON audit_cold(v) USING HNSW")
        .unwrap();
    let table = engine.database().table("audit_cold").unwrap();
    let index = table
        .indexes
        .iter()
        .find(|index| index.is_vector())
        .unwrap();
    engine.database().evict_table_vector_graphs(table.id);
    let db = engine.database().clone();
    let table_id = table.id;
    *crate::storage::VECTOR_BUILD_BEFORE_PUBLISH_HOOK.lock() = Some(Box::new(move || {
        db.evict_table_vector_graphs(table_id);
    }));
    assert!(engine
        .database()
        .vector_graph_get_or_build(&table, index)
        .is_err());
    engine.checkpoint().unwrap();
    engine
        .database()
        .vector_graph_get_or_build(&table, index)
        .unwrap();
    drop(engine);
    let engine = open_strict_test_engine(dir.path());
    assert_eq!(
        id_list(
            &engine,
            "SELECT id FROM audit_cold ORDER BY L2_DISTANCE(v,'[1,0]') LIMIT 1"
        ),
        [1]
    );
}

#[test]
fn vector_audit_replica_replaces_retirement_snapshots() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine.database().vector_reader_timeout_for_test();
    engine
        .execute("CREATE TABLE audit_retire(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
        .unwrap();
    engine
        .execute("CREATE INDEX vi ON audit_retire(v) USING HNSW")
        .unwrap();
    let table = engine.database().table("audit_retire").unwrap();
    let index = table
        .indexes
        .iter()
        .find(|index| index.is_vector())
        .unwrap();
    engine.database().set_physical_replica_mode(true).unwrap();
    for scn in 1..=64 {
        engine
            .database()
            .install_vector_retirement_snapshot_for_test(&table, index, scn / 8 + 1, Some(scn))
            .unwrap();
        assert_eq!(engine.database().pending_vector_retirements_for_test(), 1);
    }
    engine
        .database()
        .install_vector_retirement_snapshot_for_test(&table, index, 1, None)
        .unwrap();
    assert_eq!(engine.database().pending_vector_retirements_for_test(), 0);
    engine.checkpoint().unwrap();
    drop(engine);
    let engine = open_strict_test_engine(dir.path());
    assert_eq!(engine.database().pending_vector_retirements_for_test(), 0);
}

#[test]
fn vector_audit_checkpoint_skips_index_dropped_after_capture() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
        let engine = std::sync::Arc::new(open_strict_test_engine(dir.path()));
        engine
            .execute("CREATE TABLE audit_checkpoint(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
            .unwrap();
        engine
            .execute("INSERT INTO audit_checkpoint VALUES(1,'[1,0]')")
            .unwrap();
        engine
            .execute("CREATE INDEX vi ON audit_checkpoint(v) USING HNSW")
            .unwrap();
        let ddl = engine.clone();
        *crate::storage::VECTOR_CHECKPOINT_AFTER_CAPTURE_HOOK.lock() = Some(Box::new(move || {
            ddl.execute("DROP INDEX vi ON audit_checkpoint").unwrap();
        }));
        engine.database().vector_graph_persist_all_dirty(0).unwrap();
        engine.checkpoint().unwrap();
    }
}

fn environment(backend: &str, cold: bool) -> HnswEnv {
    HnswEnv::set(&[
        ("WB_VECTOR_STORAGE", backend),
        ("WB_HNSW_BRUTE_THRESHOLD", "0"),
        ("WB_HNSW_BRUTE_FILTER_ROWS", "0"),
        ("WB_HNSW_COMPACT_DISABLE", "1"),
        ("WB_HNSW_BUILD_ON_DDL", if cold { "0" } else { "1" }),
    ])
}

#[test]
fn relational_topk_never_truncates_aggregate_distinct_join_or_window() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY, emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[0,0]'),(2,'[0,0]'),(3,'[1,0]'),(4,'[2,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
            "CREATE TABLE rhs(id INT PRIMARY KEY)",
            "INSERT INTO rhs VALUES(4)",
        ] {
            engine.execute(sql).unwrap();
        }
        let distinct = rows(
            &engine,
            "SELECT DISTINCT DISTANCE(emb,'[0,0]') d FROM items ORDER BY d LIMIT 3",
        );
        assert_eq!(distinct.len(), 3, "{backend}: {distinct:?}");
        assert_eq!(
            cell(
                &engine,
                "SELECT COUNT(*) FROM items GROUP BY emb ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"
            ),
            "2"
        );
        assert_eq!(id_list(&engine,"SELECT items.id FROM items JOIN rhs ON items.id=rhs.id ORDER BY DISTANCE(items.emb,'[0,0]') LIMIT 1"),[4]);
        assert_eq!(
            cell(
                &engine,
                "SELECT COUNT(*) OVER() FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"
            ),
            "4"
        );
    }
}

#[test]
fn inplace_update_preserves_old_snapshot_nearest_neighbor() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[0,0]'),(2,'[10,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
        ] {
            engine.execute(sql).unwrap();
        }
        let query = "SELECT id FROM items ORDER BY DISTANCE(emb,'[4.9,0]') LIMIT 1";
        let mut reader = SessionContext::default();
        engine
            .execute_with_session(
                &mut reader,
                "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            )
            .unwrap();
        engine.execute_with_session(&mut reader, "BEGIN").unwrap();
        assert_eq!(id_list_session(&engine, &mut reader, query), [1]);
        engine
            .execute("UPDATE items SET emb='[-4,0]' WHERE id=1")
            .unwrap();
        assert_eq!(id_list(&engine, query), [2]);
        assert_eq!(
            id_list_session(&engine, &mut reader, query),
            [1],
            "{backend}"
        );
        engine.execute_with_session(&mut reader, "COMMIT").unwrap();
    }
}

#[test]
fn cold_build_resolves_uncommitted_delete_and_update_undo() {
    for backend in ["memory", "paged"] {
        for mutation in [
            "DELETE FROM items WHERE id=1",
            "UPDATE items SET emb='[1000,0]' WHERE id=1",
        ] {
            let _env = environment(backend, true);
            let dir = tempfile::tempdir().unwrap();
            let engine = open_strict_test_engine(dir.path());
            for sql in [
                "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
                "INSERT INTO items VALUES(1,'[0,0]'),(2,'[10,0]')",
                "CREATE INDEX hv ON items(emb) USING HNSW",
            ] {
                engine.execute(sql).unwrap();
            }
            let mut writer = SessionContext::default();
            engine.execute_with_session(&mut writer, "BEGIN").unwrap();
            engine.execute_with_session(&mut writer, mutation).unwrap();
            let query = "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 2";
            assert_eq!(id_list(&engine, query), [1, 2], "{backend}/{mutation}");
            engine
                .execute_with_session(&mut writer, "ROLLBACK")
                .unwrap();
            assert_eq!(id_list(&engine, query), [1, 2]);
        }
    }
}

#[test]
fn duplicate_vectors_keep_full_effort_coverage_and_filtered_row_targets() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)")
            .unwrap();
        let values = (1..=256)
            .map(|id| format!("({id},'[1,1]')"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO items VALUES{values}"))
            .unwrap();
        engine
            .execute("CREATE INDEX hv ON items(emb) USING HNSW")
            .unwrap();
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM items ORDER BY DISTANCE(emb,'[1,1]') LIMIT 256"
            )
            .len(),
            256,
            "{backend}"
        );
        let found = id_list(
            &engine,
            "SELECT id FROM items WHERE id>200 ORDER BY DISTANCE(emb,'[1,1]') LIMIT 5",
        );
        assert_eq!(found.len(), 5, "{backend}");
        assert!(found.iter().all(|&id| id > 200));
        // Exercise incremental duplicate insertion after the cold topology.
        engine
            .execute("INSERT INTO items VALUES(999,'[1,1]')")
            .unwrap();
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM items WHERE id=999 ORDER BY DISTANCE(emb,'[1,1]') LIMIT 1"
            ),
            [999]
        );
    }
}

#[test]
fn finite_extremes_have_valid_distances_and_index_ordering() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        let l2: f64 = cell(&engine, "SELECT L2_DISTANCE('[3e30,0]','[0,0]')")
            .parse()
            .unwrap();
        assert!((l2 / 3e30 - 1.0).abs() < 1e-6);
        let cosine: f64 = cell(&engine, "SELECT COSINE_DISTANCE('[1e30,1e30]','[1e30,0]')")
            .parse()
            .unwrap();
        assert!((cosine - (1.0 - 2f64.sqrt().recip())).abs() < 1e-6);
        assert_eq!(
            cell(&engine, "SELECT COSINE_DISTANCE('[1e-30,0]','[1e-30,0]')"),
            "0"
        );
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[3e30,0]'),(2,'[2e30,0]'),(3,'[1e30,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
        ] {
            engine.execute(sql).unwrap();
        }
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 3"
            ),
            [3, 2, 1],
            "{backend}"
        );
        assert_eq!(id_list(&engine,"SELECT /*+ HNSW_EF(18446744073709551615) */ id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"),[3]);
        engine
            .execute("CREATE INDEX hd ON items(emb) USING HNSW WITH (metric=dot)")
            .unwrap();
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM items ORDER BY DISTANCE(emb,'[1e30,0]','DOT') LIMIT 3"
            ),
            [1, 2, 3]
        );
        for sql in [
            "CREATE TABLE directions(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO directions VALUES(1,'[1e30,0]'),(2,'[0,1e-30]'),(3,'[-1e30,0]')",
            "CREATE INDEX hc ON directions(emb) USING HNSW WITH (metric=cosine)",
        ] {
            engine.execute(sql).unwrap();
        }
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM directions ORDER BY COSINE_DISTANCE(emb,'[1e-30,0]') LIMIT 3"
            ),
            [1, 2, 3]
        );
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM directions ORDER BY COSINE_DISTANCE(emb,'[0,1e30]') LIMIT 1"
            ),
            [2]
        );
    }
}

#[test]
fn paged_layout_is_rejected_before_ddl_publication() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine
        .execute("CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(3500) NOT NULL)")
        .unwrap();
    let error = engine
        .execute("CREATE INDEX hv ON items(emb) USING HNSW")
        .unwrap_err();
    assert!(error.message().contains("capacity"), "{error:?}");
}

#[test]
fn paged_commit_markers_and_borrowed_handle_invalidation_are_coherent() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for sql in [
        "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
        "INSERT INTO items VALUES(1,'[1,0]')",
        "CREATE INDEX hv ON items(emb) USING HNSW",
    ] {
        engine.execute(sql).unwrap();
    }
    let table = engine.database().table("items").unwrap();
    let index = table.indexes.iter().find(|i| i.is_vector()).unwrap();
    let graph = engine
        .database()
        .vector_graph_get_or_build(&table, index)
        .unwrap();
    let crate::engine::vector::VectorGraph::Paged(paged) = graph.as_ref() else {
        panic!("paged graph required")
    };
    graph.begin_transaction_delta(123).unwrap();
    graph.begin_transaction_delta(456).unwrap();
    assert!(!paged.is_finalized());
    graph.finish_committed_delta(123, 1).unwrap();
    assert!(!paged.is_finalized());
    graph.finish_committed_delta(456, 2).unwrap();
    assert!(paged.is_finalized());
    graph.invalidate();
    assert!(graph
        .search(
            &crate::engine::vector::codec::from_f32(&[0.0, 0.0]),
            crate::engine::vector::VectorSearchRequest {
                candidate_limit: 1,
                rerank_limit: 1,
                effort: crate::engine::vector::VectorSearchEffort::Hnsw { ef: 64 }
            }
        )
        .is_err());
}

#[test]
fn concurrent_cold_readers_share_one_build_owner() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, true);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[1,0]'),(2,'[2,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
        ] {
            engine.execute(sql).unwrap();
        }
        let table = engine.database().table("items").unwrap();
        let index = table
            .indexes
            .iter()
            .find(|i| i.is_vector())
            .unwrap()
            .clone();
        engine.database().evict_table_vector_graphs(table.id);
        let scans = crate::storage::Database::vector_build_heap_scans_for_test();
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *crate::storage::VECTOR_BUILD_BEFORE_PUBLISH_HOOK.lock() = Some(Box::new(move || {
            reached_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        }));
        let db = engine.database().clone();
        let first_table = table.clone();
        let first_index = index.clone();
        let first =
            std::thread::spawn(move || db.vector_graph_get_or_build(&first_table, &first_index));
        reached_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let db = engine.database().clone();
        let second = std::thread::spawn(move || {
            let result = db.vector_graph_get_or_build(&table, &index);
            finished_tx.send(()).unwrap();
            result
        });
        let completed_before_owner =
            finished_rx.recv_timeout(std::time::Duration::from_millis(100));
        release_tx.send(()).unwrap();
        let first = first.join().unwrap().unwrap();
        let second = second.join().unwrap().unwrap();
        assert!(
            completed_before_owner.is_err(),
            "{backend}: second builder bypassed owner"
        );
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert_eq!(
            crate::storage::Database::vector_build_heap_scans_for_test(),
            scans
        );
    }
}

#[test]
fn partitioned_cold_build_resolves_undo_in_the_owning_storage() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, true);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in ["CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL) PARTITION BY RANGE(id)(PARTITION p0 VALUES LESS THAN(10),PARTITION p1 VALUES LESS THAN MAXVALUE)","INSERT INTO items VALUES(1,'[1000,0]'),(11,'[0,0]')","CREATE INDEX hv ON items(emb) USING HNSW"] {engine.execute(sql).unwrap();}
        let mut writer = SessionContext::default();
        engine.execute_with_session(&mut writer, "BEGIN").unwrap();
        engine
            .execute_with_session(&mut writer, "DELETE FROM items WHERE id=11")
            .unwrap();
        assert_eq!(
            id_list(
                &engine,
                "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"
            ),
            [11],
            "{backend}"
        );
        engine
            .execute_with_session(&mut writer, "ROLLBACK")
            .unwrap();
    }
}

#[test]
fn failed_paged_commit_returns_error_and_keeps_its_durable_fence() {
    use crate::engine::vector::graph::FAIL_PAGED_WRITES_FOR_TEST;
    use std::sync::atomic::Ordering;
    let _env = environment("paged", false);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for sql in [
        "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
        "INSERT INTO items VALUES(1,'[10,0]')",
        "CREATE INDEX hv ON items(emb) USING HNSW",
    ] {
        engine.execute(sql).unwrap();
    }
    FAIL_PAGED_WRITES_FOR_TEST.store(true, Ordering::Release);
    let inserted = engine.execute("INSERT INTO items VALUES(2,'[0,0]')");
    FAIL_PAGED_WRITES_FOR_TEST.store(false, Ordering::Release);
    let err = inserted.unwrap_err();
    assert!(err.message().contains("committed WAL decision"), "{err:?}");
    assert!(engine.database().ensure_operational().is_err());
    assert!(engine.checkpoint().is_err());
    let files = find_hvec_files(dir.path());
    assert_eq!(files.len(), 1);
    let evidence = std::fs::read(&files[0]).unwrap();
    drop(engine);
    let mut config = memory_test_storage_config();
    config.durability = crate::storage::DurabilityMode::Strict;
    assert!(
        StorageQueryEngine::open_with_storage_config_without_background_workers(dir.path(), config)
            .is_err()
    );
    assert_eq!(std::fs::read(&files[0]).unwrap(), evidence);
}

#[test]
fn memory_snapshot_with_only_tombstones_is_not_relinked_as_a_fresh_graph() {
    let _env = environment("memory", false);
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[1,0]'),(2,'[2,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
            "DELETE FROM items",
        ] {
            engine.execute(sql).unwrap();
        }
        engine.checkpoint().unwrap();
    }
    let engine = open_strict_test_engine(dir.path());
    engine.database().vector_graph_warm_all_for_test();
    assert!(id_list(
        &engine,
        "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"
    )
    .is_empty());
    assert_eq!(
        engine
            .database()
            .hnsw_stats_for_test("items", "hv")
            .unwrap()
            .1,
        0
    );
    engine
        .execute("INSERT INTO items VALUES(3,'[3,0]')")
        .unwrap();
    assert_eq!(
        id_list(
            &engine,
            "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 1"
        ),
        [3]
    );
}

#[test]
fn partition_fanout_respects_one_global_candidate_budget() {
    let _env = environment("paged", true);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine.execute("CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL) PARTITION BY RANGE(id)(PARTITION p0 VALUES LESS THAN(10),PARTITION p1 VALUES LESS THAN MAXVALUE)").unwrap();
    let values = (0..20)
        .map(|id| format!("({id},'[{id},0]')"))
        .collect::<Vec<_>>()
        .join(",");
    engine
        .execute(&format!("INSERT INTO items VALUES{values}"))
        .unwrap();
    engine
        .execute("CREATE INDEX hv ON items(emb) USING HNSW")
        .unwrap();
    let table = engine.database().table("items").unwrap();
    engine.database().evict_table_vector_graphs(table.id);
    let mut session = SessionContext::default();
    engine
        .execute_with_session(&mut session, "SET wb_hnsw_max_scan_tuples=16")
        .unwrap();
    let found = id_list_session(
        &engine,
        &mut session,
        "SELECT id FROM items ORDER BY DISTANCE(emb,'[0,0]') LIMIT 10",
    );
    assert_eq!(found, (0..10).collect::<Vec<_>>());
    assert!(
        engine.database().vector_index_runtime_stats().is_empty(),
        "fanout exceeding the global budget should finish exactly before starting cold graphs"
    );
}

#[test]
fn cold_build_commit_tail_cannot_reorder_an_existing_snapshot() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, true);
        let dir = tempfile::tempdir().unwrap();
        let engine = std::sync::Arc::new(open_strict_test_engine(dir.path()));
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,emb VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[0,0]'),(2,'[10,0]')",
            "CREATE INDEX hv ON items(emb) USING HNSW",
        ] {
            engine.execute(sql).unwrap();
        }
        let mut reader = SessionContext::default();
        for sql in [
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "BEGIN",
            "SELECT COUNT(*) FROM items",
        ] {
            engine.execute_with_session(&mut reader, sql).unwrap();
        }
        let writer = engine.clone();
        *crate::storage::VECTOR_BUILD_BEFORE_PUBLISH_HOOK.lock() = Some(Box::new(move || {
            writer
                .execute("UPDATE items SET emb='[-4,0]' WHERE id=1")
                .unwrap();
        }));
        let table = engine.database().table("items").unwrap();
        let index = table
            .indexes
            .iter()
            .find(|index| index.is_vector())
            .unwrap();
        engine
            .database()
            .rebuild_vector_for_test(&table, index, table.id)
            .unwrap();
        let query = "SELECT id FROM items ORDER BY DISTANCE(emb,'[4.9,0]') LIMIT 1";
        assert_eq!(
            id_list_session(&engine, &mut reader, query),
            [1],
            "{backend}: old snapshot after cold replay"
        );
        engine.execute_with_session(&mut reader, "COMMIT").unwrap();
        assert_eq!(id_list(&engine, query), [2]);
    }
}

fn assert_current_topk_with_pinned_versions(
    metric: &str,
    values: &str,
    changes: &[&str],
    order: &str,
    expected: i64,
) {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE items(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
            .unwrap();
        engine
            .execute(&format!("INSERT INTO items VALUES {values}"))
            .unwrap();
        engine
            .execute(&format!(
                "CREATE INDEX hv ON items(v) USING HNSW WITH(metric={metric})"
            ))
            .unwrap();
        let query = format!("SELECT /*+ HNSW_EF(128) */ id FROM items ORDER BY {order} LIMIT 1");
        assert!(explain_mentions_vector_index(&engine, &query));
        let mut reader = SessionContext::default();
        for sql in [
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
            "BEGIN",
        ] {
            engine.execute_with_session(&mut reader, sql).unwrap();
        }
        let old = id_list_session(&engine, &mut reader, &query);
        let mut writer = SessionContext::default();
        engine.execute_with_session(&mut writer, "BEGIN").unwrap();
        for sql in changes {
            engine.execute_with_session(&mut writer, sql).unwrap();
        }
        engine.execute_with_session(&mut writer, "COMMIT").unwrap();
        assert_eq!(id_list_session(&engine, &mut reader, &query), old);
        for suffix in ["", " OFFSET 1"] {
            let sql = format!("{query}{suffix}");
            let exact = id_list(&engine, &sql.replace("HNSW_EF(128)", "NO_VECTOR_INDEX"));
            if suffix.is_empty() {
                assert_eq!(exact, [expected]);
            }
            for mode in ["strict_order", "relaxed_order", "off"] {
                engine
                    .execute_with_session(
                        &mut writer,
                        &format!("SET wb_hnsw_iterative_scan='{mode}'"),
                    )
                    .unwrap();
                assert_eq!(
                    id_list_session(&engine, &mut writer, &sql),
                    exact,
                    "{backend} {mode} {sql}"
                );
                let filtered = sql.replace("FROM items", "FROM items WHERE id>0");
                assert_eq!(
                    id_list_session(&engine, &mut writer, &filtered),
                    exact,
                    "{backend} {mode} {filtered}"
                );
            }
        }
        engine.execute_with_session(&mut reader, "COMMIT").unwrap();
        assert_eq!(id_list(&engine, &query), [expected]);
        engine.checkpoint().unwrap();
        drop(engine);
        let reopened = open_strict_test_engine(dir.path());
        assert_eq!(id_list(&reopened, &query), [expected]);
    }
}

#[test]
fn hnsw_visible_rank_dot_displaced_winner() {
    assert_current_topk_with_pinned_versions(
        "dot",
        "(1,'[1000,0]'),(2,'[900,0]'),(3,'[500,0]')",
        &["UPDATE items SET v='[-1000,0]' WHERE id=1"],
        "DOT_PRODUCT(v,'[1,0]') DESC",
        2,
    );
}

#[test]
fn hnsw_visible_rank_l2_close_scores() {
    assert_current_topk_with_pinned_versions(
        "l2",
        "(1,'[1,0]'),(2,'[1.0001,0]'),(3,'[10,0]')",
        &["UPDATE items SET v='[1.0002,0]' WHERE id=1"],
        "L2_DISTANCE(v,'[0,0]')",
        2,
    );
}

#[test]
fn hnsw_visible_rank_l2_superseded_pool() {
    let values = (1..=40)
        .map(|id| format!("({id},'[{id},0]')"))
        .collect::<Vec<_>>()
        .join(",");
    assert_current_topk_with_pinned_versions(
        "l2",
        &values,
        &["UPDATE items SET v='[999,0]' WHERE id<=32"],
        "L2_DISTANCE(v,'[0,0]')",
        33,
    );
}

#[test]
fn hnsw_visible_rank_uncommitted_intermediate_coordinate() {
    assert_current_topk_with_pinned_versions(
        "dot",
        "(1,'[1,0]'),(2,'[2,0]'),(3,'[3,0]')",
        &[
            "UPDATE items SET v='[999,0]' WHERE id=1",
            "UPDATE items SET v='[1,0]' WHERE id=1",
        ],
        "DOT_PRODUCT(v,'[1,0]') DESC",
        3,
    );
}

#[test]
fn hnsw_visible_rank_cosine_displaced_winner() {
    assert_current_topk_with_pinned_versions(
        "cosine",
        "(1,'[1,0]'),(2,'[1,1]'),(3,'[0,1]')",
        &["UPDATE items SET v='[-1,0]' WHERE id=1"],
        "COSINE_DISTANCE(v,'[1,0]')",
        2,
    );
}

fn assert_mixed_probe_order(metric: &str, a: &[f32], b: &[f32], probe: &[f32]) {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute(&format!(
                "CREATE TABLE items(id INT PRIMARY KEY,v VECTOR({}) NOT NULL)",
                a.len()
            ))
            .unwrap();
        // More than the minimum rerank pool share a rounded FLOAT32 score.
        let mut values = (1..=40)
            .map(|id| format!("({id},'{}')", vec_text(a)))
            .collect::<Vec<_>>();
        values.push(format!("(41,'{}')", vec_text(b)));
        engine
            .execute(&format!("INSERT INTO items VALUES {}", values.join(",")))
            .unwrap();
        engine
            .execute(&format!(
                "CREATE INDEX hv ON items(v) USING HNSW WITH(metric={metric})"
            ))
            .unwrap();
        for ty in ["INT8", "FLOAT16", "BFLOAT16"] {
            let constant = format!("TO_VECTOR('{}','{ty}')", vec_text(probe));
            for args in [format!("v,{constant}"), format!("{constant},v")] {
                let expr = format!("DISTANCE({args},'{metric}')");
                for filter in ["", " WHERE id>0"] {
                    let sql = format!(
                        "SELECT /*+ HNSW_EF(128) */ id FROM items{filter} ORDER BY {expr} LIMIT 1"
                    );
                    if filter.is_empty() {
                        assert!(explain_mentions_vector_index(&engine, &sql));
                    }
                    assert_eq!(
                        id_list(&engine, &sql.replace("HNSW_EF(128)", "NO_VECTOR_INDEX")),
                        [41]
                    );
                    assert_eq!(id_list(&engine, &sql), [41], "{backend} {sql}");
                }
            }
        }
    }
}

#[test]
fn hnsw_visible_rank_mixed_cosine() {
    assert_mixed_probe_order("cosine", &[1., 0.0001], &[1., 0.], &[1., 0.]);
}

#[test]
fn hnsw_visible_rank_mixed_l2() {
    let mut b = [0.; 65];
    b[0] = 10000.;
    let mut a = b;
    a[64] = 1.;
    assert_mixed_probe_order("l2", &a, &b, &[0.; 65]);
}

#[test]
fn hnsw_visible_rank_mixed_dot() {
    let mut a = [0.; 129];
    a[0] = 100_000_000.;
    let mut b = a;
    b[128] = 1.;
    let mut probe = [0.; 129];
    probe[0] = 1.;
    probe[128] = 1.;
    assert_mixed_probe_order("dot", &a, &b, &probe);
}

#[test]
fn hnsw_visible_rank_rebound_probe_and_memo() {
    use crate::engine::api::QueryEngine as _;
    use crate::engine::params::with_params;
    use crate::vector::VectorDataType;
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)",
            "INSERT INTO items VALUES(1,'[1,0.0001]'),(2,'[1,0]'),(3,'[0,1]')",
            "CREATE INDEX hv ON items(v) USING HNSW WITH(metric=cosine)",
        ] {
            engine.execute(sql).unwrap();
        }
        let mut session = SessionContext::default();
        let sql = "SELECT /*+ HNSW_EF(128) */ id FROM items ORDER BY COSINE_DISTANCE(v,?) LIMIT 1";
        let stmt = engine.prepare_cached(&mut session, sql, 1).unwrap();
        for cache in ["ON", "OFF", "ON"] {
            engine
                .execute_with_session(&mut session, &format!("SET wb_vector_query_cache={cache}"))
                .unwrap();
            for (ty, text, expected) in [
                (VectorDataType::Int8, "[1,0]", 2),
                (VectorDataType::Float32, "[0,1]", 3),
                (VectorDataType::Float16, "[1,0]", 2),
            ] {
                let probe = crate::engine::vector::codec::coerce_value(
                    Value::String(text.into()),
                    ty,
                    None,
                )
                .unwrap();
                let result = with_params(vec![Value::Vector(probe)], || {
                    engine
                        .execute_prepared_statement(&mut session, sql, (*stmt).clone())
                        .unwrap()
                        .unwrap()
                });
                let QueryResponse::ResultSet(rs) = result.materialize().unwrap() else {
                    panic!("expected result set")
                };
                assert_eq!(rs.rows.len(), 1);
                assert_eq!(
                    rs.rows[0][0].to_display_string(),
                    expected.to_string(),
                    "{backend}/{cache}/{ty}"
                );
            }
        }
    }
}

#[test]
fn hnsw_visible_rank_repeated_versions_cannot_fill_limit() {
    // Every entry in the original rerank pool can refer to one logical row.
    let mut changes = (1..=34)
        .map(|i| format!("UPDATE items SET v='[0.{i:02},0]' WHERE id=1"))
        .collect::<Vec<_>>();
    changes.push("UPDATE items SET v='[999,0]' WHERE id=1".into());
    let sql = changes.iter().map(String::as_str).collect::<Vec<_>>();
    assert_current_topk_with_pinned_versions(
        "l2",
        "(1,'[1,0]'),(2,'[2,0]'),(3,'[3,0]')",
        &sql,
        "L2_DISTANCE(v,'[0,0]')",
        2,
    );
}

#[test]
fn hnsw_visible_rank_displaced_bounded_frontier() {
    // The nearest physical entries can all belong to rows that moved away.
    // Keep the rest of the graph outside the initial search width.
    let values = (1..=170)
        .map(|id| format!("({id},'[{},1]')", 1000 - id))
        .collect::<Vec<_>>()
        .join(",");
    assert_current_topk_with_pinned_versions(
        "dot",
        &values,
        &["UPDATE items SET v='[-1,0]' WHERE id<=34"],
        "DOT_PRODUCT(v,'[1,0]') DESC",
        35,
    );
}

#[test]
fn hnsw_commit_coalesces_final_row_after_savepoint() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE items(id INT PRIMARY KEY,active INT, v VECTOR(2,INT8) NOT NULL)",
            "INSERT INTO items VALUES(1,1,'[1,0]'),(2,0,'[2,0]'),(3,1,'[3,0]')",
            "CREATE INDEX idx_emb ON items(v) USING HNSW",
            "CREATE INDEX part ON items(v) USING HNSW WHERE active=1",
        ] {
            engine.execute(sql).unwrap();
        }
        let mut writer = SessionContext::default();
        engine.execute_with_session(&mut writer, "BEGIN").unwrap();
        for i in 2..12 {
            engine
                .execute_with_session(
                    &mut writer,
                    &format!("UPDATE items SET v='[{i},0]' WHERE id=1"),
                )
                .unwrap();
        }
        for sql in [
            "UPDATE items SET active=0 WHERE id=1",
            "UPDATE items SET active=1 WHERE id=2",
            "UPDATE items SET v='[10,0]' WHERE id=2",
            "UPDATE items SET v='[12,0]' WHERE id=3",
            "UPDATE items SET v='[3,0]' WHERE id=3",
            "SAVEPOINT keep",
            "DELETE FROM items WHERE id=1",
            "UPDATE items SET active=0 WHERE id=2",
            "ROLLBACK TO SAVEPOINT keep",
        ] {
            engine.execute_with_session(&mut writer, sql).unwrap();
        }
        let top =
            "SELECT /*+ HNSW_EF(128) */ id FROM items ORDER BY L2_DISTANCE(v,'[11,0]') LIMIT 1";
        let filtered = top.replace("items ORDER", "items WHERE active=1 ORDER");
        assert_eq!(id_list_session(&engine, &mut writer, top), [1]);
        assert_eq!(id_list_session(&engine, &mut writer, &filtered), [2]);
        engine.execute_with_session(&mut writer, "COMMIT").unwrap();
        assert_eq!(hnsw_stats(&engine), Some((5, 3, 2)), "{backend}");
        assert_eq!(
            engine.database().hnsw_stats_for_test("items", "part"),
            Some((3, 2, 1))
        );
        assert_eq!(id_list(&engine, top), [1]);
        assert_eq!(id_list(&engine, &filtered), [2]);
        engine.checkpoint().unwrap();
        drop(engine);
        let reopened = open_strict_test_engine(dir.path());
        assert_eq!(id_list(&reopened, top), [1]);
        assert_eq!(id_list(&reopened, &filtered), [2]);
    }
}

#[test]
fn hnsw_commit_insert_update_delete_and_xa() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE items(id INT PRIMARY KEY,v VECTOR(2) NOT NULL)")
            .unwrap();
        engine
            .execute("CREATE INDEX idx_emb ON items(v) USING HNSW")
            .unwrap();
        let mut tx = SessionContext::default();
        for sql in [
            "BEGIN",
            "INSERT INTO items VALUES(1,'[5,0]'),(2,'[6,0]'),(3,'[7,0]')",
            "UPDATE items SET v='[9,0]' WHERE id=1",
            "DELETE FROM items WHERE id=2",
            "COMMIT",
        ] {
            engine.execute_with_session(&mut tx, sql).unwrap();
        }
        assert_eq!(hnsw_stats(&engine), Some((2, 2, 0)));
        for sql in [
            "XA START 'hnsw-coalesce'",
            "UPDATE items SET v='[1,0]' WHERE id=1",
            "UPDATE items SET v='[2,0]' WHERE id=1",
            "XA END 'hnsw-coalesce'",
            "XA PREPARE 'hnsw-coalesce'",
            "XA COMMIT 'hnsw-coalesce'",
        ] {
            engine.execute_with_session(&mut tx, sql).unwrap();
        }
        assert_eq!(hnsw_stats(&engine), Some((3, 2, 1)));
        let query =
            "SELECT /*+ HNSW_EF(128) */ id FROM items ORDER BY L2_DISTANCE(v,'[0,0]') LIMIT 2";
        assert_eq!(id_list(&engine, query), [1, 3]);
    }
}

#[test]
fn hnsw_partition_budget_off_covers_each_eligible_partition() {
    for backend in ["memory", "paged"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE parts(id INT PRIMARY KEY,cat INT,v VECTOR(2) NOT NULL) PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN (10),PARTITION p1 VALUES LESS THAN MAXVALUE)",
            "INSERT INTO parts VALUES(1,1,'[9,0]'),(2,1,'[8,0]'),(11,1,'[0,0]'),(12,1,'[1,0]')",
            "CREATE INDEX hv ON parts(v) USING HNSW",
        ] {engine.execute(sql).unwrap();}
        let mut tx = SessionContext::default();
        engine
            .execute_with_session(&mut tx, "SET wb_hnsw_iterative_scan='off'")
            .unwrap();
        for cap in [1, 2, 3, 4] {
            engine
                .execute_with_session(&mut tx, &format!("SET wb_hnsw_max_scan_tuples={cap}"))
                .unwrap();
            for cond in ["cat=1", "cat=1 AND id>=10", "cat=1 AND id<10"] {
                for x in [0, 9] {
                    let query=format!("SELECT /*+ HNSW_EF(128) */ id FROM parts WHERE {cond} ORDER BY L2_DISTANCE(v,'[{x},0]') LIMIT 1");
                    let expected =
                        id_list(&engine, &query.replace("HNSW_EF(128)", "NO_VECTOR_INDEX"));
                    assert_eq!(
                        id_list_session(&engine, &mut tx, &query),
                        expected,
                        "{backend} cap={cap} {query}"
                    );
                }
            }
        }
    }
}

#[test]
fn hnsw_native_navigation_deferred_until_maintenance() {
    use crate::engine::vector::{codec, VectorGraph, VectorSearchEffort, VectorSearchRequest};
    for budget in ["64", "0"] {
        let _env = HnswEnv::set(&[
            ("WB_VECTOR_STORAGE", "paged"),
            ("WB_HNSW_QUERY_CACHE_MB", budget),
            ("WB_HNSW_BUILD_ON_DDL", "1"),
            ("WB_HNSW_COMPACT_DISABLE", "1"),
            ("WB_HNSW_BRUTE_THRESHOLD", "0"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE items(id INT PRIMARY KEY, v VECTOR(2,INT8) NOT NULL)")
            .unwrap();
        let rows = (1..=96)
            .map(|i| format!("({i},'[{i},1]')"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO items VALUES{rows}"))
            .unwrap();
        engine
            .execute("CREATE INDEX idx_emb ON items(v) USING HNSW")
            .unwrap();
        let db = engine.database();
        let table = db.table("items").unwrap();
        let index = table.indexes.iter().find(|i| i.is_vector()).unwrap();
        let graph = db.vector_graph_get_or_build(&table, index).unwrap();
        let VectorGraph::NativeHnsw(native) = graph.as_ref() else {
            panic!("expected native HNSW")
        };
        graph.prepare_query_navigation().unwrap();
        let before = native.navigation_builds_for_test();
        engine
            .execute("UPDATE items SET v='[-2,1]' WHERE id=96")
            .unwrap();
        let probe = codec::from_f32(&[30.1, 1.0]);
        let req = VectorSearchRequest {
            candidate_limit: 4,
            rerank_limit: 4,
            effort: VectorSearchEffort::Hnsw { ef: 32 },
        };
        let expected = graph.search(&probe, req).unwrap().candidates;
        let mut cursor = db
            .vector_index_open_cursor(&table, index, table.id, &probe, None)
            .unwrap();
        let found = cursor.next_batch(32, 4, false).unwrap().unwrap();
        assert_eq!(found, expected);
        assert_eq!(found.len(), 4);
        for _ in 0..4 {
            assert_eq!(graph.search(&probe, req).unwrap().candidates, expected);
        }
        assert_eq!(native.navigation_builds_for_test(), before);
        db.run_vector_maintenance_for_test();
        let after = native.navigation_builds_for_test();
        if budget == "0" {
            assert_eq!(after, before);
        } else {
            assert_eq!(after, (before.0 + 1, before.1));
        }
        db.run_vector_maintenance_for_test();
        assert_eq!(native.navigation_builds_for_test(), after);
        assert_eq!(graph.search(&probe, req).unwrap().candidates, expected);
        assert_eq!(
            id_list(
                &engine,
                "SELECT /*+ HNSW_EF(128) */ id FROM items ORDER BY L2_DISTANCE(v,'[-2,1]') LIMIT 1"
            ),
            [96]
        );
    }
}

#[test]
fn vector_round2_sampling_and_residuals_precede_knn() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for sql in [
        "CREATE TABLE nr(id INT PRIMARY KEY,cat INT,v VECTOR(2) NOT NULL)",
        "INSERT INTO nr VALUES(1,1,'[1,1]'),(2,1,'[2,1]'),(3,1,'[3,1]')",
        "CREATE INDEX h ON nr(v) USING HNSW",
        "CREATE INDEX vi ON nr(v) USING IVF WITH(nlist=1)",
    ] {
        engine.execute(sql).unwrap();
    }
    for hint in ["HNSW_EF(128)", "IVF_NPROBE(1)", "NO_VECTOR_INDEX"] {
        for source in [
            "TABLESAMPLE (0)",
            "TABLESAMPLE BERNOULLI (0 PERCENT) WHERE cat=1",
            "WHERE id>1+RAND()",
            "WHERE cat=1 AND id>1+RAND()",
        ] {
            for suffix in ["", ",id DESC"] {
                let sql=format!("SELECT /*+ {hint} */ id FROM nr {source} ORDER BY L2_DISTANCE(v,'[0,1]'){suffix} LIMIT 1 OFFSET 1");
                let ids = id_list(&engine, &sql);
                if source.starts_with("TABLESAMPLE") {
                    assert!(ids.is_empty(), "{sql}: {ids:?}");
                } else {
                    assert_eq!(ids, [3], "{sql}");
                }
            }
        }
    }
}

#[test]
fn vector_round2_dirty_reads_use_latest_heap() {
    for backend in ["paged", "memory"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for sql in [
            "CREATE TABLE nr(id INT PRIMARY KEY,cat INT,v VECTOR(2,INT8) NOT NULL)",
            "INSERT INTO nr VALUES(1,1,'[1,1]'),(2,1,'[2,1]'),(3,0,'[3,1]')",
            "CREATE INDEX h ON nr(v) USING HNSW",
            "CREATE INDEX vi ON nr(v) USING IVF WITH(nlist=1)",
        ] {
            engine.execute(sql).unwrap();
        }
        let mut reader = SessionContext::default();
        let mut writer = SessionContext::default();
        engine
            .execute_with_session(
                &mut reader,
                "SET SESSION TRANSACTION ISOLATION LEVEL READ UNCOMMITTED",
            )
            .unwrap();
        for (op, nearest) in [
            ("INSERT INTO nr VALUES(4,1,'[0,1]')", 4),
            ("UPDATE nr SET cat=1,v='[0,1]' WHERE id=3", 3),
            ("DELETE FROM nr WHERE id=1", 2),
        ] {
            engine.execute_with_session(&mut writer, "BEGIN").unwrap();
            engine.execute_with_session(&mut writer, op).unwrap();
            for hint in ["HNSW_EF(128)", "IVF_NPROBE(1)"] {
                for clause in ["", " WHERE cat=1"] {
                    let sql=format!("SELECT /*+ {hint} */ id FROM nr{clause} ORDER BY L2_DISTANCE(v,'[0,1]') LIMIT 1");
                    assert_eq!(
                        id_list_session(&engine, &mut reader, &sql),
                        [nearest],
                        "{backend} {op} {sql}"
                    );
                    assert_eq!(id_list(&engine, &sql), [1]);
                }
            }
            engine
                .execute_with_session(&mut writer, "ROLLBACK")
                .unwrap();
            assert_eq!(
                id_list_session(
                    &engine,
                    &mut reader,
                    "SELECT id FROM nr ORDER BY L2_DISTANCE(v,'[0,1]') LIMIT 1"
                ),
                [1]
            );
        }
    }
}

#[test]
fn vector_round2_native_bytes_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for (ty, n, bytes) in [
        ("BINARY", 3, "05"),
        ("INT8", 3, "5B315D"),
        ("INT8", 8, "5742564543330000"),
    ] {
        let name = format!("v{ty}{n}");
        engine
            .execute(&format!(
                "CREATE TABLE {name}(id INT PRIMARY KEY,v VECTOR({n},{ty}) NOT NULL)"
            ))
            .unwrap();
        engine
            .execute(&format!("INSERT INTO {name} VALUES (1,X'{bytes}')"))
            .unwrap();
        engine
            .execute(&format!(
                "INSERT INTO {name} SELECT 2,VECTOR_TO_BINARY(v) FROM {name} WHERE id=1"
            ))
            .unwrap();
        assert_eq!(id_list(&engine,&format!("SELECT id FROM {name} WHERE v=VECTOR_TO_BINARY(v) AND X'{bytes}'=v ORDER BY id")),[1,2]);
    }
    engine
        .execute("CREATE INDEX h ON vBINARY3(v) USING HNSW")
        .unwrap();
    assert_eq!(cell(&engine,"SELECT HAMMING_DISTANCE(v,VECTOR_TO_BINARY(v)) FROM vBINARY3 ORDER BY HAMMING_DISTANCE(v,X'05') LIMIT 1"),"0");
    assert!(engine
        .execute("SELECT HAMMING_DISTANCE(v,X'85') FROM vBINARY3")
        .is_err());
}

#[test]
fn vector_round2_native_tombstones_are_connectors() {
    for backend in ["paged", "memory"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE ghost(id INT PRIMARY KEY,v VECTOR(2,INT8) NOT NULL)")
            .unwrap();
        let values = (1..=120)
            .map(|i| format!("({i},'[{i},1]')"))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO ghost VALUES {values}"))
            .unwrap();
        engine
            .execute("CREATE INDEX h ON ghost(v) USING HNSW")
            .unwrap();
        let check = |engine: &StorageQueryEngine, expected: &[i64]| {
            let mut session = SessionContext::default();
            engine
                .execute_with_session(&mut session, "SET wb_hnsw_iterative_scan='off'")
                .unwrap();
            let q =
                "SELECT /*+ HNSW_EF(16) */ id FROM ghost ORDER BY L2_DISTANCE(v,'[0,1]') LIMIT 3";
            assert_eq!(
                id_list_session(engine, &mut session, q),
                expected,
                "{backend}"
            );
        };
        check(&engine, &[1, 2, 3]);
        engine
            .execute("INSERT INTO ghost VALUES(201,'[1,1]')")
            .unwrap();
        engine.execute("DELETE FROM ghost WHERE id<=24").unwrap();
        check(&engine, &[201, 25, 26]);
        engine.execute("DELETE FROM ghost WHERE id=201").unwrap();
        check(&engine, &[25, 26, 27]);
        drop(engine);
        let engine = open_strict_test_engine(dir.path());
        check(&engine, &[25, 26, 27]);
        engine
            .execute("INSERT INTO ghost VALUES(202,'[1,1]')")
            .unwrap();
        check(&engine, &[202, 25, 26]);
    }
}

#[test]
fn vector_round2_dot_cancellation_preserves_order() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for (ty, k, p) in [
        ("FLOAT32", 16777216, 1),
        ("BFLOAT16", 16777216, 1),
        ("FLOAT16", 4096, 4096),
    ] {
        let t = format!("dp{ty}");
        let probe = format!("'[{p},1,{p},1,1]'");
        engine
            .execute(&format!(
                "CREATE TABLE {t}(id INT PRIMARY KEY,cat INT,v VECTOR(5,{ty}) NOT NULL)"
            ))
            .unwrap();
        engine.execute(&format!("INSERT INTO {t} VALUES (1,1,'[{k},1,-{k},0,0]'),(2,1,'[{k},1,-{k},0,0.25]'),(3,1,'[0,0,0,0,0.75]')")).unwrap();
        engine
            .execute(&format!(
                "CREATE INDEX h ON {t}(v) USING HNSW WITH(metric=dot)"
            ))
            .unwrap();
        assert_eq!(id_list(&engine,&format!("SELECT id FROM {t} WHERE DOT_PRODUCT(v,{probe})=1.25 AND INNER_PRODUCT({probe},v)=1.25")),[2]);
        for hint in ["HNSW_EF(128)", "NO_VECTOR_INDEX"] {
            for filter in ["", " WHERE cat=1"] {
                let sql=format!("SELECT /*+ {hint} */ id FROM {t}{filter} ORDER BY DOT_PRODUCT(v,{probe}) DESC LIMIT 1");
                assert_eq!(id_list(&engine, &sql), [2], "{sql}");
            }
        }
    }
    let mut v = vec![0.0; 129];
    v[0] = 1e30;
    v[1] = 1.0;
    v[64] = -1e30;
    v[128] = 0.25;
    let probe = vec_text(&[1.0; 129]);
    for ty in ["FLOAT32", "BFLOAT16"] {
        let sql = format!(
            "SELECT DOT_PRODUCT(CAST('{}' AS VECTOR(129,{ty})),'{probe}')",
            vec_text(&v)
        );
        assert_eq!(cell(&engine, &sql), "1.25");
    }
}

#[test]
fn vector_round2_metadata_overlay_rechecks_changed_coordinates() {
    for backend in ["paged", "memory"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        engine
            .execute("CREATE TABLE md(id INT PRIMARY KEY,cat INT,v VECTOR(2,INT8) NOT NULL)")
            .unwrap();
        let values = (0..500)
            .map(|i| format!("({i},1,'[{},{}]')", i % 100, i / 100))
            .collect::<Vec<_>>()
            .join(",");
        engine
            .execute(&format!("INSERT INTO md VALUES {values}"))
            .unwrap();
        engine
            .execute("CREATE INDEX h ON md(v) USING HNSW")
            .unwrap();
        let mut session = SessionContext::default();
        for sql in [
            "BEGIN",
            "UPDATE md SET cat=3 WHERE id>=0",
            "SAVEPOINT before_move",
        ] {
            engine.execute_with_session(&mut session, sql).unwrap();
        }
        let q = "SELECT /*+ HNSW_EF(64) */ id FROM md ORDER BY L2_DISTANCE(v,'[0,0]') LIMIT 1";
        for sql in [q.to_owned(), q.replace("FROM md", "FROM md WHERE cat=3")] {
            assert_eq!(id_list_session(&engine, &mut session, &sql), [0]);
            let QueryResponse::ResultSet(rs) = engine
                .execute_with_session(&mut session, &format!("EXPLAIN ANALYZE {sql}"))
                .unwrap()
            else {
                panic!()
            };
            let plan = rs.rows[0][0].to_display_string();
            assert!(
                plan.contains("vector_heap_reranks=")
                    && !plan.contains("vector_heap_reranks=500")
                    && !plan.contains("vector_exact_fallbacks=1"),
                "{plan}"
            );
        }
        for sql in [
            "UPDATE md SET v='[111,111]' WHERE id=0",
            "UPDATE md SET v='[0,0]' WHERE id=499",
            "UPDATE md SET cat=4 WHERE id>=0",
        ] {
            engine.execute_with_session(&mut session, sql).unwrap();
        }
        assert_eq!(id_list_session(&engine, &mut session, q), [499]);
        assert_eq!(
            id_list_session(
                &engine,
                &mut session,
                &q.replace("FROM md", "FROM md WHERE cat=4")
            ),
            [499]
        );
        engine
            .execute_with_session(&mut session, "ROLLBACK TO SAVEPOINT before_move")
            .unwrap();
        assert_eq!(id_list_session(&engine, &mut session, q), [0]);
        engine
            .execute_with_session(&mut session, "ROLLBACK")
            .unwrap();
        assert_eq!(id_list(&engine, q), [0]);
    }
}

#[test]
fn vector_round2_partitioned_projection_matches_relational_sort() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine.execute("CREATE TABLE vp(id INT PRIMARY KEY, body LONGTEXT, hidden_col INT INVISIBLE, v VECTOR(2) NOT NULL) PARTITION BY HASH(id) PARTITIONS 2").unwrap();
    for i in 0..8 {
        engine
            .execute(&format!(
                "INSERT INTO vp(id,body,hidden_col,v) VALUES ({i},REPEAT('x',20000),{},'[{},0]')",
                i + 100,
                (i * 3) % 8
            ))
            .unwrap();
    }
    let q = "SELECT id,hidden_col FROM vp ORDER BY L2_DISTANCE(v,'[0,0]')";
    let expected = rows(&engine, q);
    assert_eq!(expected.len(), 8);
    for sql in [format!("{q} LIMIT 5 OFFSET 1"), format!("{q} LIMIT 1,5")] {
        assert_eq!(rows(&engine, &sql), expected[1..6]);
    }
    assert_eq!(
        cell(
            &engine,
            "SELECT LENGTH(body) FROM vp ORDER BY L2_DISTANCE(v,'[0,0]') LIMIT 1"
        ),
        "20000"
    );
}

#[test]
fn vector_round3_ann_rowid_matches_heap_projection() {
    for backend in ["paged", "memory"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        let engine = open_strict_test_engine(dir.path());
        for suffix in ["", " PARTITION BY HASH(id) PARTITIONS 2"] {
            engine.execute(&format!("CREATE TABLE addr(id INT PRIMARY KEY, cat INT, v VECTOR(2,INT8) NOT NULL){suffix}")).unwrap();
            engine
                .execute("INSERT INTO addr VALUES(1,0,'[2,1]'),(2,0,'[1,1]'),(3,0,'[3,1]')")
                .unwrap();
            engine
                .execute("CREATE INDEX h ON addr(v) USING HNSW")
                .unwrap();
            engine
                .execute("CREATE INDEX i ON addr(v) USING IVF WITH(nlist=1)")
                .unwrap();
            let mut session = SessionContext::default();
            let query = "SELECT id,ROWID,ROWID+2,ROWID IS NULL,ROWID FROM addr ORDER BY L2_DISTANCE(v,'[1,1]')";
            let expected = rows(&engine, query);
            assert_eq!(expected.len(), 3);
            assert!(expected.iter().all(|r| !matches!(r[1], Value::Null)));
            for step in ["BEGIN", "UPDATE addr SET cat=3 WHERE id>=0", "ROLLBACK"] {
                engine.execute_with_session(&mut session, step).unwrap();
                for hint in ["HNSW_EF(128)", "IVF_NPROBE(1)"] {
                    let sql = query.replace("SELECT", &format!("SELECT /*+ {hint} */"));
                    for offset in [0, 1] {
                        let QueryResponse::ResultSet(rs) = engine
                            .execute_with_session(
                                &mut session,
                                &format!("{sql} LIMIT 2 OFFSET {offset}"),
                            )
                            .unwrap()
                        else {
                            panic!()
                        };
                        assert_eq!(
                            rs.rows,
                            expected[offset..offset + 2],
                            "{backend} {suffix} {step} {hint}"
                        );
                    }
                }
            }
            engine.execute("DROP TABLE addr").unwrap();
        }
    }
}

fn round3_probe(
    engine: &StorageQueryEngine,
    sql: &str,
    values: &[f32],
) -> Result<Vec<Vec<Value>>, crate::types::QueryError> {
    use crate::engine::api::QueryEngine as _;
    let mut session = SessionContext::default();
    let stmt = engine.prepare_cached(&mut session, sql, 1)?;
    let bytes = values
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect::<Vec<_>>();
    let wire = crate::engine::vector::codec::wire_parameter(&bytes)?;
    let response = crate::engine::params::with_params(vec![Value::Vector(wire)], || {
        engine
            .execute_prepared_statement(&mut session, sql, (*stmt).clone())
            .unwrap()
    })?
    .materialize()?;
    let QueryResponse::ResultSet(result) = response else {
        panic!()
    };
    Ok(result.rows)
}

#[test]
fn vector_round3_explicit_vector_type_ends_wire_inference() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    for typ in ["FLOAT16", "BFLOAT16", "INT8"] {
        engine
            .execute(&format!(
                "CREATE TABLE eqv(id INT PRIMARY KEY,v VECTOR(2,{typ}))"
            ))
            .unwrap();
        engine
            .execute("INSERT INTO eqv VALUES(1,'[1,1]'),(2,NULL)")
            .unwrap();
        let probe = |expr: &str, x: f32| {
            round3_probe(
                &engine,
                &format!("SELECT id FROM eqv WHERE {expr}"),
                &[x, 1.0],
            )
            .unwrap()
        };
        assert_eq!(probe("v=?", 1.0).len(), 1);
        for x in [1.0, 1.00001] {
            let expected = probe("v=CAST(? AS VECTOR(2,FLOAT32))", x);
            assert!(expected.is_empty());
            for expr in [
                "v=TO_VECTOR(?,'FLOAT32')",
                "TO_VECTOR(?) <=> v",
                "v IN (STRING_TO_VECTOR(?))",
            ] {
                assert_eq!(probe(expr, x), expected, "{typ} {expr}");
            }
        }
        engine.execute("DROP TABLE eqv").unwrap();
    }
}

#[test]
fn vector_round3_wide_knn_preserves_float32_probe_precision() {
    // The probe is wider than one paged node. Exercise both brute scoring
    // and a genuine native index without changing the page format.
    let _env = environment("memory", false);
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    let n = 16384;
    let mut probe = vec![0.0; n];
    probe[0] = 0.75;
    engine
        .execute(&format!(
            "CREATE TABLE wide(id INT PRIMARY KEY,v VECTOR({n},INT8) NOT NULL)"
        ))
        .unwrap();
    let suffix = ",0".repeat(n - 1);
    engine
        .execute(&format!(
            "INSERT INTO wide VALUES(1,'[0{suffix}]'),(2,'[1{suffix}]')"
        ))
        .unwrap();
    for indexed in [false, true] {
        if indexed {
            engine
                .execute("CREATE INDEX h ON wide(v) USING HNSW")
                .unwrap();
        }
        let sql = "SELECT /*+ HNSW_EF(64) */ id FROM wide ORDER BY L2_DISTANCE(v,?) LIMIT 1";
        assert_eq!(
            round3_probe(&engine, sql, &probe).unwrap(),
            vec![vec![Value::Int(2)]]
        );
        assert!(round3_probe(&engine, sql, &probe[1..]).is_err());
    }
}

#[test]
fn vector_round3_binary_wire_in_subquery() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_strict_test_engine(dir.path());
    engine
        .execute("CREATE TABLE bits3(id INT PRIMARY KEY,v VECTOR(3,BINARY))")
        .unwrap();
    engine
        .execute("INSERT INTO bits3 VALUES(1,'[1,0,1]'),(2,'[0,0,1]'),(3,NULL)")
        .unwrap();
    let probe = |expr: &str| {
        round3_probe(
            &engine,
            &format!("SELECT id FROM bits3 WHERE {expr}"),
            &[1., 0., 1.],
        )
    };
    for expr in [
        "v IN (SELECT ?)",
        "v IN (SELECT w FROM (SELECT ? AS w) t)",
        "v IN (SELECT ? UNION ALL SELECT NULL)",
        "v IN (SELECT x FROM (SELECT ? AS x UNION ALL SELECT NULL) d)",
    ] {
        assert_eq!(
            probe(expr).unwrap_or_else(|e| panic!("{expr}: {e:?}")),
            vec![vec![Value::Int(1)]],
            "{expr}"
        );
    }
    assert_eq!(
        probe("v NOT IN (SELECT ?)").unwrap(),
        vec![vec![Value::Int(2)]]
    );
    assert!(probe("v NOT IN (SELECT ? UNION ALL SELECT NULL)")
        .unwrap()
        .is_empty());
    assert!(probe("v IN (SELECT CAST(? AS VECTOR(3,FLOAT32)))").is_err());
    assert!(round3_probe(
        &engine,
        "SELECT id FROM bits3 WHERE v IN (SELECT ?)",
        &[1., 2., 0.]
    )
    .is_err());
}

#[test]
fn vector_round3_updated_duplicate_filter_and_effort() {
    for backend in ["paged", "memory"] {
        let _env = environment(backend, false);
        let dir = tempfile::tempdir().unwrap();
        for restart in [false, true] {
            let engine = open_strict_test_engine(dir.path());
            if !restart {
                engine
                    .execute(
                        "CREATE TABLE g(id INT PRIMARY KEY, cat INT, v VECTOR(2,INT8) NOT NULL)",
                    )
                    .unwrap();
                let data = (2..=500)
                    .map(|i| {
                        let x = i32::from(i > 128);
                        format!("({i},{x},'[{x},1]')")
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                engine
                    .execute(&format!("INSERT INTO g VALUES(1,1,'[6,1]'),{data}"))
                    .unwrap();
                engine.execute("CREATE INDEX h ON g(v) USING HNSW").unwrap();
                engine.execute("UPDATE g SET v='[0,1]' WHERE id=1").unwrap();
            }
            let mut session = SessionContext::default();
            for cap in [8, 20000] {
                engine
                    .execute_with_session(
                        &mut session,
                        &format!("SET wb_hnsw_max_scan_tuples={cap}"),
                    )
                    .unwrap();
                for mode in ["off", "relaxed_order", "strict_order"] {
                    engine
                        .execute_with_session(
                            &mut session,
                            &format!("SET wb_hnsw_iterative_scan='{mode}'"),
                        )
                        .unwrap();
                    for filter in ["", "WHERE cat>0", "WHERE id=1"] {
                        let sql=format!("SELECT /*+ HNSW_EF(1024) */ id FROM g {filter} ORDER BY L2_DISTANCE(v,'[0,1]') LIMIT 1");
                        let ids = id_list_session(&engine, &mut session, &sql);
                        if !filter.is_empty() {
                            assert_eq!(ids, [1], "{backend} {restart} {mode} {cap} {filter}");
                        }
                        if mode == "off" && cap == 8 && !restart {
                            let QueryResponse::ResultSet(rs) = engine
                                .execute_with_session(
                                    &mut session,
                                    &format!("EXPLAIN ANALYZE {sql}"),
                                )
                                .unwrap()
                            else {
                                panic!()
                            };
                            let plan = rs.rows[0][0].to_display_string();
                            if filter == "WHERE id=1" {
                                assert!(!plan.contains("vector_expanded_members="), "{plan}");
                            } else {
                                for counter in [
                                    "vector_requested_ef=1024",
                                    "vector_max_ef=8",
                                    "vector_native_ef=3",
                                ] {
                                    assert!(plan.contains(counter), "{plan}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn vector_round4_sq8_rescoring_retains_ranks_and_counts_real_navigation() {
    let _env = environment("paged", false);
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    for reopen in [false, true] {
        let engine = open_strict_test_engine(dir.path());
        if !reopen {
            engine
                .execute("CREATE TABLE r4(id INT PRIMARY KEY, v VECTOR(3) NOT NULL, note TEXT)")
                .unwrap();
            let rows = (1..=257)
                .map(|id| format!("({id},'[{},1,{}]','row{id}')", id, id % 13))
                .collect::<Vec<_>>()
                .join(",");
            engine
                .execute(&format!("INSERT INTO r4 VALUES {rows}"))
                .unwrap();
            engine
                .execute("CREATE INDEX ix ON r4(v) USING HNSW WITH(metric=L2,m=8,quantization=sq8)")
                .unwrap();
        }
        let mut session = SessionContext::default();
        for setup in ["SET wb_vector_query_cache=0", "SET wb_hnsw_rerank_mult=2"] {
            engine.execute_with_session(&mut session, setup).unwrap();
        }
        let query = |columns: &str, hint: &str| {
            format!("SELECT /*+ {hint} */ {columns} FROM r4 ORDER BY L2_DISTANCE(v,'[41.125,1,2]') LIMIT 70")
        };
        let sql = query("id", "HNSW_EF(160)");
        let expected = id_list_session(&engine, &mut session, &query("id", "HNSW_EF(512)"));
        assert_eq!(expected.len(), 70);
        let actual = id_list_session(&engine, &mut session, &sql);
        assert_eq!(actual, expected);
        // A text projection uses the late reader. Its order must agree with
        // the bounded projection even after a multi-window heap reorder.
        let QueryResponse::ResultSet(wide) = engine
            .execute_with_session(&mut session, &query("id,note", "HNSW_EF(160)"))
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(wide.rows.len(), expected.len());
        for (row, id) in wide.rows.iter().zip(&expected) {
            assert_eq!(row[0].to_display_string(), id.to_string());
            assert_eq!(row[1].to_display_string(), format!("row{id}"));
        }
        let QueryResponse::ResultSet(rs) = engine
            .execute_with_session(&mut session, &format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!()
        };
        let json: serde_json::Value =
            serde_json::from_str(&rs.rows[0][0].to_display_string()).unwrap();
        fn work(node: &serde_json::Value) -> Option<&serde_json::Value> {
            if let Some(stats) = node.get("filtered_vector_work") {
                return Some(stats);
            }
            match node {
                serde_json::Value::Object(map) => map.values().find_map(work),
                serde_json::Value::Array(array) => array.iter().find_map(work),
                _ => None,
            }
        }
        let work = work(&json).unwrap_or_else(|| panic!("{json}"));
        assert_eq!(work["heap_reranks"], 140, "{work}");
        assert_eq!(work["materialized"], 70);
        assert_eq!(work["navigation_group_checks"], 0);
        assert!(work["navigation_visits"].as_u64().unwrap() > 0);
        assert!(work["navigation_distances"].as_u64().unwrap() >= 140);
        assert!(work["navigation_edges"].as_u64().unwrap() > 0);
        assert_eq!(work["exact_fallbacks"], 0);
    }
}
