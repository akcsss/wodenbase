//! P1-C3: implement actual CHECKSUM TABLE behavior.
//!
//! Previously CHECKSUM TABLE t returned 1064.
//! pt-table-checksum and wodenbase-replica-diff need stable row digests to compare
//! primary/replica data; add CRC32-based checksums. These tests establish:
//!
//! Two output columns, Table and Checksum.
//! Identical data yields deterministic identical checksums.
//! Data changes alter the checksum.
//! Missing tables yield NULL without blocking later tables.
//! Comma-separated multiple tables return one row each.
//! QUICK and EXTENDED options are accepted and ignored.
//! Empty tables yield CRC32's initial value, zero.

use super::support::execute_materialized as exec;
use super::*;

#[test]
fn checksum_table_returns_two_columns() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    exec(&engine, &mut session, "INSERT INTO t VALUES (1), (2)").unwrap();

    let QueryResponse::ResultSet(rs) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    let names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
    assert_eq!(names, vec!["Table".to_string(), "Checksum".to_string()]);
    assert_eq!(rs.rows.len(), 1);
    assert!(matches!(rs.rows[0][1], Value::Int(_)));
}

#[test]
fn checksum_table_is_deterministic_for_same_data() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(
        &engine,
        &mut session,
        "CREATE TABLE t (id INT PRIMARY KEY, label VARCHAR(32))",
    )
    .unwrap();
    exec(
        &engine,
        &mut session,
        "INSERT INTO t VALUES (1,'a'),(2,'b'),(3,'c')",
    )
    .unwrap();

    let QueryResponse::ResultSet(rs1) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    let QueryResponse::ResultSet(rs2) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs1.rows[0][1], rs2.rows[0][1]);
}

#[test]
fn checksum_table_changes_when_data_changes() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    exec(&engine, &mut session, "INSERT INTO t VALUES (1)").unwrap();
    let QueryResponse::ResultSet(rs1) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    exec(&engine, &mut session, "INSERT INTO t VALUES (2)").unwrap();
    let QueryResponse::ResultSet(rs2) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    assert_ne!(
        rs1.rows[0][1], rs2.rows[0][1],
        "checksum must change after INSERT"
    );
}

#[test]
fn checksum_table_handles_missing_table_with_null() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();

    let QueryResponse::ResultSet(rs) =
        exec(&engine, &mut session, "CHECKSUM TABLE no_such").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows.len(), 1);
    assert!(matches!(rs.rows[0][1], Value::Null));
}

#[test]
fn checksum_table_multi_table_returns_row_per_table() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE a (id INT PRIMARY KEY)").unwrap();
    exec(&engine, &mut session, "CREATE TABLE b (id INT PRIMARY KEY)").unwrap();
    exec(&engine, &mut session, "INSERT INTO a VALUES (1)").unwrap();
    exec(&engine, &mut session, "INSERT INTO b VALUES (1)").unwrap();

    let QueryResponse::ResultSet(rs) = exec(&engine, &mut session, "CHECKSUM TABLE a, b").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows.len(), 2);
}

#[test]
fn checksum_table_with_missing_table_still_returns_others() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(
        &engine,
        &mut session,
        "CREATE TABLE present (id INT PRIMARY KEY)",
    )
    .unwrap();
    exec(&engine, &mut session, "INSERT INTO present VALUES (1)").unwrap();

    let QueryResponse::ResultSet(rs) =
        exec(&engine, &mut session, "CHECKSUM TABLE present, missing").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows.len(), 2);
    // Real table comes first, gets a real checksum.
    assert!(matches!(rs.rows[0][1], Value::Int(_)));
    // Missing table gets NULL but is reported (no error).
    assert!(matches!(rs.rows[1][1], Value::Null));
}

#[test]
fn checksum_table_accepts_quick_option() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE t (id INT PRIMARY KEY)").unwrap();

    let QueryResponse::ResultSet(rs) =
        exec(&engine, &mut session, "CHECKSUM TABLE t QUICK").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows.len(), 1);
}

#[test]
fn checksum_table_accepts_extended_option() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE t (id INT PRIMARY KEY)").unwrap();

    let QueryResponse::ResultSet(rs) =
        exec(&engine, &mut session, "CHECKSUM TABLE t EXTENDED").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows.len(), 1);
}

#[test]
fn checksum_table_empty_table_returns_zero() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    exec(&engine, &mut session, "CREATE TABLE t (id INT PRIMARY KEY)").unwrap();

    // Empty table: CRC32 hasher with no input finalizes to 0.
    let QueryResponse::ResultSet(rs) = exec(&engine, &mut session, "CHECKSUM TABLE t").unwrap()
    else {
        panic!("expected result set");
    };
    assert_eq!(rs.rows[0][1], Value::Int(0));
}

fn checksum(engine: &StorageQueryEngine, session: &mut SessionContext, table: &str) -> Value {
    let QueryResponse::ResultSet(rs) =
        exec(engine, session, &format!("CHECKSUM TABLE {table}")).unwrap()
    else {
        panic!("expected result set");
    };
    rs.rows[0][1].clone()
}

/// Independent oracle: the previous materialized scan and per-field CRC.
fn materialized_checksum(engine: &StorageQueryEngine, table: &str) -> Value {
    let txn = engine.db.begin_read_only_txn().unwrap();
    let rows = engine.db.scan_rows(table, txn).unwrap();
    let mut hasher = crc32fast::Hasher::new();
    for row in rows {
        for (i, value) in row.values.iter().enumerate() {
            if i != 0 {
                hasher.update(&[0]);
            }
            hasher.update(value.to_display_string().as_bytes());
        }
        hasher.update(&[1]);
    }
    engine.db.rollback_txn(txn.txn_id).unwrap();
    Value::Int(hasher.finalize() as i64)
}

#[test]
fn checksum_table_matches_materialized_scan_across_batches_partitions_and_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for suffix in ["", " PARTITION BY HASH(id) PARTITIONS 3"] {
        exec(&engine, &mut session, &format!(
            "CREATE TABLE wide_rows (id INT PRIMARY KEY, c CHAR(25), payload VARCHAR(2000), n DECIMAL(15,2), d DATE){suffix}"
        )).unwrap();
        // >64 physical pages even within each partition; force range boundaries.
        for batch in 0..8 {
            let rows = (batch * 256..(batch + 1) * 256)
                .map(|i| {
                    format!(
                        "({i}, '中文  ', '{}', -12.34, '2026-09-15')",
                        "x".repeat(1800)
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            exec(
                &engine,
                &mut session,
                &format!("INSERT INTO wide_rows VALUES {rows}"),
            )
            .unwrap();
        }
        assert_eq!(
            checksum(&engine, &mut session, "wide_rows"),
            materialized_checksum(&engine, "test.wide_rows")
        );
        exec(&engine, &mut session, "ALTER TABLE wide_rows ADD COLUMN added CHAR(12) DEFAULT 'default  ', ALGORITHM=INSTANT").unwrap();
        assert_eq!(
            checksum(&engine, &mut session, "wide_rows"),
            materialized_checksum(&engine, "test.wide_rows")
        );
        exec(
            &engine,
            &mut session,
            "DELETE FROM wide_rows WHERE id IN (0,255,256,2047)",
        )
        .unwrap();
        assert_eq!(
            checksum(&engine, &mut session, "wide_rows"),
            materialized_checksum(&engine, "test.wide_rows")
        );
        exec(&engine, &mut session, "SET SESSION wb_parallel_degree=1").unwrap();
        assert_eq!(
            assert_logical_readback(&engine, &mut session, "wide_rows", "*"),
            1
        );
        exec(&engine, &mut session, "SET SESSION wb_parallel_degree=4").unwrap();
        let workers = assert_logical_readback(&engine, &mut session, "wide_rows", "*");
        if suffix.is_empty() && crate::planner::default_parallel_degree() > 1 {
            assert!(workers > 1 && workers <= 4);
        }
        exec(&engine, &mut session, "DROP TABLE wide_rows").unwrap();
    }
}

#[test]
fn checksum_table_preserves_snapshot_order_and_forwarded_lob_values() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut writer = SessionContext::default();
    exec(
        &engine,
        &mut writer,
        "CREATE TABLE changing (id INT PRIMARY KEY, payload MEDIUMTEXT, n INT) PCTFREE=0",
    )
    .unwrap();
    let rows = (0..200)
        .map(|id| format!("({id}, '{}', {id})", "s".repeat(128)))
        .collect::<Vec<_>>()
        .join(",");
    exec(
        &engine,
        &mut writer,
        &format!("INSERT INTO changing VALUES {rows}"),
    )
    .unwrap();
    let original = materialized_checksum(&engine, "test.changing");
    let mut reader = SessionContext::default();
    exec(
        &engine,
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    exec(
        &engine,
        &mut reader,
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
    )
    .unwrap();
    assert_eq!(checksum(&engine, &mut reader, "changing"), original);
    exec(&engine, &mut writer, "BEGIN").unwrap();
    exec(
        &engine,
        &mut writer,
        "UPDATE changing SET payload=REPEAT('g',8000), n=-1 WHERE id=0",
    )
    .unwrap();
    exec(
        &engine,
        &mut writer,
        "UPDATE changing SET payload=REPEAT('z',200000), n=-2 WHERE id=2",
    )
    .unwrap();
    exec(&engine, &mut writer, "DELETE FROM changing WHERE id=1").unwrap();
    exec(
        &engine,
        &mut writer,
        "INSERT INTO changing VALUES (999,'new',999)",
    )
    .unwrap();
    let own_writes = checksum(&engine, &mut writer, "changing");
    assert_ne!(own_writes, original);
    assert_eq!(checksum(&engine, &mut reader, "changing"), original);
    exec(&engine, &mut writer, "COMMIT").unwrap();
    // An undo row near the start must stay there, not be appended at scan end.
    assert_eq!(checksum(&engine, &mut reader, "changing"), original);
    assert_eq!(checksum(&engine, &mut writer, "changing"), own_writes);
    assert_eq!(own_writes, materialized_checksum(&engine, "test.changing"));
    exec(&engine, &mut reader, "COMMIT").unwrap();
    exec(&engine, &mut writer, "BEGIN").unwrap();
    exec(&engine, &mut writer, "UPDATE changing SET n=42 WHERE id=3").unwrap();
    exec(&engine, &mut writer, "ROLLBACK").unwrap();
    assert_eq!(checksum(&engine, &mut writer, "changing"), own_writes);
}

#[test]
fn checksum_table_read_committed_refreshes_between_statements() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut writer = SessionContext::default();
    exec(
        &engine,
        &mut writer,
        "CREATE TABLE changing (id INT PRIMARY KEY, v INT)",
    )
    .unwrap();
    exec(&engine, &mut writer, "INSERT INTO changing VALUES (1,10)").unwrap();
    let mut reader = SessionContext::default();
    exec(
        &engine,
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
    )
    .unwrap();
    exec(&engine, &mut reader, "BEGIN").unwrap();
    let original = checksum(&engine, &mut reader, "changing");
    exec(&engine, &mut writer, "UPDATE changing SET v=99 WHERE id=1").unwrap();
    let updated = checksum(&engine, &mut reader, "changing");
    assert_ne!(updated, original);
    assert_eq!(updated, materialized_checksum(&engine, "test.changing"));
    exec(&engine, &mut reader, "COMMIT").unwrap();
}

fn logical_digest(
    engine: &StorageQueryEngine,
    session: &mut SessionContext,
    table: &str,
) -> (u64, String, i64) {
    let QueryResponse::ResultSet(rs) = exec(
        engine,
        session,
        &format!("CHECKSUM TABLE {table} WB_DIGEST_V1"),
    )
    .unwrap() else {
        panic!("expected digest");
    };
    assert_eq!(
        rs.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        ["Table", "Rows", "WB_DIGEST_V1", "Workers"]
    );
    assert_eq!(rs.rows.len(), 1);
    let [Value::String(_), Value::UInt(n), Value::String(hash), Value::Int(workers)] =
        rs.rows[0].as_slice()
    else {
        panic!("unexpected digest response: {:?}", rs.rows);
    };
    (*n, hash.clone(), *workers)
}

fn assert_logical_readback(
    engine: &StorageQueryEngine,
    session: &mut SessionContext,
    table: &str,
    columns: &str,
) -> i64 {
    let QueryResponse::ResultSet(rs) =
        exec(engine, session, &format!("SELECT {columns} FROM {table}")).unwrap()
    else {
        panic!("expected reference rows");
    };
    let mut hash = 0u128;
    let mut packet = Vec::new();
    for row in &rs.rows {
        crate::mysql::protocol::text_row_packet_into_with_columns(
            row,
            &mut packet,
            Some("utf8mb4"),
            Some(&rs.columns),
        );
        hash = hash.wrapping_add(xxhash_rust::xxh3::xxh3_128(&packet));
    }
    let (count, actual, workers) = logical_digest(engine, session, table);
    assert_eq!(count, rs.rows.len() as u64);
    assert_eq!(actual, format!("{hash:032x}"));
    workers
}

#[test]
fn wb_digest_matches_text_rows_and_detects_same_count_changes() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SET SESSION time_zone='+00:00'",
        "CREATE TABLE t(i BIGINT UNSIGNED, v VARCHAR(64), d DECIMAL(19,4), ts TIMESTAMP(3), b VARBINARY(5) INVISIBLE)",
        "CREATE TABLE other LIKE t",
    ] { exec(&engine, &mut session, sql).unwrap(); }
    let empty = logical_digest(&engine, &mut session, "test.t");
    assert_eq!(empty, (0, "0".repeat(32), 1));
    let a = "(18446744073709551615,'中文',-7.3200,'2025-02-03 12:34:56.120',X'00FF')";
    let b = "(NULL,'',NULL,NULL,NULL)";
    for (table, rows) in [
        ("t", format!("{a},{b},{a}")),
        ("other", format!("{a},{a},{b}")),
    ] {
        exec(
            &engine,
            &mut session,
            &format!("INSERT INTO {table}(i,v,d,ts,b) VALUES {rows}"),
        )
        .unwrap();
        assert_logical_readback(&engine, &mut session, table, "i,v,d,ts,b");
    }
    let initial = logical_digest(&engine, &mut session, "t");
    assert_eq!(initial, logical_digest(&engine, &mut session, "other"));
    exec(
        &engine,
        &mut session,
        "UPDATE t SET b=X'01' WHERE i IS NULL",
    )
    .unwrap();
    let changed = logical_digest(&engine, &mut session, "t");
    assert_eq!(initial.0, changed.0);
    assert_ne!(initial.1, changed.1);
    assert!(exec(&engine, &mut session, "CHECKSUM TABLE missing WB_DIGEST_V1").is_err());
    assert!(exec(&engine, &mut session, "CHECKSUM TABLE t QUICK WB_DIGEST_V1").is_err());
    assert!(exec(
        &engine,
        &mut session,
        "CHECKSUM TABLE t WB_DIGEST_V1 EXTENDED"
    )
    .is_err());
}

#[test]
fn wb_digest_preserves_snapshot_and_projection_order() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut writer = SessionContext::default();
    let mut reader = SessionContext::default();
    for sql in [
        "CREATE TABLE t(id INT PRIMARY KEY, n INT, v TEXT)",
        "INSERT INTO t VALUES(1,3,'a'),(2,4,NULL)",
        "ALTER TABLE t ADD COLUMN added INT DEFAULT 77 FIRST",
        "ALTER TABLE t DROP COLUMN n",
    ] {
        exec(&engine, &mut writer, sql).unwrap();
    }
    assert_logical_readback(&engine, &mut writer, "t", "added,id,v");
    exec(
        &engine,
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    exec(
        &engine,
        &mut reader,
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
    )
    .unwrap();
    let old = logical_digest(&engine, &mut reader, "t");
    exec(&engine, &mut writer, "BEGIN").unwrap();
    exec(
        &engine,
        &mut writer,
        "UPDATE t SET v=REPEAT('z',10000) WHERE id=1",
    )
    .unwrap();
    exec(&engine, &mut writer, "DELETE FROM t WHERE id=2").unwrap();
    let new = logical_digest(&engine, &mut writer, "t");
    assert_ne!(new.1, old.1);
    assert_eq!(new.0, 1);
    assert_eq!(old, logical_digest(&engine, &mut reader, "t"));
    exec(&engine, &mut writer, "COMMIT").unwrap();
    assert_eq!(old, logical_digest(&engine, &mut reader, "t"));
    exec(&engine, &mut reader, "COMMIT").unwrap();
    assert_eq!(new, logical_digest(&engine, &mut reader, "t"));
    assert_logical_readback(&engine, &mut reader, "t", "added,id,v");
}

#[test]
fn wb_digest_rejects_restricted_tables_and_keeps_legacy_serde() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE TABLE protected_t(id INT PRIMARY KEY)",
        "INSERT INTO protected_t VALUES (1),(2)",
        "CREATE USER digest_reader",
    ] {
        exec(&engine, &mut root, sql).unwrap();
    }
    let mut user = SessionContext {
        user: "digest_reader".into(),
        login_user: "digest_reader".into(),
        authenticated_as: AccountKey::new("digest_reader", "%"),
        connection_id: 77298,
        ..SessionContext::default()
    };
    let sql = "CHECKSUM TABLE protected_t WB_DIGEST_V1";
    assert!(exec(&engine, &mut user, sql).is_err());
    exec(
        &engine,
        &mut root,
        "GRANT SELECT ON test.protected_t TO digest_reader",
    )
    .unwrap();
    assert_eq!(logical_digest(&engine, &mut user, "protected_t").0, 2);
    exec(
        &engine,
        &mut root,
        "ALTER TABLE protected_t ENABLE ROW LEVEL SECURITY",
    )
    .unwrap();
    exec(
        &engine,
        &mut root,
        "CREATE POLICY read_one ON protected_t USING(id=1)",
    )
    .unwrap();
    assert_eq!(exec(&engine, &mut user, sql).unwrap_err().code(), 1235);
    let old = r#"{"ChecksumTable":{"tables":["t"],"quick":false}}"#;
    let stmt: crate::parser::Statement = serde_json::from_str(old).unwrap();
    assert_eq!(serde_json::to_string(&stmt).unwrap(), old);
}

#[test]
fn wb_digest_ranges_cover_open_ends_and_merge_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for stmt in [
        "CREATE TABLE bins(v VARCHAR(20), i BIGINT NOT NULL)",
        "INSERT INTO bins VALUES (NULL,-99),('left',-10),('mid',0),('x',20),('x',20),('right',123)",
    ] {
        exec(&engine, &mut session, stmt).unwrap();
    }
    let whole = logical_digest(&engine, &mut session, "bins");
    let QueryResponse::ResultSet(rs) = exec(
        &engine,
        &mut session,
        "CHECKSUM TABLE bins WB_DIGEST_V1 RANGES 2 -10 10 4",
    )
    .unwrap() else {
        panic!("missing digest buckets")
    };
    assert_eq!(rs.columns[4].name, "Bucket");
    assert_eq!(rs.rows.len(), 4);
    let mut hash = 0u128;
    for (i, row) in rs.rows.iter().enumerate() {
        assert_eq!(row[4], Value::Int(i as i64));
        assert_eq!(row[1], Value::UInt([2, 1, 0, 3][i]));
        hash = hash.wrapping_add(u128::from_str_radix(&row[2].to_display_string(), 16).unwrap());
    }
    assert_eq!(format!("{hash:032x}"), whole.1);
    for args in [
        "2 0 0 1",
        "2 0 1 4097",
        "0 0 1 1",
        "3 0 1 1",
        "1 0 1 1",
        "2 0 1 1 junk",
        "2 0 1 0",
    ] {
        assert!(
            exec(
                &engine,
                &mut session,
                &format!("CHECKSUM TABLE bins WB_DIGEST_V1 RANGES {args}")
            )
            .is_err(),
            "{args}"
        );
    }
}
