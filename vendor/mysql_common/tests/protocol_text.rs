//! Public API coverage without the upstream decimal C++ test harness.
use mysql_common::{
    constants::{CapabilityFlags, StatusFlags},
    crypto::der::{PubKeyFileType, pem_to_der},
    packets::HandshakePacket,
    value::{Value, convert::FromValue},
};
use std::time::Duration;

#[test]
fn version_prefix_and_mariadb_suffix() {
    for (text, mysql, maria) in [
        ("8.0.46-wodenbase", Some((8, 0, 46)), None),
        (
            "5.5.5-10.11.12-MariaDB-log",
            Some((5, 5, 5)),
            Some((10, 11, 12)),
        ),
        ("5x5界5-10.2.3-MariaDB", None, Some((10, 2, 3))),
        ("5\n5.5-10.2.3-MariaDB", None, None),
        ("5.5.5-MariaDB", Some((5, 5, 5)), Some((5, 5, 5))),
        ("11.04.003-MariaDB", Some((11, 4, 3)), Some((11, 4, 3))),
        ("99.99.9999-MariaDB", Some((99, 99, 999)), None),
        ("100.0.0", None, None),
        ("1.123.4", None, None),
        ("8..1", None, None),
        ("8.0.", None, None),
        ("v1.2.3", None, None),
    ] {
        let packet = HandshakePacket::new(
            10,
            text.as_bytes(),
            1,
            [0; 8],
            None::<Vec<u8>>,
            CapabilityFlags::empty(),
            0,
            StatusFlags::empty(),
            None::<Vec<u8>>,
        );
        assert_eq!(packet.server_version_parsed(), mysql, "{text}");
        assert_eq!(packet.maria_db_server_version_parsed(), maria, "{text}");
    }
}

#[test]
fn pem_wrappers_preserve_priority_and_whitespace() {
    let generic = "-----BEGIN PUBLIC KEY-----\r\n AQI=\t-----END PUBLIC KEY-----";
    let rsa = "-----BEGIN RSA PUBLIC KEY-----AwQ=-----END RSA PUBLIC KEY-----";
    assert_eq!(pem_to_der(generic), (vec![1, 2], PubKeyFileType::Pkcs8));
    let both = format!("prefix{generic}\n{rsa}suffix");
    assert_eq!(pem_to_der(both), (vec![3, 4], PubKeyFileType::Pkcs1));
    let broken = format!("-----BEGIN RSA PUBLIC KEY-----AA--{generic}");
    assert_eq!(pem_to_der(broken), (vec![1, 2], PubKeyFileType::Pkcs8));
}

#[test]
fn time_widths_ranges_and_fractional_precision() {
    let parse = |s: &str| Duration::from_value_opt(Value::from(s)).ok();
    assert_eq!(parse("00:00:00.1"), Some(Duration::from_millis(100)));
    assert_eq!(
        parse("899:59:59.000001"),
        Some(Duration::new(900 * 3600 - 1, 1000))
    );
    assert_eq!(parse("09:08:07"), Some(Duration::from_secs(32887)));
    for bad in [
        "",
        "-",
        "1:00:00",
        "+1:00:00",
        "900:00:00",
        "10:60:00",
        "10:00:60",
        "10:01:01.",
        "10:01:01.1234567",
        "10:01:01.1x",
        "10-00-00",
        "10:01:01\n",
    ] {
        assert_eq!(parse(bad), None, "{bad}");
    }
}

#[cfg(feature = "chrono")]
#[test]
fn datetime_accepts_only_exact_delimiters_and_widths() {
    use mysql_common::chrono::NaiveDateTime;
    let parse = |s: &str| NaiveDateTime::from_value_opt(Value::from(s)).ok();
    assert_eq!(parse("2024-02-29"), parse("2024-02-29 00:00:00"));
    assert!(parse("2024-02-29").is_some());
    assert_eq!(
        parse("2024-02-29 01:02:03.0012")
            .unwrap()
            .and_utc()
            .timestamp_subsec_micros(),
        1200
    );
    for bad in [
        "2024/02/29",
        "2024-02-29T01:02:03",
        "2024-02-29 00:00:00.",
        "2024-02-29 00:00:00.1234567",
        "2024-02-29 0:00:00",
    ] {
        assert_eq!(parse(bad), None, "{bad}");
    }
}
