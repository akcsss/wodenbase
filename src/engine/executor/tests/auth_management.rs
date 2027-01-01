//! End-to-end SQL regressions for account and role administration.
use super::*;
use crate::engine::auth::{self, AccountKey};
use std::collections::BTreeSet;

fn rows(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str) -> Vec<Vec<String>> {
    let QueryResponse::ResultSet(r) = e
        .execute_with_session(s, sql)
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"))
        .materialize()
        .unwrap()
    else {
        panic!("expected result for {sql}")
    };
    r.rows
        .into_iter()
        .map(|r| r.iter().map(Value::to_display_string).collect())
        .collect()
}
fn run(e: &StorageQueryEngine, s: &mut SessionContext, sql: &str) {
    e.execute_with_session(s, sql)
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"));
}
fn session(e: &StorageQueryEngine, name: &str, host: &str) -> SessionContext {
    let key = AccountKey::new(name, host);
    let auth = e.db.auth_catalog();
    SessionContext {
        user: name.into(),
        login_user: name.into(),
        active_roles: auth.login_active_roles(&key).into(),
        authenticated_as: key,
        auth_epoch: auth.epoch,
        ..SessionContext::default()
    }
}

#[test]
fn duplicate_role_assignments_are_sets_before_and_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    for initial in [true, false] {
        let e = open_relaxed_test_engine(dir.path());
        let mut s = SessionContext::default();
        if initial {
            for sql in [
                "CREATE ROLE 'staff'@'OFFICE'",
                "CREATE USER u1,u2 DEFAULT ROLE 'staff'@'office','staff'@'OFFICE'",
                "SET DEFAULT ROLE 'staff'@'office','staff'@'OFFICE' TO u2,u2",
                "SET DEFAULT ROLE ALL TO u1,u1",
            ] {
                run(&e, &mut s, sql);
            }
            assert!(e
                .execute_with_session(&mut s, "SET DEFAULT ROLE ALL TO u2,absent")
                .is_err());
        }
        for q in [
            "SELECT TO_USER,FROM_USER FROM mysql.role_edges ORDER BY TO_USER",
            "SELECT USER,DEFAULT_ROLE_USER FROM mysql.default_roles ORDER BY USER",
        ] {
            assert_eq!(
                rows(&e, &mut s, q),
                [["u1", "staff"], ["u2", "staff"]],
                "{q}"
            );
        }
        if initial {
            e.db.checkpoint().unwrap();
        }
    }
}

#[test]
fn alter_default_role_binds_matched_account_and_preserves_binlog_target() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for q in [
        "CREATE ROLE 'ALL', staff",
        "CREATE USER 'who'@'office','who'@'%'",
        "GRANT 'ALL',staff TO 'who'@'office'",
    ] {
        run(&e, &mut root, q);
    }
    let mut s = session(&e, "who", "office");
    for (sql, n) in [
        ("ALTER USER CURRENT_USER DEFAULT ROLE 'ALL'", 1),
        ("ALTER USER CURRENT_USER() DEFAULT ROLE ALL", 2),
        ("ALTER USER CURRENT_USER() DEFAULT ROLE NONE", 0),
        ("ALTER USER IF EXISTS CURRENT_USER DEFAULT ROLE staff", 1),
    ] {
        run(&e, &mut s, sql);
        let auth = e.db.auth_catalog();
        assert_eq!(auth.active_default_roles(&s.authenticated_as).len(), n);
        assert!(auth
            .active_default_roles(&AccountKey::new("who", "%"))
            .is_empty());
        assert!(s.active_roles.is_empty());
        let replay =
            super::super::credential_safe_binlog_sql_from_catalog(&auth, &s.authenticated_as, sql)
                .unwrap();
        assert!(!replay.contains("CURRENT_USER"), "{replay}");
        run(&e, &mut root, &replay);
        assert_eq!(
            e.db.auth_catalog()
                .active_default_roles(&s.authenticated_as)
                .len(),
            n
        );
    }
    run(&e, &mut s, "SET ROLE DEFAULT");
    assert_eq!(s.active_roles.len(), 1);
    assert_eq!(
        e.execute_with_session(&mut s, "ALTER USER 'who'@'%' DEFAULT ROLE NONE")
            .unwrap_err()
            .code(),
        1227
    );
}
#[test]
fn alter_default_role_if_exists_emits_one_note_for_each_form() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    run(&e, &mut root, "CREATE ROLE staff");
    for choice in ["NONE", "ALL", "staff"] {
        run(
            &e,
            &mut root,
            &format!("ALTER USER IF EXISTS absent DEFAULT ROLE {choice}"),
        );
        let warnings = rows(&e, &mut root, "SHOW WARNINGS");
        assert_eq!(warnings.len(), 1);
        assert_eq!(&warnings[0][..2], ["Note", "3162"]);
        assert_eq!(
            e.execute_with_session(
                &mut root,
                &format!("ALTER USER absent DEFAULT ROLE {choice}")
            )
            .unwrap_err()
            .code(),
            1396
        );
    }
}
#[test]
fn partial_revoke_quoted_schema_names_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for sql in [
        "SET GLOBAL partial_revokes=ON",
        "CREATE USER usr",
        "GRANT SELECT ON *.* TO usr",
    ] {
        run(&e, &mut s, sql);
    }
    for schema in ["`review-archive`", "`order`", "`a``b`", "`研发 部`"] {
        run(&e, &mut s, &format!("REVOKE SELECT ON {schema}.* FROM usr"));
    }
    let statements = rows(&e, &mut s, "SHOW GRANTS FOR usr");
    let restrictions: Vec<_> = statements
        .iter()
        .filter(|r| r[0].starts_with("REVOKE "))
        .collect();
    assert_eq!(restrictions.len(), 4);
    for r in restrictions {
        run(&e, &mut s, &r[0]);
    }
    assert_eq!(rows(&e, &mut s, "SHOW GRANTS FOR usr"), statements);
}
#[test]
fn show_privileges_matches_registered_dynamic_names() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let all = rows(&e, &mut SessionContext::default(), "SHOW PRIVILEGES");
    let dynamic: Vec<_> = all
        .iter()
        .filter(|r| r[2] == "Dynamic privilege")
        .map(|r| r[0].clone())
        .collect();
    let expected: BTreeSet<_> = auth::default_dynamic_privileges()
        .iter()
        .map(|p| p.sql_name())
        .collect();
    assert_eq!(dynamic.len(), expected.len());
    assert_eq!(dynamic.into_iter().collect::<BTreeSet<_>>(), expected);
}
#[test]
fn user_options_must_be_complete_before_account_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE USER existing ACCOUNT LOCK");
    for prefix in ["CREATE USER first_usr,second_usr", "ALTER USER existing"] {
        for suffix in [
            "WITH",
            "WITH ACCOUNT LOCK",
            "REQUIRE CIPHER 'x' AND",
            "REQUIRE ISSUER 'x' AND WITH MAX_USER_CONNECTIONS 1",
        ] {
            let q = format!("{prefix} {suffix}");
            let before = e.db.auth_catalog();
            assert_eq!(
                e.execute_with_session(&mut s, &q).unwrap_err().code(),
                1064,
                "{q}"
            );
            assert_eq!(before.epoch, e.db.auth_catalog().epoch);
        }
    }
    run(&e,&mut s,"ALTER USER existing REQUIRE CIPHER 'x' AND SUBJECT 'abc' ISSUER 'def' WITH MAX_USER_CONNECTIONS 2");
}
#[test]
fn configured_default_plugin_is_reported_consistently() {
    crate::util::env::with_vars(
        &[("WB_DEFAULT_AUTH_PLUGIN", Some("sha256_password"))],
        || {
            let dir = tempfile::tempdir().unwrap();
            let e = open_test_engine(dir.path());
            let mut s = SessionContext::default();
            run(&e, &mut s, "CREATE USER configured ACCOUNT LOCK");
            assert_eq!(
                rows(
                    &e,
                    &mut s,
                    "SELECT plugin FROM mysql.user WHERE User='configured'"
                )[0][0],
                "sha256_password"
            );
            assert_eq!(
                rows(&e, &mut s, "SELECT @@GLOBAL.default_authentication_plugin")[0][0],
                "sha256_password"
            );
            assert_eq!(
                rows(
                    &e,
                    &mut s,
                    "SHOW VARIABLES LIKE 'default_authentication_plugin'"
                )[0][1],
                "sha256_password"
            );
        },
    );
}

#[test]
fn export_replays_a_diamond_with_default_roles_and_partial_revokes() {
    let source = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    let e = open_test_engine(source.path());
    let mut root = SessionContext::default();
    let table = "CREATE TABLE test.sales(id INT, amount INT)";
    for q in [
        "SET GLOBAL partial_revokes=ON",
        table,
        "CREATE ROLE base_r,left_r,right_r",
        "GRANT SELECT(id), UPDATE(amount) ON test.sales TO base_r",
        "GRANT base_r TO left_r WITH ADMIN OPTION",
        "GRANT base_r TO right_r",
        "CREATE USER reporter DEFAULT ROLE left_r,right_r",
        "GRANT SELECT ON *.* TO left_r",
        "REVOKE SELECT ON `review-archive`.* FROM left_r",
        "GRANT SHOW_ROUTINE ON *.* TO reporter WITH GRANT OPTION",
    ] {
        run(&e, &mut root, q);
    }
    let export = "SHOW WB AUTH EXPORT FOR reporter, reporter";
    let data = rows(&e, &mut root, export);
    assert_eq!(data.iter().filter(|r| r[0] == "IDENTITY").count(), 4);
    assert_eq!(data.iter().filter(|r| r[0] == "MEMBERSHIP").count(), 4);
    assert_eq!(data.iter().filter(|r| r[0] == "DEFAULT").count(), 1);
    assert_eq!(data.iter().filter(|r| r[0] == "RESTRICTION").count(), 1);
    assert!(data.iter().all(|r| !r[2].contains("IDENTIFIED")));
    let mut user = session(&e, "reporter", "%");
    // left_r carries global SELECT, including the mysql schema. The
    // independent PROCESS requirement for status still applies.
    assert_eq!(rows(&e, &mut user, export), data);
    assert_eq!(
        e.execute_with_session(&mut user, "SHOW WB AUTH STATUS")
            .unwrap_err()
            .code(),
        1227
    );
    let sources = "SHOW WB AUTH SOURCES";
    let active = rows(&e, &mut user, sources);
    let base: Vec<_> = active.iter().filter(|r| r[1] == "`base_r`@`%`").collect();
    assert_eq!(base.len(), 1, "{active:?}");
    assert!(base[0][2].contains("left_r") && base[0][3].contains("amount"));
    run(&e, &mut user, "SET ROLE NONE");
    assert_eq!(
        e.execute_with_session(&mut user, export)
            .unwrap_err()
            .code(),
        1142
    );
    assert!(rows(&e, &mut user, sources)
        .iter()
        .all(|r| r[1] == "`reporter`@`%`"));
    run(&e, &mut user, "SET ROLE DEFAULT");
    assert_eq!(rows(&e, &mut user, export), data);
    run(&e, &mut root, "REVOKE left_r FROM reporter");
    assert_eq!(
        e.execute_with_session(&mut user, export)
            .unwrap_err()
            .code(),
        1142
    );
    let changed = rows(&e, &mut user, sources);
    assert!(changed.iter().all(|r| !r[2].contains("left_r")));
    assert!(changed
        .iter()
        .any(|r| r[1].contains("base_r") && r[2].contains("right_r")));
    for initial in [true, false] {
        let t = open_relaxed_test_engine(target.path());
        let mut admin = SessionContext::default();
        if initial {
            run(&t, &mut admin, table);
            for row in &data {
                run(&t, &mut admin, &row[2]);
            }
            t.db.checkpoint().unwrap();
        }
        assert_eq!(rows(&t, &mut admin, export), data);
        assert_eq!(
            rows(
                &t,
                &mut admin,
                "SELECT account_locked FROM mysql.user WHERE User='reporter'"
            )[0][0],
            "Y"
        );
        let mut reader = session(&t, "reporter", "%");
        assert_eq!(rows(&t, &mut reader, sources), active);
    }
}
#[test]
fn auth_status_tracks_capability_changes_and_has_no_account_labels() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    let read = |s: &mut SessionContext| {
        rows(&e, s, "SHOW WB AUTH STATUS")
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = read(&mut root);
    assert_eq!(before["password_policy_effective"], "OFF");
    run(&e, &mut root, "CREATE USER diagnostic_account ACCOUNT LOCK");
    run(
        &e,
        &mut root,
        "INSTALL COMPONENT 'file://component_validate_password'",
    );
    run(
        &e,
        &mut root,
        "SET GLOBAL validate_password.policy='STRONG'",
    );
    let after = read(&mut root);
    assert_eq!(after["password_policy_configured"], "STRONG");
    assert_eq!(after["password_policy_effective"], "MEDIUM");
    assert_eq!(after["password_dictionary"], "UNSUPPORTED");
    assert_eq!(after["authentication_factors"], "1");
    assert!(
        after["catalog_publications"].parse::<u64>().unwrap()
            > before["catalog_publications"].parse().unwrap()
    );
    assert!(after.contains_key("dd_commit_p95_upper_us"));
    assert!(!format!("{after:?}").contains("diagnostic_account"));
    run(
        &e,
        &mut root,
        "UNINSTALL COMPONENT 'file://component_validate_password'",
    );
    assert_eq!(read(&mut root)["password_policy_effective"], "OFF");
    for q in [
        "SHOW WB AUTH EXPORT FOR absent",
        "SHOW WB AUTH EXPORT FOR",
        "SHOW WB AUTH SOURCES EXTRA",
        "SHOW WB AUTH STATUS EXTRA",
    ] {
        assert!(e.execute_with_session(&mut root, q).is_err(), "{q}");
    }
}

#[test]
fn mysql_user_flags_are_direct_global_only_and_preserve_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for q in [
        "CREATE USER 'dept'@'office','dept'@'%'",
        "GRANT SELECT ON *.* TO 'dept'@'office' WITH GRANT OPTION",
        "GRANT SELECT ON test.* TO 'dept'@'%'",
        "GRANT SHOW_ROUTINE ON *.* TO 'dept'@'%' WITH GRANT OPTION",
        "CREATE ROLE dept_r",
        "GRANT UPDATE ON *.* TO dept_r",
        "GRANT dept_r TO 'dept'@'%'",
        "SET DEFAULT ROLE ALL TO 'dept'@'%'",
    ] {
        run(&e, &mut s, q);
    }
    let result=rows(&e,&mut s,"SELECT Host,Select_priv,Update_priv,Grant_priv,password_lifetime IS NULL FROM mysql.user WHERE User='dept' ORDER BY Host");
    assert_eq!(
        result,
        [["%", "N", "N", "N", "1"], ["office", "Y", "N", "Y", "1"]]
    );
}
#[test]
fn role_report_fails_explicitly_on_overdeep_graph() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let roles: Vec<_> = (0..66).map(|i| format!("deep_{i}")).collect();
    run(&e, &mut s, &format!("CREATE ROLE {}", roles.join(",")));
    for pair in roles.windows(2) {
        run(&e, &mut s, &format!("GRANT {} TO {}", pair[1], pair[0]));
    }
    assert_eq!(
        e.execute_with_session(&mut s, "SHOW WB AUTH EXPORT FOR deep_0")
            .unwrap_err()
            .code(),
        1104
    );
    assert_eq!(rows(&e, &mut s, "SELECT 1")[0][0], "1");
}

#[test]
fn account_revision_create_event_preserves_default_roles() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE ROLE `a,b`,`x``y`@`office`");
    for names in ["src1", "src2,src3"] {
        let sql = format!(
            "CREATE USER IF NOT EXISTS {names} DEFAULT ROLE `a,b`,`x``y`@`office` ACCOUNT LOCK"
        );
        run(&e, &mut s, &sql);
        let event = super::super::credential_safe_binlog_sql_from_catalog(
            &e.db.auth_catalog(),
            &s.authenticated_as,
            &sql,
        )
        .unwrap();
        run(&e, &mut s, &event.replace("src", "dst"));
        for name in names.split(',') {
            let a = e.db.auth_catalog();
            let target = AccountKey::new(name.replace("src", "dst"), "%");
            let expected = a.active_default_roles(&AccountKey::new(name, "%"));
            assert_eq!(expected.len(), 2);
            assert_eq!(a.active_default_roles(&target), expected);
            assert_eq!(a.roles_granted_directly(&target), expected);
        }
    }
}

#[test]
fn account_revision_ddl_literals_round_trip_in_both_modes() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    for (i, mode) in ["", "NO_BACKSLASH_ESCAPES"].iter().enumerate() {
        run(&e, &mut s, &format!("SET sql_mode='{mode}'"));
        let sql = format!(
            r#"CREATE USER src{i} REQUIRE SUBJECT 'O''Brien' ACCOUNT LOCK COMMENT '中文 "Q"
D:\\name'"#
        );
        run(&e, &mut s, &sql);
        let ddl = rows(&e, &mut s, &format!("SHOW CREATE USER src{i}"))[0][0].clone();
        run(&e, &mut s, &ddl.replacen("src", "dst", 1));
        let query = format!(
            "SELECT ATTRIBUTE FROM information_schema.user_attributes \
             WHERE USER IN ('src{i}','dst{i}') ORDER BY USER"
        );
        let values = rows(&e, &mut s, &query);
        assert_eq!(values.len(), 2);
        assert_eq!(values[0], values[1]);
    }
}

#[test]
fn account_revision_mandatory_roles_keep_quoted_names() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(
        &e,
        &mut s,
        "CREATE ROLE `west`,`west,group`,`dept@corp`,`x``y`",
    );
    run(
        &e,
        &mut s,
        "SET GLOBAL mandatory_roles='`west,group`@`%`,`dept@corp`,`x``y`'",
    );
    let expected =
        BTreeSet::from(["west,group", "dept@corp", "x`y"].map(|n| AccountKey::new(n, "%")));
    assert_eq!(e.db.auth_catalog().mandatory_role_keys(), expected);
    for bad in ["`oops", "west,", "west,,west"] {
        assert_eq!(
            e.execute_with_session(&mut s, &format!("SET GLOBAL mandatory_roles='{bad}'"))
                .unwrap_err()
                .code(),
            1231
        );
        assert_eq!(e.db.auth_catalog().mandatory_role_keys(), expected);
    }
    run(&e, &mut s, "SET GLOBAL mandatory_roles=''");
}

#[test]
fn account_revision_multi_user_options_are_statement_wide() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    for clause in [
        "WITH MAX_QUERIES_PER_HOUR 3",
        "ACCOUNT LOCK",
        "REQUIRE SSL",
        "COMMENT 'test'",
        "PASSWORD HISTORY DEFAULT",
    ] {
        let sql = format!("CREATE USER u1 {clause},u2 WITH MAX_USER_CONNECTIONS 10");
        assert_eq!(
            e.execute_with_session(&mut s, &sql).unwrap_err().code(),
            1064
        );
        assert!(rows(
            &e,
            &mut s,
            "SELECT User FROM mysql.user WHERE User IN ('u1','u2')"
        )
        .is_empty());
    }
    run(
        &e,
        &mut s,
        "CREATE USER u1,u2 WITH MAX_QUERIES_PER_HOUR 3 MAX_USER_CONNECTIONS 10",
    );
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT max_questions,max_user_connections FROM mysql.user WHERE User IN ('u1','u2')"
        ),
        [["3", "10"], ["3", "10"]]
    );
}

#[test]
fn account_revision_comment_conflict_is_atomic() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE USER first_user");
    run(
        &e,
        &mut s,
        r#"CREATE USER other_user ATTRIBUTE '{"metadata":"v1"}'"#,
    );
    let before = e.db.auth_catalog();
    assert_eq!(
        e.execute_with_session(&mut s, "ALTER USER first_user,other_user COMMENT 'hello'")
            .unwrap_err()
            .code(),
        3982
    );
    assert_eq!(before.epoch, e.db.auth_catalog().epoch);
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT ATTRIBUTE FROM information_schema.user_attributes WHERE USER='other_user'"
        ),
        [[r#"{"metadata":"v1"}"#]]
    );
}

#[test]
fn account_revision_nested_attribute_merge_is_idempotent() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(
        &e,
        &mut s,
        r#"CREATE USER u ATTRIBUTE '{"other":1,"a":false}'"#,
    );
    for _ in 0..2 {
        run(
            &e,
            &mut s,
            r#"ALTER USER u ATTRIBUTE '{"a":{"del":null},"b":{"c":{"x":null,"keep":[null]}}}'"#,
        );
        let v = rows(
            &e,
            &mut s,
            "SELECT ATTRIBUTE FROM information_schema.user_attributes WHERE USER='u'",
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&v[0][0]).unwrap(),
            serde_json::json!({"other":1,"a":{},"b":{"c":{"keep":[null]}}})
        );
    }
}

#[test]
fn account_revision_random_password_respects_policy() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE USER u ACCOUNT LOCK");
    run(
        &e,
        &mut s,
        "INSTALL COMPONENT 'file://component_validate_password'",
    );
    run(&e, &mut s, "SET GLOBAL validate_password.length=24");
    for sql in [
        "CREATE USER v IDENTIFIED BY RANDOM PASSWORD",
        "SET PASSWORD FOR u TO RANDOM",
        "ALTER USER u IDENTIFIED BY RANDOM PASSWORD",
    ] {
        let before = e.db.auth_catalog().epoch;
        let r = e.execute_with_session(&mut s, sql);
        assert_eq!(r.err().map(|e| e.code()), Some(1819));
        assert_eq!(e.db.auth_catalog().epoch, before);
    }
    run(&e, &mut s, "SET GLOBAL validate_password.length=8");
}

#[test]
fn account_revision_idempotent_create_preserves_generation() {
    let d = tempfile::tempdir().unwrap();
    let e = open_test_engine(d.path());
    let mut s = SessionContext::default();
    run(&e, &mut s, "CREATE USER u ACCOUNT LOCK");
    let before = e.db.auth_catalog().epoch;
    run(&e, &mut s, "CREATE USER IF NOT EXISTS u");
    assert_eq!(e.db.auth_catalog().epoch, before);
    assert_eq!(rows(&e, &mut s, "SHOW WARNINGS")[0][1], "3163");
    run(&e, &mut s, "CREATE USER IF NOT EXISTS u,v ACCOUNT LOCK");
    let changed = e.db.auth_catalog().epoch;
    assert!(changed > before);
    run(&e, &mut s, "FLUSH PRIVILEGES");
    assert!(e.db.auth_catalog().epoch > changed);
}

#[test]
fn account_revision_filtered_metadata_matches_unpruned_predicates() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE USER 'Mixed'@'office','mixed'@'office','míxed'@'office','123'@'%','0123'@'%','O''Brien'@'%' ACCOUNT LOCK",
        "GRANT SELECT ON test.* TO 'Mixed'@'office','mixed'@'office'",
        "GRANT PROCESS ON *.* TO 'Mixed'@'office'",
    ] {
        run(&e, &mut root, sql);
    }
    for table in ["mysql.user", "information_schema.user_attributes"] {
        for condition in [
            "User='mixed' AND Host='OFFICE'",
            "User='mixed '",
            "User='O''Brien'",
            "User=123",
            "User IS NULL",
            "User='Mixed' OR User='123'",
        ] {
            let base = format!("SELECT User,Host FROM {table} WHERE {condition}");
            let mut filtered = rows(&e, &mut root, &base);
            let mut reference = rows(&e, &mut root, &format!("{base} OR 1=0"));
            filtered.sort();
            reference.sort();
            assert_eq!(filtered, reference, "{base}");
        }
    }
    for table in ["user_privileges", "schema_privileges"] {
        let base = format!(
            "SELECT GRANTEE, PRIVILEGE_TYPE FROM information_schema.{table} \
                            WHERE GRANTEE='''Mixed''@''office'''"
        );
        let mut filtered = rows(&e, &mut root, &base);
        let mut reference = rows(&e, &mut root, &format!("{base} OR 1=0"));
        filtered.sort();
        reference.sort();
        assert!(!reference.is_empty());
        assert_eq!(filtered, reference);
    }
    let mut ordinary = session(&e, "mixed", "office");
    assert!(rows(&e,&mut ordinary,"SELECT PRIVILEGE_TYPE FROM information_schema.user_privileges WHERE GRANTEE='''Mixed''@''office''' AND PRIVILEGE_TYPE='PROCESS'").is_empty());
}

#[test]
fn account_revision_combined_charge_retains_question_order() {
    let key = AccountKey::new("combined_limits", "%");
    auth::charge_statement(&key, 2, 1).unwrap();
    let err = auth::charge_statement(&key, 2, 1).unwrap_err();
    assert!(err.message().contains("max_updates"));
    let err = auth::charge_statement(&key, 2, 1).unwrap_err();
    assert!(err.message().contains("max_questions"));
    auth::clear_user_resources(&key);
}

#[test]
fn account_revision_identical_batch_policy_remains_compatible() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    run(
        &e,
        &mut root,
        "CREATE USER u1 WITH MAX_QUERIES_PER_HOUR 3, u2 WITH MAX_QUERIES_PER_HOUR 3",
    );
    assert_eq!(
        rows(
            &e,
            &mut root,
            "SELECT max_questions FROM mysql.user WHERE User IN ('u1','u2')"
        ),
        [["3"], ["3"]]
    );
    assert!(e
        .execute_with_session(
            &mut root,
            "CREATE USER u3 WITH MAX_QUERIES_PER_HOUR 1, u4 WITH MAX_QUERIES_PER_HOUR 2"
        )
        .is_err());
}

#[test]
fn account_revision_create_document_and_role_retry_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    for initial in [true, false] {
        let e = open_relaxed_test_engine(dir.path());
        let mut s = SessionContext::default();
        if initial {
            run(&e, &mut s, "CREATE ROLE staff");
            let before = e.db.auth_catalog().epoch;
            run(&e, &mut s, "CREATE ROLE IF NOT EXISTS staff");
            assert_eq!(e.db.auth_catalog().epoch, before);
            run(&e, &mut s, "CREATE USER prior ACCOUNT LOCK");
            run(
                &e,
                &mut s,
                r#"CREATE USER IF NOT EXISTS fresh,prior DEFAULT ROLE staff
                ACCOUNT LOCK ATTRIBUTE '{"root":null,"nested":{"child":null}}'"#,
            );
            run(&e, &mut s, "ALTER USER fresh COMMENT 'keep'");
        }
        let attr = rows(
            &e,
            &mut s,
            "SELECT ATTRIBUTE FROM information_schema.user_attributes WHERE USER='fresh'",
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&attr[0][0]).unwrap(),
            serde_json::json!({"nested":{"child":null},"metadata":{"comment":"keep"}})
        );
        assert_eq!(rows(&e, &mut s,
            "SELECT USER,DEFAULT_ROLE_USER FROM mysql.default_roles WHERE USER IN ('prior','fresh')"),
            [["fresh", "staff"]]);
    }
}

#[test]
fn account_parity_revoke_diagnostics_and_atomicity() {
    use crate::error::ConditionLevel::Warning;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    let grant = "GRANT SELECT ON test.* TO ua";
    let check = "SELECT User FROM mysql.db WHERE User='ua' AND Select_priv='Y'";
    for sql in ["CREATE USER ua,ub", "CREATE ROLE rr", grant] {
        run(&e, &mut s, sql);
    }
    let err = e
        .execute_with_session(&mut s, "REVOKE IF EXISTS SELECT ON test.* FROM ua,missing")
        .unwrap_err();
    assert_eq!(err.code(), 1141);
    assert_eq!(rows(&e, &mut s, check), [["ua"]]);
    for (sql, expected) in [
        ("REVOKE IF EXISTS SELECT ON test.* FROM ua,ub", vec![1141]),
        (
            "REVOKE IF EXISTS SELECT ON test.* FROM ua,ub,missing IGNORE UNKNOWN USER",
            vec![1141, 3162],
        ),
    ] {
        run(&e, &mut s, grant);
        run(&e, &mut s, sql);
        assert_eq!(
            s.warnings
                .iter()
                .map(|w| (w.level(), w.code()))
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|code| (Warning, code))
                .collect::<Vec<_>>()
        );
        assert!(rows(&e, &mut s, check).is_empty());
    }
    run(&e, &mut s, "GRANT rr TO ua");
    run(&e, &mut s, "SET DEFAULT ROLE rr TO ua");
    assert_eq!(
        e.execute_with_session(&mut s, "REVOKE rr FROM ua,missing")
            .unwrap_err()
            .code(),
        3523
    );
    assert_eq!(e.db.auth_catalog().default_roles.len(), 1);
    run(&e, &mut s, "REVOKE IF EXISTS rr FROM ua,ub");
    assert!(s.warnings.is_empty());
    assert!(e.db.auth_catalog().default_roles.is_empty());
    assert!(e.db.auth_catalog().role_edges.is_empty());
    run(&e, &mut s, "REVOKE IF EXISTS unknown_role FROM ub");
    assert!(s
        .warnings
        .iter()
        .any(|w| w.code() == 3523 && w.level() == Warning));
    run(&e, &mut s, "CREATE TABLE test.a_scope(id INT,v INT)");
    run(
        &e,
        &mut s,
        "REVOKE IF EXISTS SELECT(id) ON test.a_scope FROM ua",
    );
    assert!(s
        .warnings
        .iter()
        .any(|w| w.code() == 1147 && w.level() == Warning));
    assert_eq!(
        e.execute_with_session(
            &mut s,
            "REVOKE IF EXISTS SELECT ON test.a_scope FROM missing"
        )
        .unwrap_err()
        .code(),
        1147
    );
    run(&e, &mut s, "GRANT INSERT, SELECT(id) ON test.a_scope TO ua");
    run(
        &e,
        &mut s,
        "REVOKE IF EXISTS SELECT(v) ON test.a_scope FROM ua",
    );
    assert_eq!(s.warnings[0].code(), 1147);
    let columns =
        "SELECT Column_name FROM mysql.columns_priv WHERE User='ua' AND Table_name='a_scope'";
    assert_eq!(rows(&e, &mut s, columns), [["id"]]);
    run(&e, &mut s, "REVOKE SELECT ON test.a_scope FROM ua");
    assert!(rows(&e, &mut s, columns).is_empty());
    assert!(rows(&e, &mut s, "SHOW GRANTS FOR ua")
        .iter()
        .any(|r| r[0].contains("INSERT")));
}

#[test]
fn account_parity_history_rotation_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let history="SELECT User, COUNT(*) FROM mysql.password_history WHERE User IN ('h_alter','h_set') GROUP BY User ORDER BY User";
    for initial in [true, false] {
        let e = open_relaxed_test_engine(dir.path());
        let mut s = SessionContext::default();
        if initial {
            run(&e,&mut s,"CREATE USER h_alter IDENTIFIED BY 'first', h_set IDENTIFIED BY 'first' PASSWORD HISTORY 3 ACCOUNT LOCK");
            assert_eq!(
                rows(&e, &mut s, history),
                [["h_alter", "1"], ["h_set", "1"]]
            );
            run(
                &e,
                &mut s,
                "ALTER USER h_alter IDENTIFIED BY 'second' RETAIN CURRENT PASSWORD",
            );
            run(
                &e,
                &mut s,
                "SET PASSWORD FOR h_set='second' RETAIN CURRENT PASSWORD",
            );
            assert_eq!(
                rows(&e, &mut s, history),
                [["h_alter", "2"], ["h_set", "2"]]
            );
            for name in ["h_alter", "h_set"] {
                run(
                    &e,
                    &mut s,
                    &format!("ALTER USER {name} DISCARD OLD PASSWORD"),
                );
                assert_eq!(
                    e.execute_with_session(&mut s, &format!("SET PASSWORD FOR {name}='first'"))
                        .unwrap_err()
                        .code(),
                    3638
                );
            }
            e.db.checkpoint().unwrap();
        }
        assert_eq!(
            rows(&e, &mut s, history),
            [["h_alter", "2"], ["h_set", "2"]]
        );
        if initial {
            continue;
        }
        run(&e, &mut s, "ALTER USER h_alter,h_set PASSWORD HISTORY 1");
        run(
            &e,
            &mut s,
            "ALTER USER h_alter IDENTIFIED BY 'third', h_set IDENTIFIED BY 'third'",
        );
        assert_eq!(
            rows(&e, &mut s, history),
            [["h_alter", "1"], ["h_set", "1"]]
        );
    }
}

#[test]
fn account_parity_diamond_distinguishes_edges_and_active_seeds() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE ROLE bottom_r,left_r,right_r",
        "GRANT bottom_r TO left_r WITH ADMIN OPTION",
        "GRANT bottom_r TO right_r",
        "CREATE USER reader_u DEFAULT ROLE left_r,right_r",
        "CREATE TABLE test.rt(id INT, v INT)",
        "GRANT INSERT, SELECT(id) ON test.rt TO bottom_r",
    ] {
        run(&e, &mut root, sql);
    }
    let mut s = session(&e, "reader_u", "%");
    assert_eq!(rows(&e,&mut s,"SELECT GRANTEE,ROLE_NAME,IS_GRANTABLE FROM information_schema.APPLICABLE_ROLES ORDER BY GRANTEE,ROLE_NAME"),[["left_r","bottom_r","YES"],["reader_u","left_r","NO"],["reader_u","right_r","NO"],["right_r","bottom_r","NO"]]);
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT ROLE_NAME FROM information_schema.ENABLED_ROLES ORDER BY ROLE_NAME"
        ),
        [["left_r"], ["right_r"]]
    );
    for view in ["ROLE_TABLE_GRANTS", "ROLE_COLUMN_GRANTS"] {
        assert_eq!(
            rows(
                &e,
                &mut s,
                &format!("SELECT GRANTEE FROM information_schema.{view} WHERE TABLE_NAME='rt'")
            ),
            [["bottom_r"]]
        );
    }
    for sql in [
        "SHOW GRANTS",
        "SHOW GRANTS FOR CURRENT_USER()",
        "SHOW GRANTS FOR reader_u USING left_r,right_r",
    ] {
        let lines = rows(&e, &mut s, sql);
        assert!(
            lines
                .iter()
                .any(|r| r[0].contains("INSERT") && r[0].contains("SELECT")),
            "{sql}: {lines:?}"
        );
        assert!(!lines.iter().any(|r| r[0].contains("bottom_r")));
    }
    run(&e, &mut s, "SET ROLE NONE");
    assert!(rows(
        &e,
        &mut s,
        "SELECT ROLE_NAME FROM information_schema.ENABLED_ROLES"
    )
    .is_empty());
    assert_eq!(
        rows(
            &e,
            &mut s,
            "SELECT ROLE_NAME FROM information_schema.APPLICABLE_ROLES"
        )
        .len(),
        4
    );
}

#[test]
fn account_parity_attribute_syntax_and_noop_publication() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut s = SessionContext::default();
    for q in [
        "CREATE ROLE role1,role2",
        "CREATE USER u1,u2 DEFAULT ROLE role1,role2",
    ] {
        run(&e, &mut s, q);
    }
    let epoch = e.db.auth_catalog().epoch;
    for prefix in ["CREATE USER fresh", "ALTER USER u1"] {
        for options in [
            "COMMENT 'x' ATTRIBUTE '{}'",
            "ATTRIBUTE '{}' COMMENT 'x'",
            "COMMENT 'x' COMMENT 'y'",
            "ATTRIBUTE '{}' ATTRIBUTE '{}'",
        ] {
            assert_eq!(
                e.execute_with_session(&mut s, &format!("{prefix} {options}"))
                    .unwrap_err()
                    .code(),
                1064
            );
        }
    }
    for q in [
        "CREATE USER IF NOT EXISTS u1",
        "ALTER USER IF EXISTS missing COMMENT 'x'",
        "ALTER USER IF EXISTS missing DEFAULT ROLE NONE",
        "DROP USER IF EXISTS missing",
        "DROP ROLE IF EXISTS missing",
        "GRANT role1,role2,role1 TO u1,u2,u1",
        "SET DEFAULT ROLE ALL TO u1,u2",
        "REVOKE role1 FROM role2",
    ] {
        run(&e, &mut s, q);
        assert_eq!(e.db.auth_catalog().epoch, epoch, "{q}");
    }
    run(&e, &mut s, "GRANT role1 TO u1 WITH ADMIN OPTION");
    assert!(e.db.auth_catalog().epoch > epoch);
    assert_eq!(e.db.auth_catalog().role_edges.len(), 4);
    assert_eq!(
        e.db.auth_catalog()
            .role_edges
            .iter()
            .filter(|edge| edge.admin_option)
            .count(),
        1
    );
}

#[test]
fn account_parity_login_cache_and_catalog_selection() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    run(&e, &mut root, "CREATE ROLE dormant");
    run(&e, &mut root, "CREATE USER blank");
    run(
        &e,
        &mut root,
        "CREATE USER native_u IDENTIFIED WITH mysql_native_password BY 'Test1234!'",
    );
    for name in ["dormant", "blank", "native_u"] {
        assert!(!auth::auth_cache_contains(&AccountKey::new(name, "%")));
    }
    let key = AccountKey::new("dormant", "%");
    run(
        &e,
        &mut root,
        "ALTER USER dormant IDENTIFIED BY 'Test1234!' ACCOUNT UNLOCK",
    );
    assert!(auth::auth_cache_contains(&key));
    let selection = e.select_login("dormant", "localhost", false).unwrap();
    let catalog = e.db.auth_catalog();
    assert_eq!(
        selection
            .account(&catalog, "dormant", "localhost")
            .unwrap()
            .key,
        key
    );
    assert!(selection.account(&catalog, "blank", "localhost").is_none());
    assert!(selection.account(&catalog, "dormant", "other").is_none());
    run(&e, &mut root, "FLUSH PRIVILEGES");
    assert!(selection
        .account(&e.db.auth_catalog(), "dormant", "localhost")
        .is_none());
    let req = auth::AuthRequest::legacy(
        "dormant",
        "localhost",
        &[1; 32],
        Some("caching_sha2_password"),
    );
    assert!(matches!(
        e.login_step(req, Some(&selection)).unwrap(),
        auth::LoginStep::FullAuthentication
    ));
}

#[test]
fn account_parity_prepared_role_binding_rechecks_privileges() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE ROLE col_reader",
        "CREATE USER col_user DEFAULT ROLE col_reader",
        "CREATE TABLE test.ps_t(id INT PRIMARY KEY, val INT, pad INT)",
        "INSERT INTO test.ps_t VALUES(1,42,0)",
        "GRANT SELECT(id,val) ON test.ps_t TO col_reader",
    ] {
        run(&e, &mut root, sql);
    }
    let mut s = session(&e, "col_user", "%");
    let sql = "SELECT val FROM test.ps_t WHERE id=?";
    let parsed = e.prepare_cached(&mut s, sql, 1).unwrap();
    let mut memo = crate::engine::api::PreparedSelectMemoState::default();
    let mut execute = |s: &mut SessionContext| {
        QueryEngine::execute_prepared_select(&e, s, &mut memo, &parsed, sql, &[Value::Int(1)])
            .unwrap()
    };
    let bindings = || {
        let mut n = None;
        auth::stats::visit(|k, v| {
            if k == "column_bindings" {
                n = Some(v)
            }
        });
        n.unwrap()
    };
    execute(&mut s).unwrap().materialize().unwrap();
    let warm = bindings();
    let admission = e
        .prepare_workload_execution(&mut s, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .expect("workload admission");
    run(&e, &mut root, "CREATE USER IF NOT EXISTS col_user");
    run(&e, &mut root, "CREATE USER unrelated ACCOUNT LOCK");
    run(&e, &mut root, "GRANT SELECT(val) ON test.ps_t TO unrelated");
    assert!(admission.is_current(&e));
    for _ in 0..5 {
        let QueryResponse::ResultSet(rs) = execute(&mut s).unwrap().materialize().unwrap() else {
            panic!("expected row")
        };
        assert_eq!(rs.rows[0][0].to_display_string(), "42");
    }
    assert_eq!(bindings(), warm);
    run(&e, &mut s, "SET ROLE NONE");
    assert!(execute(&mut s).is_err());
    run(&e, &mut s, "SET ROLE DEFAULT");
    execute(&mut s).unwrap().materialize().unwrap();
    run(
        &e,
        &mut root,
        "REVOKE SELECT(val) ON test.ps_t FROM col_reader",
    );
    assert!(execute(&mut s).is_err());
    run(&e, &mut root, "ALTER TABLE test.ps_t ADD COLUMN z INT");
    assert!(!admission.is_current(&e));
    let mut admission = admission;
    assert!(!e.rebind_after_auth_change(Arc::get_mut(&mut admission).unwrap()));
}

#[test]
fn policy_sensitive_admission_discards_artifacts_and_retains_ticket_on_churn() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE TABLE test.policy_table(id INT PRIMARY KEY)",
        "ALTER TABLE test.policy_table ENABLE ROW LEVEL SECURITY",
        "CREATE TABLE test.ordinary(id INT PRIMARY KEY)",
    ] {
        run(&e, &mut root, sql);
    }
    let sql = "SELECT id FROM test.ordinary WHERE id=?";
    let parsed = e.prepare_cached(&mut root, sql, 1).unwrap();
    let mut admission = e
        .prepare_workload_execution(&mut root, sql, Some(&parsed), &[Value::Int(1)])
        .unwrap()
        .unwrap();
    let ticket = admission.ticket.clone();
    assert!(admission.select.is_some());
    run(&e, &mut root, "CREATE ROLE unrelated");
    assert!(!admission.is_current(&e));
    assert!(e.rebind_after_auth_change(Arc::get_mut(&mut admission).unwrap()));
    assert!(admission.select.is_none() && admission.uncached.is_none());
    assert!(Arc::ptr_eq(&ticket, &admission.ticket));
}

#[test]
fn unchanged_grants_validate_and_commit_without_publication() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE ROLE assigned",
        "CREATE USER recipient DEFAULT ROLE assigned",
        "CREATE TABLE test.grant_commit(id INT)",
        "BEGIN",
        "INSERT INTO test.grant_commit VALUES (9)",
    ] {
        run(&e, &mut root, sql);
    }
    let diagnostic = |s: &mut SessionContext| {
        rows(&e, s, "SHOW WB AUTH STATUS")
            .into_iter()
            .map(|v| (v[0].clone(), v[1].clone()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = diagnostic(&mut root);
    run(&e, &mut root, "GRANT USAGE ON *.* TO recipient");
    run(&e, &mut root, "ROLLBACK");
    assert_eq!(
        rows(&e, &mut root, "SELECT id FROM test.grant_commit"),
        vec![vec!["9"]]
    );
    run(&e, &mut root, "GRANT assigned TO recipient");
    assert!(e
        .execute_with_session(&mut root, "GRANT USAGE ON *.* TO recipient, nonexistent")
        .is_err());
    let after = diagnostic(&mut root);
    assert_eq!(before["catalog_epoch"], after["catalog_epoch"]);
    assert_eq!(before["dd_commit_count"], after["dd_commit_count"]);
    assert_eq!(
        before["catalog_unchanged"].parse::<u64>().unwrap() + 2,
        after["catalog_unchanged"].parse::<u64>().unwrap()
    );
    run(
        &e,
        &mut root,
        "GRANT USAGE ON *.* TO recipient WITH GRANT OPTION",
    );
    assert_ne!(
        diagnostic(&mut root)["catalog_epoch"],
        before["catalog_epoch"]
    );
}

#[test]
fn role_cache_tracks_incoming_edges_including_initially_empty_lists() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE ROLE r_top, r_leaf, r_other",
        "CREATE USER edge_user DEFAULT ROLE r_top",
        "CREATE USER other_user",
    ] {
        run(&e, &mut root, sql);
    }
    let ctx = session(&e, "edge_user", "%").authorization_context();
    let roles = || e.db.auth_catalog().effective_roles(&ctx);
    let misses = || {
        let mut count = 0;
        auth::stats::visit(|k, v| {
            if k == "role_cache_misses" {
                count = v
            }
        });
        count
    };
    let original = roles();
    assert_eq!(original.len(), 1);
    run(&e, &mut root, "GRANT r_other TO other_user");
    let before = misses();
    assert_eq!(original, roles());
    assert_eq!(before, misses());
    run(&e, &mut root, "GRANT r_leaf TO r_top");
    assert!(roles().contains(&AccountKey::new("r_leaf", "%")));
    run(&e, &mut root, "REVOKE r_leaf FROM r_top");
    assert_eq!(original, roles());
    run(&e, &mut root, "REVOKE r_top FROM edge_user");
    assert!(roles().is_empty());
}

#[test]
fn altered_limits_share_one_window_across_prepared_text_and_reset() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE TABLE test.metered(id INT PRIMARY KEY)",
        "CREATE USER metered WITH MAX_QUERIES_PER_HOUR 3 MAX_USER_CONNECTIONS 1",
        "GRANT SELECT ON test.metered TO metered",
    ] {
        run(&e, &mut root, sql);
    }
    let mut u = session(&e, "metered", "%");
    let key = u.authenticated_as.clone();
    u.account_limits = e.db.auth_catalog().accounts[&auth::account_id(&key)].resource_limits();
    auth::charge_new_connection(&key, 0, 1).unwrap();
    let sql = "SELECT id FROM test.metered WHERE id=?";
    let parsed = e.prepare_cached(&mut u, sql, 1).unwrap();
    let mut memo = crate::engine::api::PreparedSelectMemoState::default();
    let mut read = |s: &mut SessionContext| {
        QueryEngine::execute_prepared_select(&e, s, &mut memo, &parsed, sql, &[Value::Int(1)])
            .unwrap()
    };
    run(&e, &mut u, "SELECT 1");
    for limit in [3, 2, 4] {
        run(
            &e,
            &mut root,
            &format!("ALTER USER metered WITH MAX_QUERIES_PER_HOUR {limit}"),
        );
        assert!(auth::charge_new_connection(&key, 0, 1).is_err());
        read(&mut u).unwrap().materialize().unwrap();
        for _ in 1..limit {
            run(&e, &mut u, "SELECT 1");
        }
        assert_eq!(read(&mut u).unwrap_err().code(), 1226);
        assert!(e
            .execute_with_session(
                &mut root,
                "ALTER USER metered, missing WITH MAX_QUERIES_PER_HOUR 10"
            )
            .is_err());
        let mut fresh = e.fresh_connection_context(&u).unwrap();
        assert_eq!(
            e.execute_with_session(&mut fresh, "SELECT 1")
                .unwrap_err()
                .code(),
            1226
        );
    }
    run(
        &e,
        &mut root,
        "ALTER USER metered WITH MAX_QUERIES_PER_HOUR 0",
    );
    for _ in 0..5 {
        run(&e, &mut u, "SELECT 1");
    }
    auth::clear_user_resources(&key);
}
