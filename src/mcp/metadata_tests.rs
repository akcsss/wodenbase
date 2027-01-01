use super::*;

async fn page(h: &Harness, name: &str, args: Value) -> Value {
    let response = h.call(name, args).await;
    assert_eq!(response["isError"], false, "{response}");
    response["structuredContent"].clone()
}

async fn compare_pages(h: &Harness, database: &str, prefix: &str, limit: usize) {
    let full = page(h, "list_tables", json!({"database":database})).await;
    let reference = &full["results"][0];
    let expected: Vec<_> = reference["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row[0].as_str().unwrap().starts_with(prefix))
        .cloned()
        .collect();
    let mut offset = 0;
    loop {
        let got = page(
            h,
            "list_tables",
            json!({"database":database,"prefix":prefix,"offset":offset,"limit":limit}),
        )
        .await;
        let result = &got["results"][0];
        let end = (offset + limit).min(expected.len());
        assert_eq!(result["columns"], reference["columns"]);
        assert_eq!(
            result["rows"],
            json!(expected[offset..end]),
            "{database} {prefix} {offset}"
        );
        assert_eq!(result["row_count"], (end - offset).to_string());
        assert_eq!(
            got["next_offset"],
            json!((end < expected.len()).then_some(end))
        );
        if end == expected.len() {
            break;
        }
        offset = end;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_page_merges_namespaces_and_preserves_full_show_rows() {
    let h = Harness::new(McpConfig::default());
    for ddl in [
        "CREATE TABLE a(id INT PRIMARY KEY) COMMENT='first'",
        "INSERT INTO a VALUES (1),(2)",
        "CREATE VIEW ab AS SELECT id FROM a",
        "CREATE TABLE `a-z`(id INT) COMMENT='dash'",
        "CREATE VIEW a0 AS SELECT 1 AS n",
        "CREATE TABLE `a%b`(id INT)",
        "CREATE TABLE `a_b`(id INT)",
        "CREATE TABLE `排序`(id INT)",
        "CREATE DATABASE `业务.db`",
        "CREATE DATABASE test2",
        "CREATE TABLE test2.ax(id INT)",
    ] {
        h.sql(ddl).await;
    }
    for prefix in ["", "a", "a.", "a%", "a_", "A", "排", "none"] {
        compare_pages(&h, "TEST", prefix, 2).await;
    }
    // Select the dotted database as the default. The SQL grammar rejects
    // dots inside components of explicitly qualified table identifiers.
    for name in ["t", "t0", "t1"] {
        let response = h
            .call(
                "execute_sql",
                json!({"database":"业务.db","sql":format!("CREATE TABLE {name}(id INT)")}),
            )
            .await;
        assert_eq!(response["isError"], false, "{response}");
    }
    let dotted = page(
        &h,
        "list_tables",
        json!({"database":"业务.db","limit":1,"offset":1}),
    )
    .await;
    assert_eq!(dotted["results"][0]["rows"][0][0], "t0");
    assert_eq!(dotted["next_offset"], 2);
    compare_pages(&h, "业务.db", "t", 1).await;
    let other = page(
        &h,
        "list_tables",
        json!({"database":"test","prefix":"ax","limit":1}),
    )
    .await;
    assert_eq!(other["results"][0]["rows"], json!([]));
    let empty = page(
        &h,
        "list_tables",
        json!({"database":"test","offset":9007199254740991u64}),
    )
    .await;
    assert_eq!(empty["results"][0]["rows"], json!([]));
    assert_eq!(empty["next_offset"], Value::Null);
    let error = h
        .call("list_tables", json!({"database":"absent_schema","limit":1}))
        .await;
    assert_eq!(
        error["structuredContent"]["error"]["mysql_errno"], 1049,
        "{error}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_page_includes_system_definitions_and_mysql_extensions() {
    let h = Harness::new(McpConfig::default());
    h.engine
        .execute("CREATE TABLE mysql.t_visible (id INT)")
        .unwrap();
    for database in ["information_schema", "performance_schema", "sys", "MYSQL"] {
        compare_pages(&h, database, "", 31).await;
    }
    compare_pages(&h, "mysql", "t_", 1).await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_page_only_retains_returned_rows_under_session_limit() {
    let h = Harness::new(McpConfig::default());
    for i in 0..140 {
        h.engine
            .execute(&format!("CREATE DATABASE scoped_{i:03}"))
            .unwrap();
        h.engine
            .execute(&format!("CREATE TABLE scoped_{i:03}(n INT)"))
            .unwrap();
    }
    h.engine
        .execute("SET GLOBAL wb_session_result_limit_bytes=4096")
        .unwrap();
    for name in ["list_databases", "list_tables"] {
        let mut args = json!({"prefix":"scoped_","limit":2,"offset":137});
        if name == "list_tables" {
            args["database"] = json!("test");
        }
        let got = page(&h, name, args.clone()).await;
        assert_eq!(got["results"][0]["rows"][0][0], "scoped_137");
        assert_eq!(got["results"][0]["rows"][1][0], "scoped_138");
        assert_eq!(got["next_offset"], 139);
        args["offset"] = json!(138);
        let last = page(&h, name, args.clone()).await;
        assert_eq!(last["next_offset"], Value::Null);
        assert_eq!(last["results"][0]["rows"][1][0], "scoped_139");
        args["offset"] = json!(0);
        args["limit"] = json!(140);
        let too_large = h.call(name, args).await;
        assert_eq!(
            too_large["structuredContent"]["error"]["mysql_errno"], 1037,
            "{too_large}"
        );
    }
    h.engine
        .execute("SET GLOBAL wb_session_result_limit_bytes=0")
        .unwrap();
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_page_counts_visible_objects_before_offset_and_lookahead() {
    let mut h = Harness::new(McpConfig::default());
    let mut root = SessionContext::default();
    root.mysql_authenticated = true;
    root.ssl_cipher = Some("TLS_AES_256_GCM_SHA384".into());
    for name in ["aa", "bb", "cc", "dd", "ee"] {
        h.engine
            .execute(&format!("CREATE TABLE {name}(id INT)"))
            .unwrap();
        h.engine
            .execute(&format!("CREATE DATABASE scope_{name}"))
            .unwrap();
    }
    for query in [
        "CREATE USER 'page_reader'@'%' IDENTIFIED BY 'secret'",
        "GRANT SELECT ON test.bb TO 'page_reader'@'%'",
        "GRANT SELECT ON test.dd TO 'page_reader'@'%'",
        "GRANT SELECT ON scope_bb.* TO 'page_reader'@'%'",
        "GRANT SELECT ON scope_dd.* TO 'page_reader'@'%'",
    ] {
        h.engine.execute_with_session(&mut root, query).unwrap();
    }
    let QueryResponse::ResultSet(key) = h
        .engine
        .execute_with_session(&mut root, "CREATE API KEY 'pages' FOR 'page_reader'@'%'")
        .unwrap()
    else {
        panic!()
    };
    h.token = key.rows[0][6].to_display_string();
    for (name, mut args, first, last, revoke) in [
        (
            "list_tables",
            json!({"database":"test","limit":1}),
            "bb",
            "dd",
            "REVOKE SELECT ON test.dd FROM 'page_reader'@'%'",
        ),
        (
            "list_databases",
            json!({"prefix":"scope_","limit":1}),
            "scope_bb",
            "scope_dd",
            "REVOKE SELECT ON scope_dd.* FROM 'page_reader'@'%'",
        ),
    ] {
        let a = page(&h, name, args.clone()).await;
        assert_eq!(a["results"][0]["rows"][0][0], first);
        assert_eq!(a["next_offset"], 1);
        args["offset"] = json!(1);
        let b = page(&h, name, args.clone()).await;
        assert_eq!(b["results"][0]["rows"][0][0], last);
        assert_eq!(b["next_offset"], Value::Null);
        h.engine.execute_with_session(&mut root, revoke).unwrap();
        let empty = page(&h, name, args.clone()).await;
        assert_eq!(empty["results"][0]["rows"], json!([]));
        args["offset"] = json!(0);
        let only = page(&h, name, args).await;
        assert_eq!(only["next_offset"], Value::Null);
        assert_eq!(only["results"][0]["rows"][0][0], first);
    }
    h.close().await;
}
