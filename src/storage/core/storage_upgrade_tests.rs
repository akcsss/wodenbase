//! Mixed-page and interruption coverage. The release driver also exercises
//! complete directories produced by the unmodified previous engine.
use super::*;
use crate::engine::{QueryResponse, SessionContext, StorageQueryEngine};
use crate::storage::control::{Control, DirectoryFormat, PATH};

fn open(root: &Path) -> StorageQueryEngine {
    let mut cfg = test_storage_config(DurabilityMode::Strict, true);
    cfg.startup_validation = StartupValidationMode::Full;
    StorageQueryEngine::open_with_storage_config_without_background_workers(root, cfg).unwrap()
}

fn data(e: &StorageQueryEngine, session: &mut SessionContext) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(rs) = e
        .execute_with_session(
            session,
            "SELECT id,k,JSON_EXTRACT(j,'$.n'),OCTET_LENGTH(t) FROM docs ORDER BY id",
        )
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("expected rows")
    };
    rs.rows
        .iter()
        .map(|row| row.iter().map(Value::to_display_string).collect())
        .collect()
}

fn control(root: &Path) -> Control {
    Control::load(root).unwrap().unwrap()
}

fn versions(path: &Path) -> Vec<u8> {
    let mut versions = Vec::new();
    let bytes = fs::read(path).unwrap();
    for page in bytes.chunks_exact(PAGE_SIZE).skip(1) {
        for slot_id in 0..read_u16(page, 20) as usize {
            let entry = PAGE_HEADER_SIZE + slot_id * SLOT_SIZE;
            if read_u16(page, entry + 2) > 0
                && page[entry + 4] & (ROW_FLAG_DELETED | ROW_FLAG_FREE) == 0
            {
                versions.push(page[read_u16(page, entry) as usize]);
            }
        }
    }
    versions
}

// Without overlays the current encoder emits the exact v9 body. Use a
// checkpointed page so only its version tags and checksum need adjusting.
fn prepare(root: &Path, crash: bool) -> PathBuf {
    let e = open(root);
    e.execute("CREATE TABLE docs(id INT PRIMARY KEY, k INT, j JSON, t LONGTEXT, KEY ix(k))")
        .unwrap();
    e.execute("INSERT INTO docs VALUES (1,10,JSON_OBJECT('n',1,'pad',REPEAT('a',96000)),REPEAT('t',16000)),(2,20,'{\"n\":2}','t'),(3,30,'{\"n\":3}','tt')").unwrap();
    let path = t_path(
        root,
        "docs",
        e.db_handle().table("test.docs").unwrap().id,
        "heap",
    );
    e.db_handle().checkpoint().unwrap();
    if crash {
        // Leave real WAL and an uncommitted write on a separate table.
        e.execute("CREATE TABLE interruption(id INT PRIMARY KEY)")
            .unwrap();
        e.execute("INSERT INTO interruption VALUES(1)").unwrap();
        let mut writer = SessionContext::system_default();
        e.execute_with_session(&mut writer, "BEGIN").unwrap();
        e.execute_with_session(&mut writer, "INSERT INTO interruption VALUES(2)")
            .unwrap();
        e.db_handle().flush_dirty_data().unwrap();
    } else {
        e.shutdown().unwrap();
    }
    drop(e);
    let mut bytes = fs::read(&path).unwrap();
    for page in bytes.chunks_exact_mut(PAGE_SIZE).skip(1) {
        for slot_id in 0..read_u16(page, 20) as usize {
            let offset = read_u16(page, PAGE_HEADER_SIZE + slot_id * SLOT_SIZE) as usize;
            assert_eq!(page[offset], MVCC_ROW_VERSION);
            page[offset] = LEGACY_ROW_VERSION;
        }
        refresh_page_checksum(page);
    }
    fs::write(&path, bytes).unwrap();
    let mut marker = fs::read(root.join(PATH)).unwrap();
    let legacy = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/storage-format-v1/mvcc-v9-undo-v15-control.bin"
    ));
    marker[56..88].copy_from_slice(&legacy[56..88]);
    let crc = crc32fast::hash(&marker[..124]);
    marker[124..].copy_from_slice(&crc.to_le_bytes());
    fs::write(root.join(PATH), marker).unwrap();
    assert_eq!(control(root).format, DirectoryFormat::Legacy);
    assert_eq!(versions(&path), vec![9, 9, 9]);
    path
}

#[test]
fn storage_upgrade_lazy_rows_rollback_and_restart() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let path = prepare(root, false);
    let prior = control(root);
    let old_file = fs::read(&path).unwrap();
    let e = open(root);
    let c = control(root);
    assert_eq!(c.uuid, prior.uuid);
    assert_eq!(c.format, DirectoryFormat::Mixed);
    let mut reader = SessionContext::system_default();
    let mut writer = SessionContext::system_default();
    let old = data(&e, &mut reader);
    assert_eq!(old[0], ["1", "10", "1", "16000"]);
    e.db_handle().checkpoint().unwrap();
    assert_eq!(fs::read(&path).unwrap(), old_file);
    e.execute_with_session(
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    e.execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    assert_eq!(data(&e, &mut reader), old);
    e.execute("UPDATE docs SET k=11,j=JSON_SET(j,'$.n',11) WHERE id=1")
        .unwrap();
    e.execute("INSERT INTO docs VALUES(4,40,'{\"n\":4}','four')")
        .unwrap();
    e.db_handle().checkpoint().unwrap();
    assert_eq!(versions(&path), [13, 9, 9, 13]);
    assert_eq!(data(&e, &mut reader), old);
    e.execute_with_session(&mut reader, "COMMIT").unwrap();
    let committed = data(&e, &mut reader);
    assert_eq!(committed[0], ["1", "11", "11", "16000"]);
    assert_eq!(committed.len(), 4);
    for sql in [
        "BEGIN",
        "UPDATE docs SET k=22 WHERE id=2",
        "SAVEPOINT s",
        "DELETE FROM docs WHERE id=3",
        "UPDATE docs SET j=JSON_SET(j,'$.n',REPEAT('z',70000)) WHERE id=1",
        "ROLLBACK TO SAVEPOINT s",
    ] {
        e.execute_with_session(&mut writer, sql).unwrap();
    }
    let mut interim = committed.clone();
    interim[1][1] = "22".into();
    assert_eq!(data(&e, &mut writer), interim);
    e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
    assert_eq!(data(&e, &mut reader), committed);
    e.shutdown().unwrap();
    drop(e);
    let reopened = open(root);
    assert_eq!(data(&reopened, &mut reader), committed);
    assert_eq!(control(root).uuid, prior.uuid);
    assert_eq!(control(root).format, DirectoryFormat::Mixed);
}

#[test]
fn storage_upgrade_crash_before_and_after_replay() {
    const ROOT: &str = "WB_TEST_STORAGE_UPGRADE_DIR";
    if let Some(root) = std::env::var_os(ROOT) {
        let _db = open(Path::new(&root));
        panic!("did not interrupt upgrade");
    }
    for point in ["fenced", "replayed"] {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        prepare(root, true);
        let uuid = control(root).uuid;
        let exit=std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact","storage::core::tests::storage_upgrade::storage_upgrade_crash_before_and_after_replay","--nocapture"])
            .env(ROOT,root).env("WB_TEST_STORAGE_UPGRADE_EXIT",point).status().unwrap();
        assert_eq!(exit.code(), Some(86));
        assert_eq!(control(root).format, DirectoryFormat::Upgrading);
        assert_eq!(control(root).uuid, uuid);
        for _ in 0..2 {
            let e = open(root);
            assert_eq!(control(root).format, DirectoryFormat::Mixed);
            assert_eq!(control(root).uuid, uuid);
            let QueryResponse::ResultSet(rows) = e
                .execute("SELECT id FROM interruption")
                .unwrap()
                .materialize()
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(rows.rows, vec![vec![Value::Int(1)]]);
            assert_eq!(data(&e, &mut SessionContext::system_default()).len(), 3);
            e.db_handle().checkpoint().unwrap();
        }
    }
}

#[test]
fn storage_upgrade_preflight_preserves_legacy_on_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = prepare(root, false);
    let before = fs::read(root.join(PATH)).unwrap();
    let heap = fs::read(&path).unwrap();
    let cfg = test_storage_config(DurabilityMode::Memory, false);
    assert!(Database::open_with_config(root, cfg)
        .err()
        .unwrap()
        .message()
        .contains("WAL recovery"));
    assert_eq!(fs::read(root.join(PATH)).unwrap(), before);
    assert_eq!(fs::read(&path).unwrap(), heap);
}
