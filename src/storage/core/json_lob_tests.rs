use super::*;
use crate::engine::{QueryResponse, SessionContext, StorageQueryEngine};

const PAD: usize = 96 * 1024;
const EDIT: &str = "UPDATE docs SET j=JSON_SET(j,'$.n',7) WHERE id=1";
const RESIZE: &str = "UPDATE docs SET j=JSON_REPLACE(j,'$.n','longer') WHERE id=1";
const REWRITE: &str = "UPDATE docs SET j=JSON_OBJECT('n',3,'pad',REPEAT('z',98304)) WHERE id=1";

// Keys n and tail sort on opposite sides of the large pad in JSONB.
const MULTI: &str =
    "UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('a',2048),'$.tail',REPEAT('b',512)) WHERE id=1";
const MULTI_RESIZE: &str =
    "UPDATE docs SET j=JSON_REPLACE(j,'$.n',REPEAT('c',480),'$.tail',REPEAT('d',4096)) WHERE id=1";

const SPILL: &str = "UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('x',16384)) WHERE id=1";
const SPILL_RESIZE: &str = "UPDATE docs SET j=JSON_REPLACE(j,'$.n',REPEAT('y',24000)) WHERE id=1";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Overlay {
    Small,
    Multi,
    External,
    Large,
}

impl Overlay {
    fn updates(self) -> (&'static str, &'static str) {
        match self {
            Self::Small => (EDIT, RESIZE),
            Self::Multi => (MULTI, MULTI_RESIZE),
            Self::External => (SPILL, SPILL_RESIZE),
            Self::Large => (
                "UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('a',8192),'$.tail',REPEAT('b',81920)) WHERE id=1",
                "UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('c',81920),'$.tail',REPEAT('d',8192)) WHERE id=1",
            ),
        }
    }

    fn verify(self, e: &StorageQueryEngine, latest: bool) -> Value {
        match self {
            Self::Small => check(e, if latest { r#""longer""# } else { "7" }),
            Self::Multi => check_multi(e, latest),
            Self::Large => {
                let (n, tail) = if latest {
                    ("c".repeat(81920), "d".repeat(8192))
                } else {
                    ("a".repeat(8192), "b".repeat(81920))
                };
                let v = doc(e, &mut SessionContext::system_default());
                assert!(
                    v.to_display_string()
                        == format!(
                            r#"{{"n": "{n}", "pad": "{}", "tail": "{tail}"}}"#,
                            "p".repeat(PAD)
                        )
                );
                v
            }
            Self::External => {
                let (c, n) = if latest { ("y", 24000) } else { ("x", 16384) };
                check(e, &format!("\"{}\"", c.repeat(n)))
            }
        }
    }

    fn assert_descriptor(self, lob: &LobRef) {
        match self {
            Self::Small => assert!(!lob.delta.bytes().is_empty()),
            Self::Multi => assert!(lob.delta.bytes().len() > 2048),
            Self::External => assert!(lob.delta.spill().is_some()),
            Self::Large => assert!(lob.delta.spill().unwrap().total_len > 65535),
        }
    }
}

fn check_multi(engine: &StorageQueryEngine, second: bool) -> Value {
    let (n, tail) = if second {
        ("c".repeat(480), "d".repeat(4096))
    } else {
        ("a".repeat(2048), "b".repeat(512))
    };
    let value = doc(engine, &mut SessionContext::system_default());
    let expected = format!(
        r#"{{"n": "{n}", "pad": "{}", "tail": "{tail}"}}"#,
        "p".repeat(PAD)
    );
    assert!(value.to_display_string() == expected);
    value
}

fn open(path: &Path) -> StorageQueryEngine {
    let mut cfg = test_storage_config(DurabilityMode::Strict, false);
    cfg.undo_retention = Duration::ZERO;
    StorageQueryEngine::open_with_storage_config_without_background_workers(path, cfg).unwrap()
}

fn seed(engine: &StorageQueryEngine) {
    engine
        .execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON)")
        .unwrap();
    engine
        .execute(&format!(
            "INSERT INTO docs VALUES (1,JSON_OBJECT('n',0,'pad',REPEAT('p',{PAD})))"
        ))
        .unwrap();
    engine.db_handle().checkpoint().unwrap();
}

fn doc(engine: &StorageQueryEngine, session: &mut SessionContext) -> Value {
    let QueryResponse::ResultSet(mut rs) = engine
        .execute_with_session(session, "SELECT j FROM docs WHERE id=1")
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("missing document")
    };
    assert_eq!(rs.rows.len(), 1);
    rs.rows.pop().unwrap().pop().unwrap()
}

fn check(engine: &StorageQueryEngine, n: &str) -> Value {
    let value = doc(engine, &mut SessionContext::system_default());
    let expected = format!(r#"{{"n": {n}, "pad": "{}"}}"#, "p".repeat(PAD));
    assert!(
        value.to_display_string() == expected,
        "unexpected JSON for n={n}"
    );
    value
}

fn descriptor(engine: &StorageQueryEngine) -> LobRef {
    let db = engine.db_handle();
    let table = db.table("test.docs").unwrap();
    let id = db
        .scan_rows(
            "test.docs",
            TxnView::read_only(u64::MAX, IsolationLevel::ReadCommitted),
        )
        .unwrap()[0]
        .row_id;
    m4_lob_ref(db, table.id, id, 1).unwrap()
}

#[test]
fn rollback_snapshot_and_purge() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    seed(&engine);
    let db = engine.db_handle();
    let base = descriptor(&engine);
    let initial = db.storage_status();
    engine.execute(EDIT).unwrap();
    let first = descriptor(&engine);
    assert_eq!(first.base(), base);
    assert!(!first.delta.bytes().is_empty());
    let mut reader = SessionContext::system_default();
    engine
        .execute_with_session(
            &mut reader,
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        )
        .unwrap();
    engine
        .execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    let previous = check(&engine, "7");
    assert!(doc(&engine, &mut reader) == previous);
    engine.execute(RESIZE).unwrap();
    let resized = descriptor(&engine);
    assert_eq!(resized.base(), base);
    assert_ne!(resized.total_len, base.total_len);
    let Value::Json(expected) = check(&engine, r#""longer""#) else {
        panic!()
    };
    assert_eq!(expected.len() as u64, resized.total_len);
    let after = db.storage_status();
    assert_eq!(
        after.dml_lob_chains_externalized,
        initial.dml_lob_chains_externalized
    );
    assert_eq!(
        after.dml_lob_chains_reused,
        initial.dml_lob_chains_reused + 2
    );
    assert_eq!(
        after.wal_other_page_payload_bytes,
        initial.wal_other_page_payload_bytes
    );
    db.with_overflow_read(db.table("test.docs").unwrap().id, |file| {
        assert_eq!(file.read_chain_range(&resized, 0, 128)?, expected[..128]);
        let mut visited = Vec::new();
        file.visit_chain(&resized, |b| {
            visited.extend_from_slice(b);
            Ok(())
        })?;
        assert!(visited == expected);
        Ok(())
    })
    .unwrap();
    let mut writer = SessionContext::system_default();
    for stmt in [
        "BEGIN",
        EDIT,
        "SAVEPOINT s",
        REWRITE,
        "ROLLBACK TO SAVEPOINT s",
    ] {
        engine.execute_with_session(&mut writer, stmt).unwrap();
    }
    assert!(doc(&engine, &mut writer) == previous);
    engine
        .execute_with_session(&mut writer, "ROLLBACK")
        .unwrap();
    assert_eq!(descriptor(&engine), resized);
    for stmt in [
        "DELETE FROM docs WHERE id=1",
        "UPDATE docs SET j=NULL WHERE id=1",
        REWRITE,
    ] {
        engine.execute_with_session(&mut writer, "BEGIN").unwrap();
        engine.execute_with_session(&mut writer, stmt).unwrap();
        engine
            .execute_with_session(&mut writer, "ROLLBACK")
            .unwrap();
        assert_eq!(descriptor(&engine), resized);
        check(&engine, r#""longer""#);
    }
    engine
        .execute("UPDATE docs SET j=JSON_SET(j,'$.n',0) WHERE id=1")
        .unwrap();
    assert_eq!(descriptor(&engine), base);
    engine.execute(REWRITE).unwrap();
    assert_ne!(descriptor(&engine).generation, base.generation);
    db.purge_obsolete_undo();
    assert!(doc(&engine, &mut reader) == previous);
    engine.execute_with_session(&mut reader, "COMMIT").unwrap();
    db.purge_obsolete_undo();
    let value = doc(&engine, &mut SessionContext::system_default());
    assert!(value.to_display_string() == format!(r#"{{"n": 3, "pad": "{}"}}"#, "z".repeat(PAD)));
}

#[test]
fn crash_recovery() {
    const CHILD: &str = "WB_TEST_JSON_DELTA_DIR";
    if let Some(path) = std::env::var_os(CHILD) {
        let engine = open(Path::new(&path));
        seed(&engine);
        let mode = match std::env::var("WB_TEST_JSON_MODE").unwrap().as_str() {
            "multi" => Overlay::Multi,
            "external" => Overlay::External,
            "large" => Overlay::Large,
            _ => Overlay::Small,
        };
        let (first, second) = mode.updates();
        let base = descriptor(&engine);
        engine.execute(first).unwrap();
        engine.execute(second).unwrap();
        let current = descriptor(&engine);
        assert_eq!(current.base(), base);
        mode.assert_descriptor(&current);
        if std::env::var_os("WB_TEST_JSON_LOSER").is_some() {
            let mut writer = SessionContext::system_default();
            for sql in ["BEGIN", first, REWRITE] {
                engine.execute_with_session(&mut writer, sql).unwrap();
            }
            // Force the uncommitted heap and replacement chain to disk.
            engine.db_handle().flush_dirty_data().unwrap();
        }
        // Skip shutdown, checkpoint, and session cleanup.
        std::process::exit(86);
    }
    for (name, mode) in [
        ("small", Overlay::Small),
        ("multi", Overlay::Multi),
        ("external", Overlay::External),
        ("large", Overlay::Large),
    ] {
        for loser in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "storage::core::tests::json_lob::crash_recovery",
                    "--nocapture",
                ])
                .env(CHILD, dir.path());
            child.env("WB_TEST_JSON_MODE", name);
            if loser {
                child.env("WB_TEST_JSON_LOSER", "1");
            }
            assert_eq!(child.status().unwrap().code(), Some(86));
            for _ in 0..2 {
                let engine = open(dir.path());
                mode.verify(&engine, true);
                mode.assert_descriptor(&descriptor(&engine));
                engine.db_handle().checkpoint().unwrap();
            }
        }
    }
}

#[test]
fn physical_replication_and_promotion() {
    replication_with_overlay(Overlay::Small);
}

#[test]
fn wide_replication_snapshot_rollback_and_promotion() {
    replication_with_overlay(Overlay::Multi);
}

#[test]
fn external_delta_physical_replication_and_promotion() {
    replication_with_overlay(Overlay::External);
}

#[test]
fn large_delta_physical_replication_and_promotion() {
    replication_with_overlay(Overlay::Large);
}

fn replication_with_overlay(mode: Overlay) {
    let (first, second) = mode.updates();
    let verify = |e: &StorageQueryEngine, latest: bool| mode.verify(e, latest);
    let primary_dir = tempfile::tempdir().unwrap();
    let replica_dir = tempfile::tempdir().unwrap();
    let primary = open(primary_dir.path());
    seed(&primary);
    crate::util::file::copy_fixture_tree(primary_dir.path(), replica_dir.path()).unwrap();
    let mut role = crate::repl::role::RoleState::new_standalone();
    role.role = crate::repl::role::Role::Replica;
    crate::repl::role::save(replica_dir.path(), &role).unwrap();
    let replica = open(replica_dir.path());
    let target = replica.database_for_replication().clone();
    let mut applier = crate::repl::replica::applier::Applier::with_database(
        replica_dir.path(),
        target.wal_log(),
        target.clone(),
        crate::repl::replica::progress::ReplicaProgress::default(),
    );
    let log = primary.database_for_replication().wal_log();
    let mut start = log.lock().next_lsn();
    let mut writer = SessionContext::system_default();
    let mut reader = SessionContext::system_default();
    let mut snapshot = None;
    for (sql, expected) in [
        (first, false),
        (second, true),
        ("rollback", true),
        ("pending", true),
    ] {
        if matches!(sql, "rollback" | "pending") {
            primary.execute_with_session(&mut writer, "BEGIN").unwrap();
            primary.execute_with_session(&mut writer, first).unwrap();
            if sql == "rollback" {
                primary
                    .execute_with_session(&mut writer, "ROLLBACK")
                    .unwrap();
            }
        } else {
            primary.execute(sql).unwrap();
        }
        let safe = log.lock().next_lsn() - 1;
        crate::wal::LogManager::sync_durable_to(&log, safe).unwrap();
        let mut wal = crate::wal::WalReader::open(&log, start).unwrap();
        while let Some(chunk) = wal.next_chunk(safe, 1 << 20).unwrap() {
            applier.apply_chunk(&chunk, &role.node_uuid, 1).unwrap();
        }
        start = safe + 1;
        assert!(verify(&replica, expected) == verify(&primary, expected));
        if sql == first {
            mode.assert_descriptor(&descriptor(&replica));
            replica
                .execute_with_session(
                    &mut reader,
                    "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                )
                .unwrap();
            replica
                .execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
                .unwrap();
            snapshot = Some(doc(&replica, &mut reader));
        }
        if sql == second {
            assert_eq!(descriptor(&replica), descriptor(&primary));
            assert!(Some(doc(&replica, &mut reader)) == snapshot);
            replica.execute_with_session(&mut reader, "COMMIT").unwrap();
        }
    }
    target.checkpoint().unwrap();
    drop(applier);
    drop(target);
    drop(replica);
    role.promote_to_master_at(start - 1);
    crate::repl::role::save(replica_dir.path(), &role).unwrap();
    let promoted = open(replica_dir.path());
    primary
        .execute_with_session(&mut writer, "ROLLBACK")
        .unwrap();
    assert!(verify(&promoted, true) == verify(&primary, true));
    promoted.execute(first).unwrap();
    verify(&promoted, false);
}

#[test]
fn compressed_batch_and_small_document_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    let saved = sysvar_lob_compression_get();
    sysvar_lob_compression_set(1);
    seed(&engine);
    engine.execute("INSERT INTO docs VALUES (2, JSON_OBJECT('n',0,'pad',REPEAT('p',98304))), (3,JSON_OBJECT('n',0,'pad',REPEAT('p',9000)))").unwrap();
    sysvar_lob_compression_set(saved);
    let db = engine.db_handle();
    let base = descriptor(&engine);
    let flags = db
        .with_overflow_read(db.table("test.docs").unwrap().id, |file| {
            file.chain_flags(&base)
        })
        .unwrap();
    assert_ne!(flags & OVFL_FLAG_COMPRESSED, 0);
    let before = db.storage_status();
    engine
        .execute("UPDATE docs SET j=JSON_SET(j,'$.n','longer')")
        .unwrap();
    let after = db.storage_status();
    assert_eq!(
        after.dml_lob_chains_reused - before.dml_lob_chains_reused,
        2
    );
    assert_eq!(
        after.dml_lob_chains_externalized - before.dml_lob_chains_externalized,
        1
    );
    check(&engine, r#""longer""#);
    engine.execute(MULTI).unwrap();
    check_multi(&engine, false);
    assert!(descriptor(&engine).delta.bytes().len() > 2048);
    db.purge_obsolete_undo();
    db.checkpoint().unwrap();
    drop(engine);
    let engine = open(dir.path());
    check_multi(&engine, false);
    assert_eq!(descriptor(&engine).base(), base);
}

#[test]
fn json_delta_codec_boundaries() {
    let base = vec![b'a'; PAD];
    for (offset, remove, insert) in [
        (3, 0, 1),
        (65535, 2, 9),
        (PAD - 5, 5, 0),
        (PAD, 0, 26),
        (42, 26, 26),
    ] {
        let mut bytes = base.clone();
        bytes.splice(offset..offset + remove, vec![b'b'; insert]);
        let delta = JsonDelta::between(&base, &bytes).unwrap();
        let decoded = JsonDelta::decode(delta.bytes(), bytes.len()).unwrap();
        assert_eq!(decoded.base_len(bytes.len()), base.len());
        let mut out = base.clone();
        decoded.apply(&mut out).unwrap();
        assert!(out == bytes);
        for start in offset.saturating_sub(3)..=(offset + insert + 3).min(bytes.len()) {
            for end in start..=(offset + insert + 4).min(bytes.len()) {
                let slice = decoded
                    .range(start, end, |p, n| Ok(base[p..p + n].to_vec()))
                    .unwrap();
                assert_eq!(slice, bytes[start..end]);
            }
        }
    }
    // The codec can now represent a 96 KiB replacement. The storage
    // planner separately checks whether retaining a base saves a page.
    let replacement = vec![0; PAD];
    let large = JsonDelta::between(&base, &replacement).unwrap();
    let mut result = base.clone();
    JsonDelta::decode(large.bytes(), PAD)
        .unwrap()
        .apply(&mut result)
        .unwrap();
    assert!(result == replacement);
    let oversized = vec![1; json_delta::CAPACITY + 1];
    assert!(JsonDelta::between(&oversized, &vec![0; oversized.len()]).is_none());
    for bad in [
        &[0u8; 33][..],
        &[0, 0, 0],
        &[0, 0, 0, 0, 0, 0],
        &[0, 0, 0, 0, 1, 2, 0],
        &[255, 255, 255, 255, 1, 1, 0],
        &[1, 0, 0, 0, 1, 1, 0, 1, 0, 0, 0, 1, 1, 0],
        &[1, 0, 0, 0, 2, 1, 0, 3, 0, 0, 0, 1, 1, 0],
    ] {
        assert!(JsonDelta::decode(bad, PAD).is_err());
    }
}

#[test]
fn json_table_projection_reads_adjusted_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    engine
        .execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON)")
        .unwrap();
    engine.execute("INSERT INTO docs VALUES (1,JSON_OBJECT('a',0,'pad',REPEAT('p',98304),'items',JSON_ARRAY(JSON_OBJECT('x',3))))").unwrap();
    let base = descriptor(&engine);
    for (args, want) in [
        ("'$.a','longer'", 3),
        ("'$.items[0].x',66", 66),
        ("'$.a',REPEAT('x',2048),'$.items[0].x',91", 91),
        ("'$.a',REPEAT('y',18000),'$.items[0].x',97", 97),
    ] {
        engine
            .execute(&format!("UPDATE docs SET j=JSON_SET(j,{args}) WHERE id=1"))
            .unwrap();
        let current = descriptor(&engine);
        assert_ne!(current, base);
        assert_eq!(base, current.base());
        let sql = "SELECT jt.x FROM docs d JOIN JSON_TABLE(d.j,'$.items[*]' \
                   COLUMNS(x INT PATH '$.x')) jt ON TRUE";
        let QueryResponse::ResultSet(rs) = engine.execute(sql).unwrap().materialize().unwrap()
        else {
            panic!("rows")
        };
        assert_eq!(rs.rows[0][0].to_display_string(), want.to_string());
        engine
            .execute("UPDATE docs SET j=JSON_SET(j,'$.a',0) WHERE id=1")
            .unwrap();
    }
}

#[test]
fn release_format_json_delta_descriptor() {
    // Replace one byte at offset 0x1234 with three. Pin the little-endian
    // fields independently from both the writer and the decoder.
    let base = vec![0; PAD];
    let mut new = base.clone();
    new.splice(0x1234..0x1235, [1, 2, 3]);
    let lob = LobRef {
        first_page_id: 1,
        last_page_id: 7,
        total_len: new.len() as u64,
        generation: 8,
        delta: JsonDelta::between(&base, &new).unwrap(),
    };
    let expected = [
        1, 0, 0, 0, 7, 0, 0, 0, 2, 0x80, 1, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0x34, 0x12, 0, 0, 1, 3, 1,
        2, 3,
    ];
    let mut bytes = Vec::new();
    lob.write_to(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
    assert_eq!(LobRef::read_from(&bytes).unwrap(), lob);
    for len in 21..bytes.len() {
        assert!(LobRef::read_from(&bytes[..len]).is_err());
    }
}

#[test]
fn insert_remove_and_disable_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    seed(&engine);
    let base = descriptor(&engine);
    let original = check(&engine, "0");
    engine
        .execute("UPDATE docs SET j=JSON_INSERT(j,'$.x',7) WHERE id=1")
        .unwrap();
    let inserted = descriptor(&engine);
    assert_eq!(inserted.base(), base);
    assert!(inserted.total_len > base.total_len);
    let mut session = SessionContext::system_default();
    assert!(doc(&engine, &mut session)
        .to_display_string()
        .contains(r#""x": 7"#));
    engine
        .execute("UPDATE docs SET j=JSON_REMOVE(j,'$.x') WHERE id=1")
        .unwrap();
    assert_eq!(descriptor(&engine), base);
    assert!(doc(&engine, &mut session) == original);
    engine.execute(RESIZE).unwrap();
    let old = check(&engine, r#""longer""#);
    let saved = sysvar_lob_reuse_unchanged_get();
    sysvar_lob_reuse_unchanged_set(0);
    engine.execute_with_session(&mut session, "BEGIN").unwrap();
    let result = engine.execute_with_session(&mut session, EDIT);
    sysvar_lob_reuse_unchanged_set(saved);
    result.unwrap();
    assert_ne!(descriptor(&engine).generation, base.generation);
    engine
        .execute_with_session(&mut session, "ROLLBACK")
        .unwrap();
    assert!(doc(&engine, &mut session) == old);
    assert_eq!(descriptor(&engine).base(), base);
}

#[test]
fn wide_delta_snapshot_eviction_and_savepoint_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path());
    seed(&engine);
    let db = engine.db_handle();
    let original = descriptor(&engine);
    let before = db.storage_status();
    engine.execute(MULTI).unwrap();
    let first = check_multi(&engine, false);
    let mut reader = SessionContext::system_default();
    engine
        .execute_with_session(
            &mut reader,
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        )
        .unwrap();
    engine
        .execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    assert!(doc(&engine, &mut reader) == first);
    engine.execute(MULTI_RESIZE).unwrap();
    let current = descriptor(&engine);
    assert_eq!(current.base(), original);
    assert!(current.delta.bytes().len() > 4096);
    let expected = check_multi(&engine, true);
    let after = db.storage_status();
    assert_eq!(
        before.dml_lob_chains_externalized,
        after.dml_lob_chains_externalized
    );
    assert_eq!(
        before.wal_other_page_payload_bytes,
        after.wal_other_page_payload_bytes
    );
    db.set_undo_mem_cache_limit_bytes(1).unwrap();
    let misses = db.undo.read().cache_misses();
    assert!(doc(&engine, &mut reader) == first);
    assert!(db.undo.read().cache_misses() > misses);
    let mut writer = SessionContext::system_default();
    for sql in ["BEGIN", MULTI, "SAVEPOINT s", REWRITE] {
        engine.execute_with_session(&mut writer, sql).unwrap();
    }
    db.set_undo_mem_cache_limit_bytes(1).unwrap();
    engine
        .execute_with_session(&mut writer, "ROLLBACK TO SAVEPOINT s")
        .unwrap();
    assert!(doc(&engine, &mut writer) == first);
    engine
        .execute_with_session(&mut writer, "ROLLBACK")
        .unwrap();
    assert_eq!(descriptor(&engine), current);
    assert!(doc(&engine, &mut writer) == expected);
    engine.execute_with_session(&mut reader, "COMMIT").unwrap();
    db.purge_obsolete_undo();
    assert!(doc(&engine, &mut writer) == expected);
}

#[test]
fn wide_delta_row_space_keeps_the_larger_chain() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON,k JSON)")
        .unwrap();
    e.execute("INSERT INTO docs VALUES(1,JSON_OBJECT('n',0,'pad',REPEAT('x',140000)),JSON_OBJECT('n',0,'pad',REPEAT('y',80000)))").unwrap();
    let base = descriptor(&e);
    let before = e.db_handle().storage_status();
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('a',9500)), k=JSON_SET(k,'$.n',REPEAT('b',9500)) WHERE id=1").unwrap();
    let after = e.db_handle().storage_status();
    assert_eq!(
        after.dml_lob_chains_reused - before.dml_lob_chains_reused,
        1
    );
    assert_eq!(
        after.dml_lob_chains_externalized - before.dml_lob_chains_externalized,
        1
    );
    let current = descriptor(&e);
    assert_eq!(current.base(), base);
    assert!(current.delta.bytes().len() >= 9500);
    let QueryResponse::ResultSet(rs) = e
        .execute("SELECT j,k FROM docs")
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!()
    };
    for (v, c, p, n) in [
        (&rs.rows[0][0], "a", "x", 140000),
        (&rs.rows[0][1], "b", "y", 80000),
    ] {
        assert!(
            v.to_display_string()
                == format!(r#"{{"n": "{}", "pad": "{}"}}"#, c.repeat(9500), p.repeat(n))
        );
    }
}

#[test]
fn wide_delta_multi_splice_windows_and_limits() {
    let base: Vec<u8> = (0..PAD).map(|i| (i % 199) as u8).collect();
    let mut new = base.clone();
    for (p, remove, insert) in [
        (81000, 1, 300),
        (65500, 4096, 0),
        (50000, 600, 1024),
        (16380, 0, 2048),
        (80, 130, 2),
    ] {
        new.splice(p..p + remove, vec![201; insert]);
    }
    let d = JsonDelta::between(&base, &new).unwrap();
    let decoded = JsonDelta::decode(d.bytes(), new.len()).unwrap();
    assert_eq!(decoded.base_len(new.len()), PAD);
    let mut v = base.clone();
    decoded.apply(&mut v).unwrap();
    assert!(v == new);
    for p in (0..new.len()).step_by(101) {
        for n in [1, 75, 16384] {
            let end = (p + n).min(new.len());
            let result = decoded
                .range(p, end, |i, n| Ok(base[i..i + n].to_vec()))
                .unwrap();
            assert!(result == new[p..end]);
        }
    }
    let mut sparse = base.clone();
    for i in 0..128 {
        sparse[i * 512] = 255;
    }
    assert!(JsonDelta::between(&base, &sparse).is_some());
    sparse[128 * 512] = 255;
    assert!(JsonDelta::between(&base, &sparse).is_none());
    let cap = json_delta::CAPACITY;
    for size in [
        254,
        255,
        256,
        12278,
        12279,
        61430,
        61431,
        65534,
        65535,
        65536,
        cap - 18,
        cap - 17,
    ] {
        let mut v = base.clone();
        v.splice(PAD.., vec![250; size]);
        let d = JsonDelta::between(&base, &v);
        if size == cap - 17 {
            assert!(d.is_none());
            continue;
        }
        let d = d.unwrap();
        assert_eq!(
            d.bytes().len(),
            size + if size >= 65535 {
                18
            } else if size >= 255 {
                10
            } else {
                6
            }
        );
        let mut buf = base.clone();
        JsonDelta::decode(d.bytes(), v.len())
            .unwrap()
            .apply(&mut buf)
            .unwrap();
        assert!(buf == v);
        assert!(JsonDelta::decode(&d.bytes()[..d.bytes().len() - 1], v.len()).is_err());
    }
    for bad in [
        &[0u8, 0, 0, 0, 255, 255][..],
        &[0, 0, 0, 0, 255, 255, 1, 0, 0, 0],
        &[0, 0, 0, 0, 255, 255, 255, 255, 0, 0],
    ] {
        assert!(JsonDelta::decode(bad, PAD).is_err());
    }
}

#[test]
fn integer_update_reads_only_original_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    seed(&e);
    let db = e.db_handle();
    let table = db.table("test.docs").unwrap();
    let base = descriptor(&e);
    let Value::Json(original) = check(&e, "0") else {
        panic!()
    };
    e.execute(EDIT).unwrap();
    let patched = descriptor(&e);
    let Value::Json(previous) = check(&e, "7") else {
        panic!()
    };
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.n',8)").unwrap();
    let Value::Json(next) = check(&e, "8") else {
        panic!()
    };
    for (lob, old, max_reads) in [(&base, &original, 0), (&patched, &previous, 2)] {
        let before = db.storage_status();
        let delta = db
            .with_overflow_read(table.id, |file| {
                file.update_json_delta(lob, Some(old), &next)
            })
            .unwrap()
            .unwrap();
        let after = db.storage_status();
        let reads =
            after.buffer_hits + after.buffer_misses - before.buffer_hits - before.buffer_misses;
        assert!(
            reads <= max_reads,
            "read {reads} pages for a leading integer"
        );
        let mut restored = original.clone();
        delta.apply(&mut restored).unwrap();
        assert!(restored == next);
    }
    // A disjoint modification invalidates the suffix shortcut.
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.tail',42)")
        .unwrap();
    let value = doc(&e, &mut SessionContext::system_default());
    assert!(
        value.to_display_string()
            == format!(r#"{{"n": 8, "pad": "{}", "tail": 42}}"#, "p".repeat(PAD))
    );
    assert_eq!(descriptor(&e).base(), base);
}

#[test]
fn external_delta_snapshot_rollback_and_chain_reclamation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON, tag INT)")
        .unwrap();
    e.execute("INSERT INTO docs VALUES(1,JSON_OBJECT('n',0,'pad',REPEAT('p',98304)),0)")
        .unwrap();
    let db = e.db_handle();
    let table = db.table("test.docs").unwrap();
    let base = descriptor(&e);
    let free = |lob: &LobRef| {
        db.with_overflow_read(table.id, |file| file.free_list_contains(lob.first_page_id))
            .unwrap()
    };
    let purge = || {
        for _ in 0..8 {
            if !db.purge_obsolete_undo() {
                break;
            }
        }
    };
    e.execute(SPILL).unwrap();
    let a = descriptor(&e);
    let patch_a = a.delta.spill().unwrap();
    assert_eq!(a.base(), base);
    let first = Overlay::External.verify(&e, false);
    e.execute("UPDATE docs SET tag=1 WHERE id=1").unwrap();
    assert_eq!(descriptor(&e), a);
    purge();
    assert!(!free(patch_a) && !free(&base));
    let mut reader = SessionContext::system_default();
    e.execute_with_session(
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    e.execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    assert!(doc(&e, &mut reader) == first);
    e.execute(SPILL_RESIZE).unwrap();
    let b = descriptor(&e);
    let patch_b = b.delta.spill().unwrap();
    assert_ne!(patch_a.generation, patch_b.generation);
    assert_eq!(b.base(), base);
    db.set_undo_mem_cache_limit_bytes(1).unwrap();
    purge();
    assert!(doc(&e, &mut reader) == first);
    assert!(!free(patch_a) && !free(patch_b) && !free(&base));
    e.execute_with_session(&mut reader, "COMMIT").unwrap();
    purge();
    assert!(free(patch_a) && !free(patch_b) && !free(&base));
    let second = Overlay::External.verify(&e, true);
    let mut writer = SessionContext::system_default();
    for sql in [
        "BEGIN",
        SPILL,
        "SAVEPOINT s",
        REWRITE,
        "ROLLBACK TO SAVEPOINT s",
    ] {
        e.execute_with_session(&mut writer, sql).unwrap();
    }
    assert!(doc(&e, &mut writer) == first);
    let temporary = descriptor(&e);
    db.set_undo_mem_cache_limit_bytes(1).unwrap();
    e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
    purge();
    assert!(free(temporary.delta.spill().unwrap()));
    assert!(!free(patch_b) && !free(&base));
    assert_eq!(descriptor(&e), b);
    assert!(doc(&e, &mut writer) == second);
    e.execute(EDIT).unwrap();
    purge();
    assert!(free(patch_b) && !free(&base));
    check(&e, "7");
    e.execute(SPILL).unwrap();
    let last = descriptor(&e);
    e.execute("DELETE FROM docs").unwrap();
    purge();
    assert!(free(last.delta.spill().unwrap()) && free(&base));
    assert!(db.check_table_lob_integrity(&table).is_empty());
}

#[test]
fn external_delta_compressed_ranges_and_format_checks() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    let saved = sysvar_lob_compression_get();
    sysvar_lob_compression_set(1);
    seed(&e);
    e.execute(SPILL).unwrap();
    sysvar_lob_compression_set(saved);
    let lob = descriptor(&e);
    let chain = lob.delta.spill().unwrap();
    let Value::Json(value) = Overlay::External.verify(&e, false) else {
        panic!()
    };
    let db = e.db_handle();
    db.with_overflow_read(db.table("test.docs").unwrap().id, |file| {
        assert_ne!(file.chain_flags(chain)? & OVFL_FLAG_COMPRESSED, 0);
        for (lo, hi) in [(0, 20), (16358, 16600), (70000, 70200)] {
            assert_eq!(
                file.read_chain_range(&lob, lo as u64, (hi - lo) as u64)?,
                value[lo..hi]
            );
        }
        let mut wrong = lob.clone();
        let JsonDelta::Spilled { chain, .. } = &mut wrong.delta else {
            panic!()
        };
        Arc::make_mut(chain).generation += 1;
        assert!(file.read_chain(&wrong).is_err());
        Ok(())
    })
    .unwrap();
    let mut bytes = Vec::new();
    lob.write_to(&mut bytes).unwrap();
    assert_eq!(bytes.len(), 49);
    assert_eq!(LobRef::read_from(&bytes).unwrap(), lob);
    for len in 21..bytes.len() {
        assert!(LobRef::read_from(&bytes[..len]).is_err());
    }
    // An ownership flag belongs to undo only, never to a live heap row.
    bytes[28] = 1;
    assert!(LobRef::read_from(&bytes).is_err());
    let old = LobRef::decode_descriptor(&bytes, true).unwrap();
    assert_eq!(old.owned_chains().count(), 1);
    assert_eq!(old.restored(), lob);
    bytes[28] = 0;
    bytes[29..33].copy_from_slice(&(lob.first_page_id as u32).to_le_bytes());
    assert!(LobRef::read_from(&bytes).is_err());
    db.checkpoint().unwrap();
    drop(e);
    let reopened = open(dir.path());
    assert_eq!(descriptor(&reopened), lob);
    Overlay::External.verify(&reopened, false);
}

#[test]
fn trailing_integer_window_retains_document_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute("INSERT INTO docs VALUES (1,JSON_OBJECT('pad',REPEAT('p',98304),'tail',1))")
        .unwrap();
    let db = e.db_handle();
    let id = db.table("test.docs").unwrap().id;
    let mut session = SessionContext::system_default();
    let Value::Json(original) = doc(&e, &mut session) else {
        panic!()
    };
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.tail',2)")
        .unwrap();
    let old_lob = descriptor(&e);
    assert!(old_lob.delta.edit_span().unwrap().0 > PAD);
    let Value::Json(old) = doc(&e, &mut session) else {
        panic!()
    };
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.tail',3)")
        .unwrap();
    let Value::Json(new) = doc(&e, &mut session) else {
        panic!()
    };
    assert!(crate::engine::json::to_text(&new).ends_with(r#""tail": 3}"#));
    let before = db.storage_status();
    let delta = db
        .with_overflow_read(id, |file| {
            file.update_json_delta(&old_lob, Some(&old), &new)
        })
        .unwrap()
        .unwrap();
    let after = db.storage_status();
    assert!(
        after.buffer_hits + after.buffer_misses - before.buffer_hits - before.buffer_misses <= 3
    );
    let mut result = original;
    delta.apply(&mut result).unwrap();
    assert!(result == new);
}

#[test]
fn separated_edits_reuse_only_verified_base_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute("INSERT INTO docs VALUES(1,JSON_OBJECT('n',0,'pad',REPEAT('p',65536)))")
        .unwrap();
    let db = e.db_handle();
    let id = db.table("test.docs").unwrap().id;
    let mut session = SessionContext::system_default();
    let get = || {
        let Value::Json(v) = doc(&e, &mut SessionContext::system_default()) else {
            panic!()
        };
        v
    };
    let original = get();
    let base = descriptor(&e);
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('a',8192),'$.tail',REPEAT('b',16384))")
        .unwrap();
    let old_lob = descriptor(&e);
    let old = get();
    let prev = db
        .with_overflow_read(id, |file| Ok(file.resolve_delta(&old_lob)?.into_owned()))
        .unwrap();
    e.execute("UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('c',16384),'$.tail',REPEAT('d',8192))")
        .unwrap();
    let new = get();
    let current = descriptor(&e);
    assert_eq!(current.base(), base);
    let rebased = prev.reuse_gap(original.len(), &old, &new).unwrap();
    let mut restored = original.clone();
    rebased.apply(&mut restored).unwrap();
    assert!(restored == new);
    assert!(
        doc(&e, &mut session).to_display_string()
            == format!(
                r#"{{"n": "{}", "pad": "{}", "tail": "{}"}}"#,
                "c".repeat(16384),
                "p".repeat(65536),
                "d".repeat(8192)
            )
    );
    // The prefix sample still matches. A modified middle byte must rule
    // out the shortcut and force a fresh comparison with the base.
    let mut changed = new.clone();
    changed[48000] = b'q';
    assert!(prev.reuse_gap(original.len(), &old, &changed).is_none());
    let d = db
        .with_overflow_read(id, |file| {
            file.update_json_delta(&old_lob, Some(&old), &changed)
        })
        .unwrap()
        .unwrap();
    let mut buf = original;
    d.apply(&mut buf).unwrap();
    assert!(buf == changed);
    db.with_overflow_read(id, |file| {
        for (p, n) in [(16330, 280), (44000, 256), (81900, 256)] {
            let slice = file.read_chain_range(&current, p as u64, n as u64)?;
            assert_eq!(slice, new[p..p + n]);
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn majority_replacement_preserves_base_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let e = open(dir.path());
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY,j JSON)")
        .unwrap();
    e.execute(
        "INSERT INTO docs VALUES(1,JSON_OBJECT('n',REPEAT('a',40960),'pad',REPEAT('p',24576)))",
    )
    .unwrap();
    let db = e.db_handle();
    let base = descriptor(&e);
    let mut writer = SessionContext::system_default();
    let original = doc(&e, &mut writer);
    e.execute("UPDATE docs SET j=JSON_REPLACE(j,'$.n',REPEAT('b',40960))")
        .unwrap();
    let patched = descriptor(&e);
    assert_eq!(patched.base(), base);
    assert!(patched.delta.spill().unwrap().total_len > base.total_len / 2);
    let expected = doc(&e, &mut writer);
    assert!(
        expected.to_display_string()
            == format!(
                r#"{{"n": "{}", "pad": "{}"}}"#,
                "b".repeat(40960),
                "p".repeat(24576)
            )
    );
    for sql in [
        "BEGIN",
        "UPDATE docs SET j=JSON_REPLACE(j,'$.n',REPEAT('c',98304))",
        "SAVEPOINT s",
        REWRITE,
    ] {
        e.execute_with_session(&mut writer, sql).unwrap();
    }
    db.set_undo_mem_cache_limit_bytes(1).unwrap();
    e.execute_with_session(&mut writer, "ROLLBACK TO SAVEPOINT s")
        .unwrap();
    let large = doc(&e, &mut writer);
    assert!(
        large.to_display_string()
            == format!(
                r#"{{"n": "{}", "pad": "{}"}}"#,
                "c".repeat(98304),
                "p".repeat(24576)
            )
    );
    assert_eq!(descriptor(&e).base(), base);
    e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
    assert!(doc(&e, &mut writer) == expected);
    assert_eq!(descriptor(&e), patched);
    e.execute("UPDATE docs SET j=JSON_REPLACE(j,'$.n',REPEAT('a',40960))")
        .unwrap();
    assert!(doc(&e, &mut writer) == original);
    assert_eq!(descriptor(&e), base);
    e.execute(REWRITE).unwrap();
    assert_ne!(descriptor(&e).generation, base.generation);
}

#[test]
fn large_delta_lengths_reject_noncanonical_or_truncated_headers() {
    let mut header = vec![0u8; 4];
    header.extend_from_slice(&[255; 6]);
    header.extend_from_slice(&70000u32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    for end in 1..18 {
        assert!(JsonDelta::decode(&header[..end], PAD).is_err());
    }
    let d = JsonDelta::decode(&header, PAD).unwrap();
    assert_eq!(d.base_len(PAD), PAD + 70000);
    let mut b = vec![0; PAD + 70000];
    b[70000] = 9;
    d.apply(&mut b).unwrap();
    assert_eq!((b.len(), b[0]), (PAD, 9));
    for bad in [0u32, 254, 65534, u32::MAX] {
        header[10..14].copy_from_slice(&bad.to_le_bytes());
        assert!(JsonDelta::decode(&header, PAD).is_err());
    }
    header[10..14].copy_from_slice(&0u32.to_le_bytes());
    header[14..18].copy_from_slice(&70000u32.to_le_bytes());
    assert!(JsonDelta::decode(&header, PAD).is_err());
}
