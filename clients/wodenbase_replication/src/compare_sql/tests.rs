use super::*;
use input::Event;
use mysql::consts::{CapabilityFlags as Flags, StatusFlags};
use mysql_common::{packets::HandshakePacket, proto::MySerialize};
use std::{
    io::Read,
    net::{TcpListener, TcpStream},
    thread,
};

fn task(source: Source) -> Task {
    Task::new(
        "db".into(),
        Args {
            from: Some(source),
            slow_log_file: (source == Source::SlowFile).then(|| "test.log".into()),
            ..Default::default()
        },
        Tuning::default(),
        None,
    )
    .unwrap()
}

#[test]
fn frame_quotes_and_comments() {
    let sql="\u{feff}SELECT ';', 'a'';b', '\\';' FROM `a;b`; # ;\r\nSELECT 1 FROM t /* ; */;-- ;\nSELECT \"x;y\" FROM z";
    let mut tables = vec![];
    policy::split(sql.trim_start_matches('\u{feff}'), |_, s| {
        let info = policy::check(s.trim(), "db").unwrap();
        tables.extend(info.tables);
        Ok(())
    })
    .unwrap();
    assert_eq!(tables, ["a;b", "t", "z"]);
    for s in ["SELECT id FROM a /*", "SELECT 'broken", "SELECT a FROM `x"] {
        assert!(policy::split(s, |_, _| Ok(())).is_err());
    }
    assert_eq!(
        policy::one("SELECT id FROM a; SELECT id FROM b"),
        Err("MULTI_STATEMENT")
    );
}

#[test]
fn rank_and_export() {
    let mut t = task(Source::SlowFile);
    t.limits.top = 1;
    t.limits.samples_per_template = 2;
    let events = [
        ("SELECT a FROM t WHERE i=1", 40),
        ("SELECT a FROM t WHERE i=2", 80),
        ("SELECT a FROM t WHERE i=1", 45),
        ("SELECT a FROM t WHERE i=3", 50),
        ("SELECT b FROM t", 100),
        ("SHOW TABLES", 1000),
    ];
    let mut order = vec![];
    for reversed in [false, true] {
        let mut input = Inventory::default();
        for i in 0..events.len() {
            let (text, cost) = events[if reversed { events.len() - 1 - i } else { i }];
            input
                .add(
                    &t,
                    Event {
                        text,
                        location: Value::Null,
                        count: 1,
                        total: Some(cost),
                        max: Some(cost),
                        reject: None,
                    },
                )
                .unwrap();
        }
        let selected = input.select(&t).unwrap();
        assert_eq!(input.eligible, 5);
        assert_eq!(input.templates, 2);
        assert_eq!(selected[0].group_count, 4);
        assert_eq!(selected[0].group_ps, Some(215));
        assert_eq!(selected[0].count, 2);
        assert_eq!(selected[0].sql, events[0].0);
        assert_eq!(selected[1].sql, events[1].0);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("selection.sql");
        export(&file, &selected).unwrap();
        assert!(export(&file, &selected).is_err());
        order.push(std::fs::read(file).unwrap());
    }
    assert_eq!(order[0], order[1]);
    assert_eq!(input::ps("0.016293").unwrap(), 16_293_000_000);
}
#[test]
fn coverage_and_exit_codes() {
    let mut t = task(Source::SlowTable);
    t.args.execute = true;
    let mut inv = Inventory::default();
    for (i, count) in [90, 10, 20].into_iter().enumerate() {
        inv.add(
            &t,
            Event {
                text: &format!("SELECT id FROM orders WHERE id={i}"),
                location: Value::Null,
                count,
                total: Some(count as u128),
                max: Some(1),
                reject: None,
            },
        )
        .unwrap();
    }
    let mut samples = inv.select(&t).unwrap();
    samples.sort_by_key(|s| std::cmp::Reverse(s.count));
    samples.remove(1);
    let mut r = [
        json!({"id":"a","verdict":"regression","paired_ratio":1.5,"paired_delta_ms":4.0}),
        json!({"id":"b","verdict":"improvement","paired_ratio":0.5,"paired_delta_ms":-2.0}),
    ];
    let (a, code) = summary(&t, &inv, &samples, &mut r, true);
    assert_eq!(code, 2);
    assert_eq!(a["coverage"], 100.0 / 120.0);
    assert_eq!(a["net_ms"], 340.0);
    assert_eq!(a["regression_ranking"]["impact"], json!(["a"]));
    assert_eq!(summary(&t, &inv, &samples, &mut r, false).1, 1);
    r[0]["verdict"] = json!("within_threshold");
    assert_eq!(summary(&t, &inv, &samples, &mut r, true).1, 0);
    t.limits.min_coverage = 0.9;
    assert_eq!(summary(&t, &inv, &samples, &mut r, true).1, 2);
}

fn send(stream: &mut TcpStream, seq: u8, bytes: &[u8]) {
    let mut header = (bytes.len() as u32).to_le_bytes();
    header[3] = seq;
    stream.write_all(&header).unwrap();
    stream.write_all(bytes).unwrap();
}
fn recv(stream: &mut TcpStream) -> Vec<u8> {
    let mut header = [0; 4];
    stream.read_exact(&mut header).unwrap();
    header[3] = 0;
    let mut response = vec![0; u32::from_le_bytes(header) as usize];
    stream.read_exact(&mut response).unwrap();
    response
}

#[test]
fn restricted_wire_contract() {
    let forbidden = Flags::CLIENT_LOCAL_FILES
        | Flags::CLIENT_MULTI_STATEMENTS
        | Flags::CLIENT_MULTI_RESULTS
        | Flags::CLIENT_PS_MULTI_RESULTS;
    for response in [
        vec![0xfb, b'x'],
        vec![0xfc, 1, 4],
        vec![0, 0, 0, 10, 0, 0, 0],
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut greeting = vec![];
            HandshakePacket::new(
                10,
                b"8.0.46".as_slice(),
                1,
                [1; 8],
                Some(vec![2; 13]),
                Flags::CLIENT_PROTOCOL_41
                    | Flags::CLIENT_SECURE_CONNECTION
                    | Flags::CLIENT_PLUGIN_AUTH
                    | forbidden,
                45,
                StatusFlags::SERVER_STATUS_AUTOCOMMIT,
                Some(b"mysql_native_password".as_slice()),
            )
            .serialize(&mut greeting);
            send(&mut stream, 0, &greeting);
            let handshake = recv(&mut stream);
            let flags = u32::from_le_bytes(handshake[..4].try_into().unwrap());
            assert_eq!(flags & forbidden.bits(), 0);
            send(&mut stream, 2, &[0, 0, 0, 2, 0, 0, 0]);
            assert_eq!(recv(&mut stream), b"\x03SELECT id FROM t");
            send(&mut stream, 1, &response);
        });
        let opts = mysql::OptsBuilder::new()
            .ip_or_hostname(Some("127.0.0.1"))
            .tcp_port(port)
            .prefer_socket(false)
            .max_allowed_packet(Some(4096))
            .restricted_queries(true);
        let mut c = Conn::new(opts).unwrap();
        assert!(matches!(
            c.query_drop("SELECT id FROM t"),
            Err(mysql::Error::DriverError(
                mysql::DriverError::UnexpectedPacket
            ))
        ));
        worker.join().unwrap();
    }
}

#[test]
fn fractional_time() {
    assert_eq!(online::time_ps("00:00:00.016293").unwrap(), 16_293_000_000);
    assert_eq!(
        online::time_ps("25:01:02.000001").unwrap(),
        90_062_000_001_000_000
    );
    for invalid in [
        "-01:00:00",
        "00:00:60",
        "00:00:00:20",
        "839:00:00",
        "12:60:00",
    ] {
        assert!(online::time_ps(invalid).is_err());
    }
}

#[test]
fn unknown_log_schema_must_not_inherit_another_records_binding() {
    let task = task(Source::SlowFile);
    let mut inv = Inventory::default();
    for (text, reject) in [
        ("select * from t", None),
        ("select * from t", Some("UNKNOWN_SCHEMA")),
        ("select * from db.t", Some("UNKNOWN_SCHEMA")),
        ("select * from db.t join u on 1=1", Some("UNKNOWN_SCHEMA")),
    ] {
        inv.add(
            &task,
            Event {
                text,
                reject,
                total: Some(5),
                max: Some(5),
                count: 1,
                location: Value::Null,
            },
        )
        .unwrap();
    }
    assert_eq!(inv.eligible, 2);
    assert_eq!(inv.skipped["UNKNOWN_SCHEMA"], 2);
}
