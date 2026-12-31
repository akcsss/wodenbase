use super::*;
use crate::engine::executor::StorageQueryEngine;
use crate::mysql::packet::{read_packet, write_packet};
use crate::mysql::protocol::{
    CLIENT_CAN_HANDLE_EXPIRED_PASSWORDS, CLIENT_CONNECT_WITH_DB, CLIENT_PLUGIN_AUTH,
    CLIENT_SECURE_CONNECTION,
};
use crate::types::Value;
use tokio::net::TcpListener;

fn execute(engine: &StorageQueryEngine, sql: &str) -> QueryResponse {
    engine
        .execute_with_session(&mut SessionContext::default(), sql)
        .unwrap()
}

struct Client {
    stream: TcpStream,
    server: tokio::task::JoinHandle<()>,
}

impl Client {
    async fn connect(engine: Arc<StorageQueryEngine>, user: &str, database: Option<&str>) -> Self {
        Self::login(engine, user, database, 0, false).await
    }

    async fn login(
        engine: Arc<StorageQueryEngine>,
        user: &str,
        database: Option<&str>,
        extra_flags: u32,
        fail_attrs: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (socket, peer) = listener.accept().await.unwrap();
        let server = tokio::spawn(async move {
            let mut session = Session::new(
                10,
                peer,
                socket,
                None,
                engine.clone(),
                engine.registry().clone(),
            );
            session.fail_attrs_charge = fail_attrs;
            let result = session.run().await;
            if fail_attrs {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            } else {
                result.unwrap();
            }
        });
        let mut client = Self { stream, server };
        assert_eq!(client.packet().await.sequence_id, 0);
        let flags = extra_flags
            | CLIENT_PROTOCOL_41
            | CLIENT_SECURE_CONNECTION
            | CLIENT_PLUGIN_AUTH
            | CLIENT_CAN_HANDLE_EXPIRED_PASSWORDS
            | if database.is_some() {
                CLIENT_CONNECT_WITH_DB
            } else {
                0
            };
        let mut response = Vec::new();
        response.extend_from_slice(&flags.to_le_bytes());
        response.extend_from_slice(&(16_u32 * 1024 * 1024).to_le_bytes());
        response.push(crate::charset::UTF8MB4_0900_AI_CI_ID as u8);
        response.extend_from_slice(&[0; 23]);
        response.extend_from_slice(user.as_bytes());
        response.push(0);
        response.push(0); // empty password
        if let Some(database) = database {
            response.extend_from_slice(database.as_bytes());
            response.push(0);
        }
        response.extend_from_slice(b"caching_sha2_password\0");
        write_packet(&mut client.stream, 1, &response)
            .await
            .unwrap();
        let ok = client.packet().await;
        assert_eq!(ok.sequence_id, 2);
        assert_eq!(
            ok.payload[0],
            if fail_attrs { 0xff } else { 0 },
            "{:?}",
            ok.payload
        );
        client
    }

    async fn packet(&mut self) -> Packet {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_packet(&mut self.stream),
        )
        .await
        .unwrap()
        .unwrap()
        .expect("connection closed before response")
    }

    async fn command(&mut self, command: u8, data: &[u8]) -> Packet {
        let mut payload = vec![command];
        payload.extend_from_slice(data);
        write_packet(&mut self.stream, 0, &payload).await.unwrap();
        let packet = self.packet().await;
        assert_eq!(packet.sequence_id, 1);
        packet
    }

    async fn scalar(&mut self, sql: &str) -> Vec<u8> {
        assert_eq!(self.command(COM_QUERY, sql.as_bytes()).await.payload, [1]);
        self.packet().await; // column
        assert_eq!(self.packet().await.payload[0], 0xfe); // EOF
        let row = self.packet().await.payload.clone();
        assert_eq!(self.packet().await.payload[0], 0xfe);
        row
    }

    async fn quit(mut self) {
        write_packet(&mut self.stream, 0, &[COM_QUIT])
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), self.server)
            .await
            .unwrap()
            .unwrap();
    }

    async fn rejected(mut self) {
        let packet = self.command(COM_QUERY, b"SELECT 1").await;
        assert_eq!(packet.payload[0], 0xff);
        assert_eq!(
            u16::from_le_bytes(packet.payload[1..3].try_into().unwrap()),
            1184
        );
        assert!(String::from_utf8_lossy(&packet.payload).contains("init_connect command failed"));
        assert!(read_packet(&mut self.stream).await.unwrap().is_none());
        tokio::time::timeout(std::time::Duration::from_secs(5), self.server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn init_connect_mysql80_login_lifecycle() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    for sql in [
        "CREATE USER 'ordinary'@'%' IDENTIFIED BY ''",
        "CREATE USER 'admin'@'%' IDENTIFIED BY ''",
        "CREATE USER 'superuser'@'%' IDENTIFIED BY ''",
        "CREATE USER 'expired'@'%' IDENTIFIED BY '' PASSWORD EXPIRE",
        "CREATE ROLE 'connection_role'",
        "GRANT CONNECTION_ADMIN ON *.* TO 'connection_role'",
        "GRANT 'connection_role' TO 'admin'@'%'",
        "SET DEFAULT ROLE 'connection_role' TO 'admin'@'%'",
        "GRANT SUPER ON *.* TO 'superuser'@'%'",
        "CREATE TABLE test.init_audit (id INT PRIMARY KEY, value INT)",
        "GRANT SELECT, INSERT, UPDATE ON test.* TO 'ordinary'@'%'",
        "SET GLOBAL init_connect='SET @initialized=41; SET @text=''a;b''; SET SESSION sql_select_limit=7; SELECT @initialized; INSERT INTO test.init_audit VALUES (1,1)'",
    ] { execute(&engine, sql); }

    // Client has no CLIENT_MULTI_STATEMENTS/MULTI_RESULTS. Init result packets
    // must never leak, and the selected database/session state must survive.
    let mut ordinary = Client::connect(engine.clone(), "ordinary", Some("test")).await;
    assert_eq!(ordinary.scalar("SELECT @initialized+1").await, b"\x0242");
    assert_eq!(ordinary.scalar("SELECT @text").await, b"\x03a;b");
    assert_eq!(ordinary.scalar("SELECT @@sql_select_limit").await, b"\x017");
    assert_eq!(ordinary.scalar("SELECT DATABASE()").await, b"\x04test");

    execute(&engine, "SET GLOBAL init_connect='SET @initialized=99; UPDATE test.init_audit SET value=value+1 WHERE id=1'");
    assert_eq!(ordinary.scalar("SELECT @initialized").await, b"\x0241");
    let mut next = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(next.scalar("SELECT @initialized").await, b"\x0299");
    next.quit().await;

    // RESET and CHANGE_USER reset state without executing init_connect again.
    assert_eq!(
        ordinary.command(COM_RESET_CONNECTION, &[]).await.payload[0],
        0
    );
    assert_eq!(ordinary.scalar("SELECT @initialized").await, [0xfb]);
    let mut change = b"ordinary\0\0test\0".to_vec();
    change.extend_from_slice(&crate::charset::UTF8MB4_0900_AI_CI_ID.to_le_bytes());
    change.extend_from_slice(b"caching_sha2_password\0");
    assert_eq!(
        ordinary.command(COM_CHANGE_USER, &change).await.payload[0],
        0
    );
    assert_eq!(ordinary.scalar("SELECT @initialized").await, [0xfb]);
    ordinary.quit().await;

    // Invalid SQL is accepted as configuration, but rejects only new ordinary
    // connections; default-role CONNECTION_ADMIN, SUPER and expired passwords skip it.
    execute(
        &engine,
        "ALTER USER 'ordinary'@'%' WITH MAX_USER_CONNECTIONS 1",
    );
    execute(&engine, "SET GLOBAL init_connect='THIS IS INVALID SQL'");
    Client::connect(engine.clone(), "ordinary", None)
        .await
        .rejected()
        .await;
    for user in ["admin", "superuser", "expired"] {
        let mut client = Client::connect(engine.clone(), user, None).await;
        assert_eq!(client.command(COM_PING, &[]).await.payload[0], 0);
        client.quit().await;
    }

    // No privilege escalation; a committed prefix remains, an open transaction
    // rolls back during failed-session cleanup, and the suffix never executes.
    execute(&engine, "SET GLOBAL init_connect='UPDATE test.init_audit SET value=3 WHERE id=1; START TRANSACTION; UPDATE test.init_audit SET value=4 WHERE id=1; SELECT * FROM mysql.user; UPDATE test.init_audit SET value=5 WHERE id=1'");
    Client::connect(engine.clone(), "ordinary", None)
        .await
        .rejected()
        .await;
    let QueryResponse::ResultSet(result) =
        execute(&engine, "SELECT value FROM test.init_audit WHERE id=1")
    else {
        panic!()
    };
    assert_eq!(result.rows, vec![vec![Value::Int(3)]]);

    execute(&engine, "SET GLOBAL init_connect='USE test; SET autocommit=0; UPDATE init_audit SET value=6 WHERE id=1'");
    let mut transaction = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(transaction.scalar("SELECT @@autocommit").await, b"\x010");
    assert_eq!(
        transaction
            .scalar("SELECT value FROM init_audit WHERE id=1")
            .await,
        b"\x016"
    );
    transaction.quit().await;
    let QueryResponse::ResultSet(result) =
        execute(&engine, "SELECT value FROM test.init_audit WHERE id=1")
    else {
        panic!()
    };
    assert_eq!(result.rows, vec![vec![Value::Int(3)]]);

    // SYSTEM_VARIABLES_ADMIN alone does not exempt a user. SQL may modify its
    // own configuration without deadlock; this connection completes its snapshot.
    execute(
        &engine,
        "GRANT SYSTEM_VARIABLES_ADMIN ON *.* TO 'ordinary'@'%'",
    );
    execute(
        &engine,
        "SET GLOBAL init_connect='SET GLOBAL init_connect=''SET @snapshot=2''; SET @snapshot=1'",
    );
    let mut snapshot = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(snapshot.scalar("SELECT @snapshot").await, b"\x011");
    snapshot.quit().await;
    let mut following = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(following.scalar("SELECT @snapshot").await, b"\x012");
    following.quit().await;

    execute(
        &engine,
        "SET GLOBAL init_connect='SELECT CAST(''abc'' AS UNSIGNED)'",
    );
    let mut warning = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(warning.scalar("SELECT @@warning_count").await, b"\x011");
    warning.quit().await;

    // Clearing restores ordinary connections, including after multiple failures.
    execute(&engine, "SET GLOBAL init_connect=DEFAULT");
    let mut recovered = Client::connect(engine.clone(), "ordinary", None).await;
    assert_eq!(recovered.scalar("SELECT @initialized").await, [0xfb]);
    recovered.quit().await;
}

#[test]
fn init_connect_sequential_parser_modes_and_routines() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = StorageQueryEngine::open(dir.path()).unwrap();
    let mut session = SessionContext::default();
    execute_init_connect_sql(&engine, &mut session,
        "SET sql_mode='ANSI_QUOTES'; SET @a=1; SET @a=@a+1; SELECT \"a\" FROM (SELECT 3 AS a) t; SET sql_mode='NO_BACKSLASH_ESCAPES'; SET @s='a\\'; SET @b=4").unwrap();
    assert_eq!(session.user_variable("a"), Some(&Value::Int(2)));
    assert_eq!(
        session.user_variable("s"),
        Some(&Value::String("a\\".into()))
    );
    assert_eq!(session.user_variable("b"), Some(&Value::Int(4)));
    execute_init_connect_sql(&engine, &mut session,
        "CREATE PROCEDURE init_proc() BEGIN SET @a=5; SELECT 1; SET @a=@a+1; END; CALL init_proc(); /*!80000 SET @b=7 */; -- comment\n SET @c='x;y'").unwrap();
    assert_eq!(session.user_variable("a"), Some(&Value::Int(6)));
    assert_eq!(session.user_variable("b"), Some(&Value::Int(7)));
    assert_eq!(
        session.user_variable("c"),
        Some(&Value::String("x;y".into()))
    );
    let err =
        execute_init_connect_sql(&engine, &mut session, "SET @prefix=1; SELECT 'unterminated")
            .unwrap_err();
    assert_eq!(err.code(), 1064);
    assert_eq!(session.user_variable("prefix"), Some(&Value::Int(1)));
    execute_init_connect_sql(&engine, &mut session, " ; /* empty */; -- empty\n").unwrap();
}

#[test]
fn init_connect_drains_streams_and_propagates_deferred_errors() {
    use crate::engine::api::{ResultCursor, StreamingResultSet};
    #[derive(Debug)]
    struct Cursor {
        remaining: usize,
        fail: bool,
        consumed: Arc<AtomicU64>,
    }
    impl ResultCursor for Cursor {
        fn next_row(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
            if self.remaining == 0 {
                return if self.fail {
                    Err(error(
                        crate::error::catalog::ER_QUERY_INTERRUPTED,
                        "deferred failure",
                    ))
                } else {
                    Ok(None)
                };
            }
            self.remaining -= 1;
            self.consumed.fetch_add(1, Ordering::Relaxed);
            Ok(Some(vec![Value::Int(1)]))
        }
    }
    for fail in [false, true] {
        let consumed = Arc::new(AtomicU64::new(0));
        let response = QueryResponse::MultiResult(vec![
            QueryResponse::StreamingResultSet(StreamingResultSet {
                columns: vec![],
                found_rows: None,
                cursor: Box::new(Cursor {
                    remaining: 1000,
                    fail,
                    consumed: consumed.clone(),
                }),
            }),
            QueryResponse::Ok,
        ]);
        let result = discard_init_connect_response(response, &mut SessionContext::default());
        assert_eq!(result.is_err(), fail);
        assert_eq!(consumed.load(Ordering::Relaxed), 1000);
    }
}

#[tokio::test]
async fn failed_init_connect_releases_locks_before_client_command() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    for sql in [
        "CREATE USER 'init_client'@'%' IDENTIFIED BY ''",
        "CREATE TABLE test.init_lock (id INT PRIMARY KEY, v INT)",
        "INSERT INTO test.init_lock VALUES(1,0)",
        "GRANT SELECT, UPDATE ON test.init_lock TO 'init_client'@'%'",
        "SET GLOBAL init_connect='SELECT GET_LOCK(''init_guard'',0); UPDATE test.init_lock SET v=5; BEGIN; UPDATE test.init_lock SET v=1; SELECT missing FROM test.init_lock'",
    ] { execute(&engine,sql); }
    let client = Client::connect(engine.clone(), "init_client", None).await;
    // Wait for the failed initialization to complete without sending a command.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    loop {
        let QueryResponse::ResultSet(result) = execute(
            &engine,
            "SELECT v,IS_FREE_LOCK('init_guard') FROM test.init_lock",
        ) else {
            panic!()
        };
        if result.rows[0][0].to_display_string() == "5"
            && result.rows[0][1].to_display_string() == "1"
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "init_connect still owns its named lock"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    execute(&engine, "UPDATE test.init_lock SET v=v+10");
    client.rejected().await;
    let QueryResponse::ResultSet(result) = execute(&engine, "SELECT v FROM test.init_lock") else {
        panic!()
    };
    assert_eq!(result.rows, vec![vec![Value::Int(15)]]);
}

#[test]
fn unnegotiated_session_tracking_discards_all_variable_payloads() {
    let mut ctx = SessionContext::default();
    let mut packet = Vec::new();
    for _ in 0..64 {
        ctx.note_sysvar_change("time_zone", "+00:00");
        ctx.note_schema_change("test");
        build_ok_packet_into(&mut ctx, CLIENT_PROTOCOL_41, 0, 0, &mut packet);
        assert!(ctx.pending_session_track_sysvars.is_empty());
        assert!(ctx.pending_session_track_schema.is_none());
    }
}

#[tokio::test]
async fn reset_discards_previous_optimizer_trace() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'trace_client'@'%' IDENTIFIED BY ''");
    execute(&engine, "GRANT ALL PRIVILEGES ON *.* TO 'trace_client'@'%'");
    let mut client = Client::connect(engine, "trace_client", None).await;
    for (command, payload) in [
        (COM_RESET_CONNECTION, vec![]),
        (COM_CHANGE_USER, {
            let mut data = b"trace_client\0\0\0".to_vec();
            data.extend_from_slice(&crate::charset::UTF8MB4_0900_AI_CI_ID.to_le_bytes());
            data.extend_from_slice(b"caching_sha2_password\0");
            data
        }),
    ] {
        let enable = b"SET optimizer_trace='enabled=on'";
        assert_eq!(client.command(COM_QUERY, enable).await.payload[0], 0);
        client.scalar("SELECT 456").await;
        let count = "SELECT COUNT(*) FROM information_schema.optimizer_trace";
        assert_eq!(client.scalar(count).await, b"\x011");
        assert_eq!(client.command(command, &payload).await.payload[0], 0);
        assert_eq!(client.command(COM_QUERY, enable).await.payload[0], 0);
        assert_eq!(client.scalar(count).await, b"\x010");
    }
    client.quit().await;
}

#[tokio::test]
async fn failed_attribute_charge_returns_the_login_slot() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(
        &engine,
        "CREATE USER 'limited'@'%' IDENTIFIED BY '' WITH MAX_USER_CONNECTIONS 1",
    );
    let failed = Client::login(engine.clone(), "limited", None, 0, true).await;
    failed.server.await.unwrap();
    Client::connect(engine, "limited", None).await.quit().await;
}

#[tokio::test]
async fn process_database_follows_committed_session_state() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'viewer'@'%' IDENTIFIED BY ''");
    execute(&engine, "GRANT ALL PRIVILEGES ON *.* TO 'viewer'@'%'");
    execute(&engine, "CREATE DATABASE stage");
    let mut c = Client::connect(engine.clone(), "viewer", Some("test")).await;
    for (sql, header, expected) in [
        ("/* test */ USE stage", 0, Some("stage")),
        ("USE absent", 255, Some("stage")),
        ("DROP DATABASE stage", 0, None),
    ] {
        assert_eq!(
            c.command(COM_QUERY, sql.as_bytes()).await.payload[0],
            header
        );
        assert_eq!(c.command(COM_PING, &[]).await.payload[0], 0);
        let row = engine
            .registry()
            .snapshot()
            .into_iter()
            .find(|p| p.id == 10)
            .unwrap();
        assert_eq!(row.database.as_deref(), expected);
    }
    c.quit().await;
}

#[tokio::test]
async fn first_command_byte_ends_idle_timeout() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'slow'@'%' IDENTIFIED BY ''");
    let mut c = Client::connect(engine, "slow", None).await;
    assert_eq!(
        c.command(COM_QUERY, b"SET SESSION wait_timeout=1, net_read_timeout=4")
            .await
            .payload[0],
        0
    );
    c.stream.write_all(&[1]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1250)).await;
    c.stream.write_all(&[0, 0, 0, COM_PING]).await.unwrap();
    assert_eq!(c.packet().await.payload[0], 0);
    c.quit().await;
}

#[tokio::test]
async fn session_track_transaction_wire_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'tracker'@'%' IDENTIFIED BY ''");
    execute(&engine, "GRANT ALL PRIVILEGES ON *.* TO 'tracker'@'%'");
    execute(&engine, "CREATE TABLE test.tracked(id INT PRIMARY KEY)");
    let mut c = Client::login(
        engine,
        "tracker",
        Some("test"),
        CLIENT_SESSION_TRACK
            | CLIENT_DEPRECATE_EOF
            | CLIENT_MULTI_STATEMENTS
            | CLIENT_MULTI_RESULTS,
        false,
    )
    .await;
    let set = c
        .command(
            COM_QUERY,
            b"SET session_track_transaction_info='CHARACTERISTICS'",
        )
        .await;
    assert!(set.payload.ends_with(b"\x04\x01\x00"), "{:?}", set.payload);
    let begin = c.command(COM_QUERY, b"START TRANSACTION READ ONLY").await;
    assert!(begin.payload.windows(8).any(|w| w == b"T_______"));
    assert!(begin.payload.ends_with(b"START TRANSACTION READ ONLY;"));
    assert_eq!(c.command(COM_QUERY, b"SELECT 1").await.payload[0], 1);
    c.packet().await;
    c.packet().await;
    assert!(c.packet().await.payload.ends_with(b"T_____S_"));
    assert_eq!(
        c.command(COM_QUERY, b"SELECT * FROM tracked").await.payload[0],
        1
    );
    c.packet().await;
    let eof = c.packet().await;
    assert_eq!(eof.payload[0], 0xfe);
    assert!(eof.payload.ends_with(b"T_R___S_"), "{:?}", eof.payload);
    let end = c
        .command(
            COM_QUERY,
            b"ROLLBACK; BEGIN; INSERT INTO tracked VALUES(1); COMMIT",
        )
        .await;
    assert!(end.payload.ends_with(b"________\x04\x01\x00"));
    assert!(c.packet().await.payload.ends_with(b"START TRANSACTION;"));
    let write = c.packet().await;
    assert!(write.payload.ends_with(b"T___W___"), "{:?}", write.payload);
    assert!(c.packet().await.payload.ends_with(b"________\x04\x01\x00"));
    let isolation = c
        .command(COM_QUERY, b"SET TRANSACTION ISOLATION LEVEL SERIALIZABLE")
        .await;
    assert!(isolation
        .payload
        .ends_with(b"SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;"));
    let start = c.command(COM_QUERY, b"START TRANSACTION READ ONLY").await;
    assert!(start
        .payload
        .ends_with(b"SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; START TRANSACTION READ ONLY;"));
    assert_eq!(
        c.command(COM_QUERY, b"SELECT * FROM tracked").await.payload[0],
        1
    );
    c.packet().await;
    c.packet().await;
    assert!(c.packet().await.payload.ends_with(b"T_R___S_"));
    c.quit().await;
}

#[tokio::test]
async fn session_track_gtids_reports_only_this_connections_publications() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'tracker'@'%' IDENTIFIED BY ''");
    execute(&engine, "GRANT ALL PRIVILEGES ON *.* TO 'tracker'@'%'");
    let binlog_dir = dir.path().join("binlog");
    std::fs::create_dir_all(&binlog_dir).unwrap();
    crate::binlog::init_global(
        binlog_dir,
        crate::binlog::BinlogConfig {
            enabled: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut c = Client::login(
        engine.clone(),
        "tracker",
        Some("test"),
        CLIENT_SESSION_TRACK,
        false,
    )
    .await;
    let changed = |p: &Packet| {
        assert_eq!(p.payload[0], 0, "{:?}", p.payload);
        u16::from_le_bytes([p.payload[3], p.payload[4]]) & SERVER_SESSION_STATE_CHANGED != 0
    };
    assert!(!changed(
        &c.command(COM_QUERY, b"SET session_track_gtids='OWN_GTID'")
            .await
    ));
    let ddl = c
        .command(COM_QUERY, b"CREATE TABLE t (id INT PRIMARY KEY)")
        .await;
    assert!(changed(&ddl), "{:?}", ddl.payload);
    assert_eq!(ddl.payload[9], 3);
    assert_eq!(ddl.payload[11], 0);
    let uuid = String::from_utf8(ddl.payload[13..].to_vec()).unwrap();
    let (sid, n) = uuid.split_once(':').unwrap();
    let next = n.parse::<u64>().unwrap() + 2;
    execute(&engine, "INSERT INTO test.t VALUES(5)");
    for sql in [
        "BEGIN",
        "INSERT INTO t VALUES(1)",
        "ROLLBACK",
        "BEGIN",
        "INSERT INTO t VALUES(2)",
    ] {
        assert!(
            !changed(&c.command(COM_QUERY, sql.as_bytes()).await),
            "{sql}"
        );
    }
    let commit = c.command(COM_QUERY, b"COMMIT").await;
    assert!(changed(&commit), "{:?}", commit.payload);
    assert_eq!(&commit.payload[13..], format!("{sid}:{next}").as_bytes());
    assert_eq!(
        c.command(COM_QUERY, b"INSERT INTO t VALUES(2)")
            .await
            .payload[0],
        0xff
    );
    assert!(!changed(&c.command(COM_QUERY, b"SET @v=1").await));
    assert!(!changed(
        &c.command(COM_QUERY, b"SET session_track_gtids='ALL_GTIDS'")
            .await
    ));
    let insert = c.command(COM_QUERY, b"INSERT INTO t VALUES(3)").await;
    assert!(changed(&insert));
    assert_eq!(
        &insert.payload[13..],
        crate::binlog::protocol_gtid_snapshot().0.as_bytes()
    );
    c.quit().await;
}

#[tokio::test]
async fn init_connect_observes_disconnect_and_kill_while_running() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'init_wait'@'%' IDENTIFIED BY ''");
    execute(
        &engine,
        "SET GLOBAL init_connect='SELECT GET_LOCK(''init_wait_lock'',0); SELECT SLEEP(30)'",
    );
    for kill in [false, true] {
        let Client { stream, mut server } =
            Client::connect(engine.clone(), "init_wait", None).await;
        let locked = || {
            let QueryResponse::ResultSet(result) =
                execute(&engine, "SELECT IS_FREE_LOCK('init_wait_lock')")
                    .materialize()
                    .unwrap()
            else {
                panic!()
            };
            result.rows[0][0].to_display_string() == "0"
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !locked() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(engine
            .registry()
            .snapshot()
            .iter()
            .any(|p| p.id == 10 && p.command == "Init Connect"));
        if kill {
            engine.registry().kill_connection(10).unwrap();
        } else {
            let socket = tokio::net::TcpSocket::from_std_stream(stream.into_std().unwrap());
            socket.set_zero_linger().unwrap();
            drop(socket);
        }
        if tokio::time::timeout(Duration::from_secs(4), &mut server)
            .await
            .map(|r| r.unwrap())
            .is_err()
        {
            let _ = engine.registry().kill_connection(10);
            let _ = server.await;
            panic!("init_connect did not stop after kill={kill}");
        }
        assert!(!locked());
        assert!(!engine.registry().contains_connection(10));
    }
}

#[tokio::test]
async fn incremental_prepared_snapshots_preserve_named_statements() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Arc::new(StorageQueryEngine::open(dir.path()).unwrap());
    execute(&engine, "CREATE USER 'ps'@'%' IDENTIFIED BY ''");
    let mut c = Client::connect(engine.clone(), "ps", None).await;
    assert_eq!(
        c.command(COM_QUERY, b"PREPARE named_sql FROM 'SELECT 3'")
            .await
            .payload[0],
        0
    );
    let mut ids = Vec::new();
    for _ in 0..3 {
        let p = c.command(COM_STMT_PREPARE, b"SELECT 1").await;
        assert_eq!(p.payload[0], 0);
        ids.push(u32::from_le_bytes(p.payload[1..5].try_into().unwrap()));
        c.packet().await;
        c.packet().await;
    }
    let mut close = vec![COM_STMT_CLOSE];
    close.extend_from_slice(&ids[1].to_le_bytes());
    write_packet(&mut c.stream, 0, &close).await.unwrap();
    c.command(COM_PING, &[]).await;
    let snapshots = || {
        engine
            .registry()
            .snapshot()
            .into_iter()
            .find(|p| p.id == 10)
            .unwrap()
            .prepared_statements
    };
    let rows = snapshots();
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .any(|s| s.statement_name.as_deref() == Some("named_sql")));
    for (index, id) in ids.into_iter().enumerate() {
        assert_eq!(
            rows.iter().any(|s| s.statement_id == u64::from(id)),
            index != 1
        );
    }
    assert_eq!(c.command(COM_RESET_CONNECTION, &[]).await.payload[0], 0);
    assert!(snapshots().is_empty());
    c.quit().await;
}
