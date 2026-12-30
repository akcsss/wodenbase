//! Compiled against each release library by test_storage_upgrade.py.
//! Each invocation is a separate process, including the simulated crashes.
use std::{
    env, fs,
    path::Path,
    time::{Duration, Instant},
};
use wodenbase::engine::{QueryResponse, SessionContext, StorageQueryEngine};
use wodenbase::storage::naming::table_object_path;

const PAD: usize = 96 * 1024;

fn rows(e: &StorageQueryEngine, sql: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(result) = e.execute(sql).unwrap().materialize().unwrap() else {
        panic!("expected rows for {sql}")
    };
    result
        .rows
        .iter()
        .map(|r| r.iter().map(|v| v.to_display_string()).collect())
        .collect()
}

fn verify(e: &StorageQueryEngine, k: i32, n: i32) {
    let v = rows(e, "SELECT k,j,t FROM docs WHERE id=1");
    assert_eq!(v[0][0], k.to_string());
    assert!(v[0][1] == format!(r#"{{"n": {n}, "pad": "{}"}}"#, "p".repeat(PAD)));
    assert!(v[0][2] == "t".repeat(12000));
}

fn heap_versions(root: &Path, e: &StorageQueryEngine, table: &str) -> Vec<u8> {
    let id = e.db_handle().table(table).unwrap().id;
    let b = fs::read(table_object_path(root, "test", table, id, "heap")).unwrap();
    let mut versions = vec![];
    for page in b.chunks_exact(16384).skip(1) {
        let word = |p| u16::from_le_bytes([page[p], page[p + 1]]) as usize;
        for i in 0..word(20) {
            let slot = 64 + i * 5;
            if word(slot + 2) != 0 && page[slot + 4] & 3 == 0 {
                versions.push(page[word(slot)]);
            }
        }
    }
    versions.sort_unstable();
    versions
}

fn main() {
    let args = env::args().collect::<Vec<_>>();
    let dir = Path::new(&args[1]);
    let mode = args[2].as_str();
    let opened = Instant::now();
    let engine = StorageQueryEngine::open(dir);
    if mode == "reject" {
        let err = engine
            .err()
            .expect("an older binary admitted a mixed directory");
        assert!(
            err.message().contains("required reader/writer features"),
            "{err:?}"
        );
        return;
    }
    let e = engine.unwrap();
    let micros = opened.elapsed().as_micros();
    let db = e.db_handle();
    let mut writer = SessionContext::system_default();
    match mode {
        "seed" | "legacy-crash" | "prepare" => {
            e.execute("CREATE TABLE docs(id INT PRIMARY KEY,k INT,j JSON,t LONGTEXT, KEY ix(k))")
                .unwrap();
            e.execute("CREATE TABLE fixed(id INT PRIMARY KEY,v INT)")
                .unwrap();
            e.execute("INSERT INTO fixed VALUES(1,10),(2,20),(3,30),(4,40),(5,50)")
                .unwrap();
            e.execute("INSERT INTO docs VALUES(1,10,JSON_OBJECT('n',1,'pad',REPEAT('p',98304)),REPEAT('t',12000)),(2,20,NULL,NULL),(3,30,NULL,NULL)").unwrap();
            std::thread::sleep(Duration::from_millis(5));
            let timestamp = rows(&e, "SELECT NOW(6)")[0][0].clone();
            fs::write(dir.with_extension("timestamp"), timestamp).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            // One owned JSON chain and one borrowed LONGTEXT chain in v15.
            e.execute("UPDATE docs SET j=JSON_SET(j,'$.n',2),k=11 WHERE id=1")
                .unwrap();
            db.checkpoint().unwrap();
            assert_eq!(heap_versions(dir, &e, "docs"), [9, 9, 9]);
            assert_eq!(heap_versions(dir, &e, "fixed"), [9; 5]);
            if mode == "prepare" {
                for sql in [
                    "XA START 'upgrade-test'",
                    "UPDATE docs SET k=90,j=JSON_SET(j,'$.n',90) WHERE id=1",
                    "XA END 'upgrade-test'",
                    "XA PREPARE 'upgrade-test'",
                ] {
                    e.execute_with_session(&mut writer, sql).unwrap();
                }
                db.flush_dirty_data().unwrap();
                std::process::exit(88);
            }
            if mode == "legacy-crash" {
                e.execute("UPDATE docs SET k=12 WHERE id=1").unwrap();
                e.execute_with_session(&mut writer, "BEGIN").unwrap();
                e.execute_with_session(
                    &mut writer,
                    "UPDATE docs SET k=91,j=JSON_SET(j,'$.n',91) WHERE id=1",
                )
                .unwrap();
                e.execute_with_session(&mut writer, "DELETE FROM fixed WHERE id=3")
                    .unwrap();
                db.flush_dirty_data().unwrap();
                std::process::exit(86);
            }
        }
        "upgrade" | "mixed-crash" | "resolve" => {
            if mode == "resolve" {
                db.set_undo_mem_cache_limit_bytes(1).unwrap();
                e.execute_with_session(&mut writer, "XA ROLLBACK 'upgrade-test'")
                    .unwrap();
            }
            verify(&e, if mode == "mixed-crash" { 12 } else { 11 }, 2);
            assert_eq!(rows(&e, "SELECT COUNT(*) FROM fixed")[0][0], "5");
            db.checkpoint().unwrap();
            if mode == "upgrade" {
                assert_eq!(heap_versions(dir, &e, "docs"), [9, 9, 9]);
                assert_eq!(heap_versions(dir, &e, "fixed"), [9; 5]);
            }
            db.set_undo_mem_cache_limit_bytes(1).unwrap();
            let ts = fs::read_to_string(dir.with_extension("timestamp")).unwrap();
            let history = format!("SELECT k,j,t FROM docs FOR SYSTEM_TIME AS OF '{ts}' WHERE id=1");
            let before = rows(&e, &history);
            assert_eq!(before[0][0], "10");
            assert!(before[0][1] == format!(r#"{{"n": 1, "pad": "{}"}}"#, "p".repeat(PAD)));
            assert!(before[0][2] == "t".repeat(12000));
            e.execute("UPDATE docs SET k=13,j=JSON_SET(j,'$.n',3) WHERE id=1")
                .unwrap();
            e.execute("UPDATE fixed SET v=v+1 WHERE id=2").unwrap();
            e.execute("INSERT INTO docs VALUES(4,40,NULL,NULL)")
                .unwrap();
            assert!(rows(&e, &history) == before);
            verify(&e, 13, 3);
            db.checkpoint().unwrap();
            let versions = heap_versions(dir, &e, "docs");
            assert_eq!(versions, [9, 9, 13, 13]);
            assert_eq!(heap_versions(dir, &e, "fixed"), [9, 9, 9, 9, 13]);
            println!("mode={mode} open_us={micros} docs={versions:?} fixed=[9,9,9,9,13]");
            for sql in [
                "BEGIN",
                "UPDATE docs SET k=77,j=JSON_SET(j,'$.n',77) WHERE id=1",
                "DELETE FROM docs WHERE id=2",
            ] {
                e.execute_with_session(&mut writer, sql).unwrap();
            }
            if mode == "mixed-crash" {
                db.flush_dirty_data().unwrap();
                std::process::exit(87);
            }
            e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
            verify(&e, 13, 3);
        }
        "verify" => {
            verify(&e, 13, 3);
            assert_eq!(
                rows(&e, "SELECT id FROM docs FORCE INDEX(ix) WHERE k=13")[0][0],
                "1"
            );
            assert_eq!(
                rows(&e, "SELECT id FROM docs FORCE INDEX(ix) WHERE k=20")[0][0],
                "2"
            );
            assert!(rows(
                &e,
                "SELECT id FROM docs FORCE INDEX(ix) WHERE k IN (77,90,91)"
            )
            .is_empty());
            assert_eq!(rows(&e, "CHECK TABLE docs EXTENDED")[0][3], "OK");
            assert_eq!(rows(&e, "SELECT id FROM docs ORDER BY id").len(), 4);
            assert_eq!(rows(&e, "SELECT v FROM fixed WHERE id=2")[0][0], "21");
            let ts = fs::read_to_string(dir.with_extension("timestamp")).unwrap();
            assert_eq!(
                rows(
                    &e,
                    &format!("SELECT k FROM docs FOR SYSTEM_TIME AS OF '{ts}' WHERE id=1")
                )[0][0],
                "10"
            );
            assert_eq!(heap_versions(dir, &e, "fixed"), [9, 9, 9, 9, 13]);
            println!("mode=verify open_us={micros}");
        }
        "finish" => {
            assert_eq!(heap_versions(dir, &e, "fixed"), [9, 9, 9, 9, 13]);
            e.execute("UPDATE fixed SET v=v+100").unwrap();
            db.checkpoint().unwrap();
            assert_eq!(heap_versions(dir, &e, "fixed"), [13; 5]);
            assert_eq!(rows(&e, "SELECT SUM(v) FROM fixed")[0][0], "651");
            assert_eq!(rows(&e, "CHECK TABLE fixed EXTENDED")[0][3], "OK");
        }
        _ => panic!("unknown test mode"),
    }
    e.shutdown().unwrap();
}
