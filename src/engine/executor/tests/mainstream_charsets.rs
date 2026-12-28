use super::*;

fn test_dir() -> tempfile::TempDir {
    let root = std::path::Path::new("/tmp/mydb/charset-audit/sql-regressions");
    std::fs::create_dir_all(root).unwrap();
    tempfile::Builder::new()
        .prefix("case-")
        .tempdir_in(root)
        .unwrap()
}

fn rows(engine: &StorageQueryEngine, session: &mut SessionContext, sql: &str) -> Vec<Vec<Value>> {
    let QueryResponse::ResultSet(result) = engine.execute_with_session(session, sql).unwrap()
    else {
        panic!("{sql}")
    };
    result.rows
}

#[test]
fn mainstream_chinese_defaults_functions_and_access_paths() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for charset in ["gbk", "gb18030"] {
        engine
            .execute_with_session(&mut session, &format!("SET NAMES {charset}"))
            .unwrap();
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT @@character_set_connection,@@collation_connection"
            ),
            vec![vec![
                Value::String(charset.into()),
                Value::String(format!("{charset}_chinese_ci"))
            ]]
        );
        engine.execute_with_session(&mut session, &format!("CREATE TABLE t_{charset}(id INT PRIMARY KEY,s VARCHAR(40), KEY ix(s)) DEFAULT CHARSET={charset}")).unwrap();
        engine.execute_with_session(&mut session, &format!("INSERT INTO t_{charset} VALUES(1,'中'),(2,'啊'),(3,'a'),(4,'A '),(5,'é'),(6,NULL),(7,'中文')")).unwrap();
        for predicate in [
            "s='A'",
            "s>'é'",
            "s BETWEEN '啊' AND '中'",
            "s LIKE '中%'",
            "s LIKE 'a%'",
            "s IN ('中','A',NULL)",
            "s IS NULL",
        ] {
            let normal = rows(
                &engine,
                &mut session,
                &format!("SELECT id FROM t_{charset} WHERE {predicate} ORDER BY id"),
            );
            let scan = rows(
                &engine,
                &mut session,
                &format!(
                    "SELECT id FROM t_{charset} IGNORE INDEX(ix) WHERE {predicate} ORDER BY id"
                ),
            );
            assert_eq!(normal, scan, "{charset}: {predicate}");
        }
        assert_eq!(
            rows(
                &engine,
                &mut session,
                &format!("SELECT id FROM t_{charset} WHERE s LIKE '中%' ORDER BY id")
            ),
            vec![vec![Value::Int(1)], vec![Value::Int(7)]]
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                &format!("SELECT LENGTH(s),CHAR_LENGTH(s),HEX(s) FROM t_{charset} WHERE id=7")
            ),
            vec![vec![
                Value::Int(4),
                Value::Int(2),
                Value::String("D6D0CEC4".into())
            ]]
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                &format!("SELECT COUNT(DISTINCT s) FROM t_{charset}")
            ),
            vec![vec![Value::Int(5)]]
        );
        engine
            .execute_with_session(
                &mut session,
                &format!("CREATE UNIQUE INDEX uq ON t_{charset}(s)"),
            )
            .unwrap_err();
    }
    engine
        .execute_with_session(&mut session, "SET NAMES utf8mb4")
        .unwrap();
    assert_eq!(rows(&engine, &mut session, "SELECT HEX(CONVERT('😀' USING gb18030)), HEX(CONVERT('€' USING gbk)), HEX(CONVERT(_gb18030 0xA3A0 USING utf8mb4))"),vec![vec![Value::String("9439FC36".into()),Value::String("3F".into()),Value::String("EE97A5".into())]]);
}

#[test]
fn mainstream_case_mapping_is_bound_in_constants_rows_and_batches() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine.execute_with_session(&mut session,"CREATE TABLE cases(id INT PRIMARY KEY,l VARCHAR(20) CHARACTER SET latin1,g VARCHAR(20) CHARACTER SET gbk,u VARCHAR(20) CHARACTER SET gb18030)").unwrap();
    engine
        .execute_with_session(
            &mut session,
            "INSERT INTO cases VALUES(1,'µÿé','é','é'),(2,NULL,NULL,NULL)",
        )
        .unwrap();
    let expected = vec![
        vec![
            Value::String("B5FFC9".into()),
            Value::String("A8A6".into()),
            Value::String("81308737".into()),
        ],
        vec![Value::Null, Value::Null, Value::Null],
    ];
    for _ in 0..2 {
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT HEX(UPPER(l)),HEX(UPPER(g)),HEX(UPPER(u)) FROM cases ORDER BY id"
            ),
            expected
        );
        assert_eq!(rows(&engine, &mut session,"SELECT HEX(UPPER(_latin1 0xB5FFE9)),HEX(UPPER(CONVERT('é' USING gbk))),HEX(UPPER(CONVERT('é' USING gb18030)))"),vec![expected[0].clone()]);
    }
    engine
        .execute_with_session(
            &mut session,
            "INSERT INTO cases SELECT id+2,l,g,u FROM cases",
        )
        .unwrap();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT SUM(LENGTH(UPPER(l))),SUM(LENGTH(UPPER(g))),SUM(LENGTH(UPPER(u))) FROM cases"
        ),
        vec![vec![
            Value::DecimalCompact(6, 0),
            Value::DecimalCompact(4, 0),
            Value::DecimalCompact(8, 0)
        ]]
    );
}

#[test]
fn mainstream_latin1_binary_index_order_and_transaction_recovery() {
    let dir = test_dir();
    {
        let engine = StorageQueryEngine::open(dir.path()).unwrap();
        let mut session = SessionContext::default();
        engine.execute_with_session(&mut session,"CREATE TABLE ordered(id INT PRIMARY KEY,s VARCHAR(30) CHARACTER SET latin1 COLLATE latin1_bin, KEY ix(s))").unwrap();
        engine
            .execute_with_session(
                &mut session,
                "INSERT INTO ordered VALUES(1,'€'),(2,'À'),(3,'ÿ')",
            )
            .unwrap();
        assert_eq!(
            rows(&engine, &mut session, "SELECT id FROM ordered ORDER BY s"),
            vec![
                vec![Value::Int(1)],
                vec![Value::Int(2)],
                vec![Value::Int(3)]
            ]
        );
        engine.execute_with_session(&mut session, "BEGIN").unwrap();
        engine
            .execute_with_session(&mut session, "UPDATE ordered SET s='A' WHERE id=2")
            .unwrap();
        engine
            .execute_with_session(&mut session, "ROLLBACK")
            .unwrap();
    }
    let engine = StorageQueryEngine::open(dir.path()).unwrap();
    let mut session = SessionContext::default();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT id FROM ordered WHERE s>='€' ORDER BY s"
        ),
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ]
    );
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT id FROM ordered IGNORE INDEX(ix) WHERE s>='€' ORDER BY s"
        ),
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ]
    );
}

#[test]
fn mainstream_load_validates_source_repertoire_on_fast_and_general_paths() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine
        .execute_with_session(
            &mut session,
            &format!("SET GLOBAL secure_file_priv='{}'", dir.path().display()),
        )
        .unwrap();
    engine
        .execute_with_session(
            &mut session,
            "CREATE TABLE source_chars(s VARCHAR(40) CHARACTER SET utf8mb4)",
        )
        .unwrap();
    for (charset, invalid, code) in [("ascii", "中", 1366), ("utf8mb3", "😀", 1300)] {
        let path = dir.path().join(format!("{charset}.txt"));
        std::fs::write(&path, format!("{invalid}\n")).unwrap();
        for suffix in ["", " (@v) SET s=@v"] {
            let sql = format!(
                "LOAD DATA INFILE '{}' INTO TABLE source_chars CHARACTER SET {charset}{suffix}",
                path.display()
            );
            let err = engine.execute_with_session(&mut session, &sql).unwrap_err();
            assert_eq!(err.code(), code, "{sql}: {err}");
            assert_eq!(
                rows(&engine, &mut session, "SELECT COUNT(*) FROM source_chars"),
                vec![vec![Value::Int(0)]]
            );
        }
        std::fs::write(&path, "ascii text\n".repeat(2048)).unwrap();
        engine
            .execute_with_session(
                &mut session,
                &format!(
                    "LOAD DATA INFILE '{}' INTO TABLE source_chars CHARACTER SET {charset}",
                    path.display()
                ),
            )
            .unwrap();
        assert_eq!(
            rows(&engine, &mut session, "SELECT COUNT(*) FROM source_chars"),
            vec![vec![Value::Int(2048)]]
        );
        engine
            .execute_with_session(&mut session, "DELETE FROM source_chars")
            .unwrap();
    }
    let path = dir.path().join("gb18030.txt");
    std::fs::write(&path, [0xa3, 0xa0, b'\n']).unwrap();
    engine
        .execute_with_session(
            &mut session,
            &format!(
                "LOAD DATA INFILE '{}' INTO TABLE source_chars CHARACTER SET gb18030",
                path.display()
            ),
        )
        .unwrap();
    assert_eq!(
        rows(&engine, &mut session, "SELECT HEX(s) FROM source_chars"),
        vec![vec![Value::String("EE97A5".into())]]
    );
}

#[test]
fn mainstream_prepared_raw_parameters_keep_connection_metadata() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    let sql = "SELECT HEX(?),CHARSET(?),COLLATION(?)";
    let parsed = engine.prepare_cached(&mut session, sql, 3).unwrap();
    let mut memo = crate::engine::api::PreparedSelectMemoState::default();
    for charset in ["utf8mb4", "latin1", "gbk", "gb18030"] {
        engine
            .execute_with_session(&mut session, &format!("SET NAMES {charset}"))
            .unwrap();
        for raw in [vec![0xff], vec![0xff, 0], vec![b'a']] {
            for _ in 0..2 {
                let params = vec![Value::Bytes(raw.clone()); 3];
                let result = engine
                    .execute_prepared_select(&mut session, &mut memo, &parsed, sql, &params)
                    .unwrap_or_else(|| {
                        crate::engine::params::with_params(params, || {
                            engine.execute_prepared_statement(&mut session, sql, (*parsed).clone())
                        })
                        .unwrap()
                    })
                    .and_then(QueryResponse::materialize)
                    .unwrap();
                let QueryResponse::ResultSet(result) = result else {
                    panic!()
                };
                assert_eq!(
                    result.rows,
                    vec![vec![
                        Value::String(crate::engine::expr::hex_upper_encode(&raw)),
                        Value::String(charset.into()),
                        Value::String(
                            crate::charset::default_collation_for_charset(charset)
                                .unwrap()
                                .into()
                        )
                    ]]
                );
            }
        }
    }
}

#[test]
fn mainstream_introducer_replacement_does_not_accept_malformed_codes() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT _gb18030 0x8431A530 AS v,_gb18030 0xE3329A36 AS w,HEX(_gb18030 0x8431A530)"
        ),
        vec![vec![
            Value::String("?".into()),
            Value::String("?".into()),
            Value::String("8431A530".into())
        ]]
    );
    for sql in [
        "SELECT _gbk 0x80",
        "SELECT _gb18030 0x80",
        "SELECT _gb18030 0x813081",
    ] {
        assert_eq!(
            engine
                .execute_with_session(&mut session, sql)
                .unwrap_err()
                .code(),
            1300,
            "{sql}"
        );
    }
}

#[test]
fn mainstream_legacy_comparisons_reject_unrepresentable_unicode_operands() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine.execute_with_session(&mut session,"CREATE TABLE repertoire(l VARCHAR(40) CHARACTER SET latin1 COLLATE latin1_bin,KEY ix(l))").unwrap();
    for populated in [false, true] {
        if populated {
            engine
                .execute_with_session(&mut session, "INSERT INTO repertoire VALUES('a'),('é')")
                .unwrap();
        }
        for predicate in [
            "l LIKE 'a%'",
            "l='a'",
            "l IN ('a','é')",
            "l BETWEEN 'a' AND 'é'",
        ] {
            rows(
                &engine,
                &mut session,
                &format!("SELECT l FROM repertoire WHERE {predicate}"),
            );
        }
        for (predicate, code) in [
            ("l LIKE '中%'", 1267),
            ("l='中'", 1267),
            ("l IN ('中')", 1267),
            ("l IN ('a','中')", 1270),
            ("l IN (NULL,'中')", 1270),
            ("l IN ('a',NULL,'中')", 1271),
            ("l BETWEEN 'a' AND '中'", 1270),
            ("l BETWEEN NULL AND '中'", 1270),
        ] {
            for hint in ["", " IGNORE INDEX(ix)"] {
                let sql = format!("SELECT l FROM repertoire{hint} WHERE {predicate}");
                assert_eq!(
                    engine
                        .execute_with_session(&mut session, &sql)
                        .unwrap_err()
                        .code(),
                    code,
                    "{sql}"
                );
            }
        }
        let sql = "SELECT l FROM repertoire WHERE l LIKE ?";
        let parsed = engine.prepare_cached(&mut session, sql, 1).unwrap();
        let mut memo = crate::engine::api::PreparedSelectMemoState::default();
        for pattern in ["a%", "中%", "é%", "中%"] {
            let params = vec![Value::String(pattern.into())];
            let response = engine
                .execute_prepared_select(&mut session, &mut memo, &parsed, sql, &params)
                .unwrap_or_else(|| {
                    crate::engine::params::with_params(params, || {
                        engine.execute_prepared_statement(&mut session, sql, (*parsed).clone())
                    })
                    .unwrap()
                })
                .and_then(QueryResponse::materialize);
            if pattern == "中%" {
                assert_eq!(response.unwrap_err().code(), 3988);
            } else {
                assert!(response.is_ok(), "{pattern}: {response:?}");
            }
        }
    }
}

#[test]
fn mainstream_prepared_blob_case_maps_preserve_binary_columns_and_invalid_octets() {
    use crate::engine::api::PreparedSelectMemoState;
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    engine
        .execute_with_session(
            &mut session,
            "CREATE TABLE blob_cases(id INT PRIMARY KEY,b BLOB)",
        )
        .unwrap();
    engine
        .execute_with_session(
            &mut session,
            "INSERT INTO blob_cases VALUES(1,X'6162'),(2,X'6162')",
        )
        .unwrap();
    let sql = "SELECT HEX(UPPER(?)),HEX(LOWER(UPPER(?))),HEX(UPPER(b)) FROM blob_cases ORDER BY id";
    let parsed = engine.prepare_cached(&mut session, sql, 2).unwrap();
    for mode in [VecMode::Off, VecMode::On] {
        let mut memo = PreparedSelectMemoState::default();
        for (raw, upper, lower) in [
            (b"ab".as_slice(), "4142", "6162"),
            ("é".as_bytes(), "C389", "C3A9"),
            (&[0xff, b'a'][..], "", ""),
        ] {
            let params = vec![Value::Bytes(raw.to_vec()); 2];
            let response = with_vec_mode(mode, || {
                engine.execute_prepared_select(&mut session, &mut memo, &parsed, sql, &params)
            })
            .expect("compiled parameter function must remain eligible")
            .unwrap()
            .materialize()
            .unwrap();
            let QueryResponse::ResultSet(result) = response else {
                panic!()
            };
            assert_eq!(
                result.rows,
                vec![
                    vec![
                        Value::String(upper.into()),
                        Value::String(lower.into()),
                        Value::String("6162".into())
                    ];
                    2
                ],
                "{mode:?} {raw:?}"
            );
        }
    }
}

#[test]
fn mainstream_pad_space_control_order_matches_indexes_scans_and_grouping() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (charset, collation) in [
        ("latin1", "latin1_bin"),
        ("latin1", "latin1_swedish_ci"),
        ("latin1", "latin1_general_cs"),
        ("gbk", "gbk_chinese_ci"),
        ("gb18030", "gb18030_chinese_ci"),
        ("utf8mb4", "utf8mb4_bin"),
        ("utf8mb3", "utf8mb3_general_ci"),
        ("utf8mb4", "utf8mb4_unicode_ci"),
        ("ascii", "ascii_general_ci"),
    ] {
        engine.execute_with_session(&mut session,&format!("CREATE TABLE pad_values(id INT PRIMARY KEY,s VARCHAR(40) CHARACTER SET {charset} COLLATE {collation},KEY ix(s))")).unwrap();
        engine.execute_with_session(&mut session,"INSERT INTO pad_values VALUES(1,''),(2,' '),(3,CHAR(0)),(4,CHAR(9)),(5,'a'),(6,CONCAT('a',CHAR(0))),(7,CONCAT('a ',CHAR(0))),(8,CONCAT('a  ',CHAR(0))),(9,'a !'),(10,'a  !')").unwrap();
        engine
            .execute_with_session(&mut session, "ANALYZE TABLE pad_values")
            .unwrap();
        let expected = if collation == "utf8mb4_unicode_ci" {
            vec![4, 1, 2, 3, 5, 6, 7, 8, 10, 9]
        } else {
            vec![3, 4, 1, 2, 6, 7, 8, 5, 10, 9]
        };
        let expected: Vec<_> = expected
            .into_iter()
            .map(|id| vec![Value::Int(id)])
            .collect();
        for access in [" FORCE INDEX(ix)", " IGNORE INDEX(ix)"] {
            assert_eq!(
                rows(
                    &engine,
                    &mut session,
                    &format!("SELECT id FROM pad_values{access} ORDER BY s,id")
                ),
                expected,
                "{collation}{access}"
            );
            let actual = rows(
                &engine,
                &mut session,
                &format!("SELECT id FROM pad_values{access} WHERE s<'a' ORDER BY id"),
            );
            let ids = if collation == "utf8mb4_unicode_ci" {
                vec![1, 2, 3, 4]
            } else {
                vec![1, 2, 3, 4, 6, 7, 8]
            };
            assert_eq!(
                actual,
                ids.into_iter()
                    .map(|id| vec![Value::Int(id)])
                    .collect::<Vec<_>>(),
                "range {collation}{access}"
            );
        }
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT COUNT(DISTINCT s) FROM pad_values"
            ),
            vec![vec![Value::Int(if collation == "utf8mb4_unicode_ci" {
                5
            } else {
                9
            })]],
            "{collation}"
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT FIND_IN_SET(s,CONCAT(s,' ,x')) FROM pad_values WHERE id=5"
            ),
            vec![vec![Value::Int(0)]],
            "FIND_IN_SET {collation}"
        );
        engine
            .execute_with_session(&mut session, "DROP TABLE pad_values")
            .unwrap();
    }
}

#[test]
fn mainstream_pad_like_prefix_bounds_preserve_control_suffixes_and_prepared_rebinds() {
    let dir = test_dir();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for (charset, collation) in [
        ("latin1", "latin1_bin"),
        ("latin1", "latin1_swedish_ci"),
        ("latin1", "latin1_general_cs"),
        ("gbk", "gbk_chinese_ci"),
        ("gb18030", "gb18030_chinese_ci"),
        ("utf8mb4", "utf8mb4_bin"),
        ("utf8mb4", "utf8mb4_general_ci"),
        ("utf8mb4", "utf8mb4_unicode_ci"),
        ("ascii", "ascii_general_ci"),
    ] {
        engine.execute_with_session(&mut session,&format!("CREATE TABLE like_pad(id INT PRIMARY KEY,s VARCHAR(40) CHARACTER SET {charset} COLLATE {collation},KEY ix(s),KEY px(s(2)))")).unwrap();
        engine.execute_with_session(&mut session,"INSERT INTO like_pad VALUES(1,''),(2,' '),(3,CHAR(0)),(4,'a'),(5,CONCAT('a',CHAR(0))),(6,CONCAT('a ',CHAR(0))),(7,CONCAT('a  ',CHAR(0))),(8,'a !'),(9,'a  !'),(10,'b'),(11,NULL)").unwrap();
        engine
            .execute_with_session(&mut session, "ANALYZE TABLE like_pad")
            .unwrap();
        for (pattern, ids) in [
            ("a%", vec![4, 5, 6, 7, 8, 9]),
            ("a %", vec![6, 7, 8, 9]),
            ("a  %", vec![7, 9]),
            (" %", vec![2]),
            ("b%", vec![10]),
            ("%", (1..=10).collect()),
        ] {
            let expected: Vec<_> = ids.into_iter().map(|id| vec![Value::Int(id)]).collect();
            for hint in ["FORCE INDEX(ix)", "FORCE INDEX(px)", "IGNORE INDEX(ix,px)"] {
                let sql = format!(
                    "SELECT id FROM like_pad {hint} WHERE s LIKE '{pattern}' AND id>0 ORDER BY id"
                );
                assert_eq!(
                    rows(&engine, &mut session, &sql),
                    expected,
                    "{collation}: {sql}"
                );
                let count =
                    format!("SELECT COUNT(*) FROM like_pad {hint} WHERE s LIKE '{pattern}'");
                assert_eq!(
                    rows(&engine, &mut session, &count),
                    vec![vec![Value::Int(expected.len() as i64)]],
                    "{collation}: {count}"
                );
            }
        }
        for hint in ["FORCE INDEX(ix)", "FORCE INDEX(px)", "IGNORE INDEX(ix,px)"] {
            let sql = format!("SELECT id FROM like_pad {hint} WHERE s LIKE ? ORDER BY id");
            let parsed = engine.prepare_cached(&mut session, &sql, 1).unwrap();
            let mut memo = crate::engine::api::PreparedSelectMemoState::default();
            for (pattern, ids) in [
                ("a%", vec![4, 5, 6, 7, 8, 9]),
                ("a  %", vec![7, 9]),
                (" %", vec![2]),
                ("b%", vec![10]),
                ("a%", vec![4, 5, 6, 7, 8, 9]),
            ] {
                let params = vec![Value::String(pattern.into())];
                let response = engine
                    .execute_prepared_select(&mut session, &mut memo, &parsed, &sql, &params)
                    .unwrap_or_else(|| {
                        crate::engine::params::with_params(params, || {
                            engine.execute_prepared_statement(&mut session, &sql, (*parsed).clone())
                        })
                        .unwrap()
                    })
                    .unwrap()
                    .materialize()
                    .unwrap();
                let QueryResponse::ResultSet(result) = response else {
                    panic!()
                };
                assert_eq!(
                    result.rows,
                    ids.into_iter()
                        .map(|id| vec![Value::Int(id)])
                        .collect::<Vec<_>>(),
                    "{collation}: {sql} {pattern}"
                );
            }
        }
        engine
            .execute_with_session(&mut session, "DROP TABLE like_pad")
            .unwrap();
    }
}

#[test]
fn latin1_general_cs_index_order_grouping_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = SessionContext::default();
    let ids = |values: &[i64]| {
        values
            .iter()
            .map(|&n| vec![Value::Int(n)])
            .collect::<Vec<_>>()
    };
    {
        let engine = StorageQueryEngine::open(dir.path()).unwrap();
        for sql in [
            "CREATE TABLE cs(id INT PRIMARY KEY,s VARCHAR(10),KEY ix(s)) DEFAULT CHARSET=latin1 COLLATE=latin1_general_cs",
            "INSERT INTO cs VALUES(1,'B'),(2,'a'),(3,'A'),(4,'À'),(5,'à'),(6,NULL),(7,'€'),(8,'aX'),(9,'Ax'),(10,'¿'),(11,'a '),(12,'ÿ')",
            "ANALYZE TABLE cs",
        ] {
            engine.execute_with_session(&mut session, sql).unwrap();
        }
        engine
            .execute_with_session(&mut session, "SET NAMES latin1 COLLATE latin1_general_cs")
            .unwrap();
        for sql in [
            "SELECT 'a' IN ('A',_latin1 0x61)",
            "SELECT id FROM cs WHERE s BETWEEN 'a' COLLATE latin1_general_cs \
             AND 'B' COLLATE latin1_swedish_ci",
        ] {
            assert_eq!(
                engine
                    .execute_with_session(&mut session, sql)
                    .unwrap_err()
                    .code(),
                1270,
                "{sql}"
            );
        }
        for hint in ["FORCE INDEX(ix)", "IGNORE INDEX(ix)"] {
            for (suffix, expected) in [
                (
                    "ORDER BY s,id",
                    ids(&[6, 3, 9, 2, 11, 8, 4, 5, 1, 12, 7, 10]),
                ),
                ("WHERE s='a' ORDER BY id", ids(&[2, 11])),
                (
                    "WHERE s IN ('a',_latin1 0x42) ORDER BY id",
                    ids(&[1, 2, 11]),
                ),
                (
                    "WHERE s BETWEEN 'a' AND _latin1 0xC0 ORDER BY id",
                    ids(&[2, 4, 8, 11]),
                ),
                ("WHERE s LIKE 'a' ORDER BY id", ids(&[2])),
                ("WHERE s LIKE 'a%' ORDER BY id", ids(&[2, 8, 11])),
                (
                    "WHERE s>='a' AND s<'B' ORDER BY s,id",
                    ids(&[2, 11, 8, 4, 5]),
                ),
            ] {
                let sql = format!("SELECT id FROM cs {hint} {suffix}");
                assert_eq!(rows(&engine, &mut session, &sql), expected, "{sql}");
            }
        }
        assert_eq!(
            rows(&engine, &mut session, "SELECT COUNT(DISTINCT s) FROM cs"),
            ids(&[10])
        );
        assert_eq!(
            rows(
                &engine,
                &mut session,
                "SELECT MIN(id),COUNT(*) FROM cs GROUP BY s HAVING COUNT(*)>1"
            ),
            vec![vec![Value::Int(2), Value::Int(2)]]
        );
        for sql in [
            "DELETE FROM cs WHERE id=11",
            "CREATE UNIQUE INDEX uq ON cs(s)",
            "BEGIN",
            "UPDATE cs SET s='X' WHERE id=2",
            "ROLLBACK",
        ] {
            engine.execute_with_session(&mut session, sql).unwrap();
        }
    }
    let engine = StorageQueryEngine::open(dir.path()).unwrap();
    let mut session = SessionContext::default();
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT id FROM cs FORCE INDEX(uq) WHERE s BETWEEN 'A' AND 'B' ORDER BY s"
        ),
        ids(&[3, 9, 2, 8, 4, 5, 1])
    );
    assert_eq!(
        engine
            .execute_with_session(&mut session, "INSERT INTO cs VALUES(13,'a ')")
            .unwrap_err()
            .code(),
        1062
    );
}

#[test]
fn latin1_general_cs_prepared_query_keeps_expression_collation() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SET NAMES latin1 COLLATE latin1_general_cs",
        "PREPARE ps FROM 'SELECT NAME_CONST(''var'',''value'') COLLATE latin1_general_cs, \
         COLLATION(''a''), ''a''=''A'', @@collation_connection'",
        "SET NAMES utf8mb4",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    assert_eq!(
        rows(&engine, &mut session, "EXECUTE ps"),
        vec![vec![
            Value::String("value".into()),
            Value::String("latin1_general_cs".into()),
            Value::Int(0),
            Value::String("utf8mb4_0900_ai_ci".into())
        ]]
    );
    assert_eq!(
        rows(&engine, &mut session, "SELECT 'a'='A'"),
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn mainstream_system_text_retains_native_metadata_after_folding() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "SET NAMES latin1 COLLATE latin1_general_cs",
        "SET character_set_results=NULL",
        "CREATE TABLE names(s VARCHAR(10) CHARACTER SET latin1 COLLATE latin1_bin)",
        "INSERT INTO names VALUES ('a')",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let ids = |columns: &[Column]| {
        columns
            .iter()
            .map(|c| c.source.collation_id)
            .collect::<Vec<_>>()
    };
    let fields = "CHARSET('a'), COLLATION('a'), @@collation_connection, @@character_set_results, \
                  @@session.character_set_client, @@global.collation_server, DATABASE(), VERSION()";
    let prepared = engine
        .describe_prepared_statement(
            &mut session,
            &format!("SELECT ?, CHARSET(?), COLLATION(?), {fields}"),
        )
        .unwrap();
    let mut expected = vec![Some(33); 11];
    expected[0] = Some(49);
    assert_eq!(ids(&prepared), expected);

    for filter in ["", " WHERE 1=0"] {
        let sql = format!("SELECT s, CHARSET(s), COLLATION(s), {fields} FROM names{filter}");
        let QueryResponse::ResultSet(result) = engine
            .execute_with_session(&mut session, &sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!("{sql}")
        };
        expected[0] = Some(47);
        assert_eq!(ids(&result.columns), expected, "{sql}");
        assert_eq!(result.rows.len(), usize::from(filter.is_empty()));
    }
    assert_eq!(
        rows(
            &engine,
            &mut session,
            "SELECT CHARSET(@@collation_connection), COLLATION(@@character_set_results), \
             COERCIBILITY(@@collation_connection), COERCIBILITY(@@autocommit), \
             CHARSET(@@autocommit), COLLATION(COLLATION('a'))"
        ),
        vec![vec![
            Value::String("utf8mb3".into()),
            Value::String("utf8mb3_general_ci".into()),
            Value::Int(3),
            Value::Int(5),
            Value::String("binary".into()),
            Value::String("utf8mb3_general_ci".into()),
        ]]
    );
}
