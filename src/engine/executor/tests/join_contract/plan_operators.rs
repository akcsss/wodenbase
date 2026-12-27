//! End-to-end contracts for rewrites, dependent sources and window operators.
use super::{Fixture, Value};

fn fixture() -> Fixture {
    Fixture::new(&[
        "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci",
        "CREATE TABLE a(id INT PRIMARY KEY,k VARCHAR(20) COLLATE utf8mb4_0900_ai_ci,x INT)",
        "CREATE TABLE b(id INT PRIMARY KEY,k VARCHAR(20) COLLATE utf8mb4_0900_ai_ci,x INT)",
        "INSERT INTO a VALUES(1,'1',10),(2,'2',20),(3,'3',30),(4,'4',40),(5,NULL,50)",
        "INSERT INTO b VALUES(1,'１',10),(2,'２',20),(3,'3',30),(4,'4',40),(5,NULL,50)",
        "CREATE TABLE c(id INT PRIMARY KEY,x INT)",
        "INSERT INTO c VALUES(2,20),(4,40),(6,60),(7,NULL)",
    ])
}

#[test]
fn text_join_numeric_filter_preserves_collation_matches() {
    let mut f = fixture();
    for source in ["a l JOIN b r", "a l JOIN b r FORCE INDEX(ik)"] {
        if source.contains("FORCE") {
            f.execute("CREATE INDEX ik ON b(k)").unwrap();
        }
        for predicate in [
            "l.k=1",
            "1=l.k",
            "l.k='1'",
            "l.k='1' COLLATE utf8mb4_0900_ai_ci",
        ] {
            let sql = format!("SELECT l.id,r.id FROM {source} ON l.k=r.k WHERE {predicate}");
            assert_eq!(
                f.rows(&sql),
                vec![vec![Value::Int(1), Value::Int(1)]],
                "{sql}"
            );
            assert!(f.rows("SHOW WARNINGS").is_empty());
        }
    }
    f.execute("PREPARE p FROM 'SELECT r.id FROM a l JOIN b r ON l.k=r.k WHERE l.k=?'")
        .unwrap();
    for v in ["1", "'1'", "NULL", "1"] {
        f.execute(&format!("SET @v={v}")).unwrap();
        let result = f.rows("EXECUTE p USING @v");
        if v == "NULL" {
            assert!(result.is_empty())
        } else {
            assert_eq!(result, vec![vec![Value::Int(1)]])
        }
    }
}

#[test]
fn cte_shadow_cannot_borrow_integer_group_dependency() {
    let mut f = fixture();
    for name in ["a", "alternate"] {
        let q=format!("WITH {name} AS (SELECT '1' x UNION ALL SELECT '１' x) SELECT COUNT(*) FROM {name} GROUP BY x,x+1");
        assert_eq!(f.rows(&q), vec![vec![Value::Int(1)]; 2]);
    }
}

#[test]
fn group_pruning_checks_qualifier_and_intermediate_arithmetic() {
    let mut f = fixture();
    for (expr, code) in [
        ("missing.x+1", 1054),
        ("a.x-1", 1054),
        ("(x+9223372036854775807)-9223372036854775807", 1690),
        ("(x-9223372036854775808)+9223372036854775808", 1690),
        ("ABS(-9223372036854775808)", 1690),
    ] {
        let q = format!("SELECT COUNT(*) FROM a t GROUP BY x,{expr}");
        assert_eq!(f.execute(&q).unwrap_err().code(), code, "{q}");
    }
    for prefix in ["", "EXPLAIN FORMAT=TREE "] {
        let sql = format!("{prefix}SELECT COUNT(*) FROM a GROUP BY x,other_db.a.x+1");
        assert_eq!(f.execute(&sql).unwrap_err().code(), 1054);
    }
    assert_eq!(
        f.rows("SELECT COUNT(*) FROM a GROUP BY x,test.a.x+1").len(),
        5
    );
    for group in ["CAST('abc' AS SIGNED)", "x,CAST('abc' AS SIGNED)"] {
        f.rows(&format!("SELECT COUNT(*) FROM a GROUP BY {group}"));
        let warnings = f.rows("SHOW WARNINGS");
        assert_eq!(warnings.len(), 5, "{group}");
        assert!(warnings.iter().all(|r| r[1].to_display_string() == "1292"));
    }
}

#[test]
fn implicit_group_sort_elimination_requires_binding() {
    let mut f = fixture();
    for prefix in ["", "EXPLAIN FORMAT=TREE "] {
        for expr in ["missing", "SUM(missing)", "z.id"] {
            for source in ["", " FROM a"] {
                let sql = format!("{prefix}SELECT COUNT(*){source} ORDER BY {expr}");
                assert_eq!(f.execute(&sql).unwrap_err().code(), 1054, "{sql}");
            }
        }
    }
    assert_eq!(
        f.rows("SELECT COUNT(*) AS n ORDER BY n"),
        vec![vec![Value::Int(1)]]
    );
    assert_eq!(
        f.rows("SELECT COUNT(*) AS n FROM a ORDER BY n"),
        vec![vec![Value::Int(5)]]
    );
}

#[test]
fn window_order_expression_evaluated_once_per_input() {
    let mut f = fixture();
    for func in [
        "RANK()",
        "DENSE_RANK()",
        "PERCENT_RANK()",
        "CUME_DIST()",
        "COUNT(*)",
    ] {
        let sql = format!(
            "SELECT {func} OVER(ORDER BY (RAND(123)<0.5)) FROM generate_series(1,100) g(n)"
        );
        let rows = f.rows(&sql);
        let distinct = rows
            .iter()
            .map(|r| r[0].to_display_string())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(rows.len(), 100);
        assert_eq!(distinct.len(), 2, "{sql}: {distinct:?}");
    }
    for func in ["RANK()", "COUNT(*)"] {
        f.rows(&format!(
            "SELECT id,{func} OVER(ORDER BY CAST(CONCAT(id,'a') AS SIGNED)) FROM a"
        ));
        assert_eq!(f.rows("SHOW WARNINGS").len(), 5);
    }
}

#[test]
fn computed_sliding_aggregate_matches_direct_column() {
    let mut f = fixture();
    f.execute("UPDATE a SET x=NULL WHERE id IN (2,3)").unwrap();
    f.execute("ALTER TABLE a ADD COLUMN d DECIMAL(12,2)")
        .unwrap();
    f.execute("UPDATE a SET d=x/3").unwrap();
    for frame in [
        "ROWS 1 PRECEDING",
        "ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING",
        "ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING",
        "RANGE 11 PRECEDING",
    ] {
        for func in ["SUM", "AVG", "COUNT"] {
            let sql = |arg: &str| {
                format!("SELECT {func}({arg}) OVER(ORDER BY id {frame}) FROM a ORDER BY id")
            };
            for (computed, direct) in [("x+0", "x"), ("d+0.00", "d")] {
                assert_eq!(
                    f.rows(&sql(computed)),
                    f.rows(&sql(direct)),
                    "{frame} {func} {computed}"
                );
            }
        }
    }
}

#[test]
fn resident_window_reports_zero_spill() {
    let mut f = fixture();
    let sql = "SELECT SUM(x+1) OVER(ORDER BY id ROWS 2 PRECEDING) FROM a";
    let tree = f.rows(&format!("EXPLAIN ANALYZE {sql}"))[0][0].to_display_string();
    assert!(
        tree.contains("window_mode=") && !tree.contains("window_spill_bytes="),
        "{tree}"
    );
    let json = f.rows(&format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))[0][0].to_display_string();
    assert!(json.contains("\"window_spill_bytes\": 0"), "{json}");
}

#[test]
fn lateral_analyze_tracks_only_dependent_input() {
    let mut f = fixture();
    let sql="SELECT t.id,d.v FROM a t JOIN LATERAL (SELECT b.x AS v FROM b WHERE b.id=t.id LIMIT 1) d ON TRUE JOIN c ON t.id=c.id";
    let json: serde_json::Value = serde_json::from_str(
        &f.rows(&format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))[0][0].to_display_string(),
    )
    .unwrap();
    assert_eq!(json["query_block"]["actual_rows"], 2);
    assert_eq!(json["query_block"]["dependent_derived"]["loops"], 5);
    assert_eq!(json["query_block"]["dependent_derived"]["rows_consumed"], 5);
}

#[test]
fn lateral_join_body_keeps_outer_scope() {
    let mut f = fixture();
    let q="SELECT t.id,d.v FROM a t JOIN LATERAL (SELECT b.x AS v FROM b JOIN c ON b.id=c.id WHERE b.id=t.id) d ON TRUE ORDER BY t.id";
    let expected =
        f.rows("SELECT t.id,b.x FROM a t JOIN b ON b.id=t.id JOIN c ON b.id=c.id ORDER BY t.id");
    assert_eq!(f.rows(q), expected);
    let left = q
        .replace("JOIN LATERAL", "LEFT JOIN LATERAL")
        .replace("b.x AS v", "t.x AS v");
    let nulls = f.rows(&left);
    assert_eq!(nulls.len(), 5);
    assert_eq!(nulls[0][1], Value::Null);
    assert_eq!(nulls[1][1], Value::Int(20));
    f.execute("DELETE FROM a").unwrap();
    assert!(f.rows(&left).is_empty());
}

#[test]
fn shared_group_key_bounds_join_estimate() {
    let mut f = fixture();
    f.execute("CREATE TABLE numbers(id INT PRIMARY KEY,x INT)")
        .unwrap();
    f.execute("INSERT INTO numbers SELECT n,n%100 FROM generate_series(1,1000) g(n)")
        .unwrap();
    f.execute("ANALYZE TABLE numbers").unwrap();
    for sql in [
        "WITH z AS (SELECT id,COUNT(*) c FROM numbers GROUP BY id) SELECT COUNT(*) FROM z JOIN z t ON z.id=t.id",
        "SELECT COUNT(*) FROM (SELECT id,COUNT(*) c FROM numbers GROUP BY id) z JOIN (SELECT id,COUNT(*) c FROM numbers GROUP BY id) t ON z.id=t.id"
    ] {
        let tree = f.tree(sql);
        let join = tree.lines().find(|s| s.contains("join (")).unwrap_or_else(|| panic!("{tree}"));
        assert!(join.contains("rows=1000)"), "{tree}");
        assert_eq!(f.rows(sql), vec![vec![Value::Int(1000)]]);
    }
    let partial="WITH z AS (SELECT x,id,COUNT(*) c FROM numbers GROUP BY x,id) SELECT COUNT(*) FROM z JOIN z t ON z.x=t.x";
    let plan = f.tree(partial);
    let join = plan.lines().find(|s| s.contains("join (")).unwrap();
    assert!(!join.contains("rows=1000)"), "{plan}");
    assert_eq!(f.rows(partial), vec![vec![Value::Int(10000)]]);
}

#[test]
fn propagated_integer_lookup_uses_the_visible_source() {
    let mut f = fixture();
    f.execute("CREATE TABLE numbers(id INT PRIMARY KEY, x INT, KEY ix(x))")
        .unwrap();
    f.execute("INSERT INTO numbers SELECT n,n%100 FROM generate_series(1,1000) g(n)")
        .unwrap();
    f.execute("ANALYZE TABLE numbers").unwrap();
    for q in [
        "SELECT COUNT(*) FROM a JOIN numbers ON a.x=numbers.x WHERE a.x=10",
        "SELECT COUNT(*) FROM test.a JOIN test.numbers ON a.x=numbers.x WHERE a.x=10",
        "SELECT COUNT(*) FROM a l JOIN numbers r ON l.x=r.x WHERE l.x=10",
    ] {
        let tree = f.tree(q);
        assert!(
            tree.contains("index condition: x=const") && !tree.contains("IN subquery"),
            "{tree}"
        );
        assert_eq!(f.rows(q), vec![vec![Value::Int(10)]]);
    }
    assert_eq!(
        f.execute("SELECT COUNT(*) FROM a l JOIN numbers r ON a.x=r.x WHERE l.x=10")
            .unwrap_err()
            .code(),
        1054
    );
}

#[test]
fn dependent_metadata_and_post_filter_counts() {
    let mut f = fixture();
    let sql="SELECT t.id,d.v FROM a t LEFT JOIN LATERAL (SELECT b.x AS v FROM b JOIN c ON b.id=c.id WHERE b.id=t.id) d ON d.v=20 ORDER BY t.id";
    let rows = f.rows(sql);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[1][1], Value::Int(20));
    assert_eq!(rows[3][1], Value::Null);
    f.execute(&format!("PREPARE p FROM '{sql}'")).unwrap();
    assert_eq!(f.rows("EXECUTE p"), rows);
    assert!(!f.tree(sql).is_empty());
    let json: serde_json::Value = serde_json::from_str(
        &f.rows(&format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"))[0][0].to_display_string(),
    )
    .unwrap();
    let d = &json["query_block"]["dependent_derived"];
    assert_eq!(d["loops"], 5);
    assert_eq!(d["rows_consumed"], 2);
    assert_eq!(d["rows_matched"], 1);
    assert!(d["actual_time_ms"].is_number());
    let shadow="SELECT t.id,d.v FROM a t JOIN LATERAL (SELECT t.x AS v FROM b t JOIN c ON t.id=c.id WHERE t.id=2) d ON TRUE";
    assert_eq!(
        f.rows(shadow)
            .iter()
            .map(|row| row[1].clone())
            .collect::<Vec<_>>(),
        vec![Value::Int(20); 5]
    );
    assert_eq!(
        f.execute(&sql.replace("b.id=t.id", "b.id=missing.id"))
            .unwrap_err()
            .code(),
        1054
    );
}

#[test]
fn multi_partition_window_spools_wide_payload_and_releases_memory() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use std::sync::Arc;
    let mut f = fixture();
    f.execute("CREATE TABLE wide(id INT PRIMARY KEY,g INT,h INT,s VARCHAR(4096))")
        .unwrap();
    f.execute(
        "INSERT INTO wide SELECT n,n%8,n%10,REPEAT('a',2048) FROM generate_series(1,160) g(n)",
    )
    .unwrap();
    let q="SELECT id,s,RANK() OVER(PARTITION BY g ORDER BY id),SUM(id+1) OVER(PARTITION BY h ORDER BY id ROWS 3 PRECEDING) FROM wide";
    let expected = f.rows(q);
    let budget = Arc::new(MemBudget::new(64 * 1024));
    let rows = with_query_budget(budget.clone(), || f.rows(q));
    assert_eq!(rows, expected);
    assert_eq!(budget.used(), 0);
    assert_eq!(budget.spill_bytes(), 0);
    let tree = with_query_budget(budget.clone(), || {
        f.rows(&format!("EXPLAIN ANALYZE {q}"))[0][0].to_display_string()
    });
    let written = tree
        .split("window_spill_bytes=")
        .nth(1)
        .and_then(|v| v.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or_default();
    assert!(written >= 160 * 2048, "{tree}");
    assert_eq!(budget.used(), 0);
    assert_eq!(budget.spill_bytes(), 0);
    // A narrow shared projection fits well below the wide input size.
    // A smaller budget must also preserve the two groups and input order.
    for limit in [32, 256] {
        let budget = Arc::new(MemBudget::new(limit * 1024));
        let actual = with_query_budget(budget.clone(), || f.rows(q));
        assert!(actual == expected, "window replay mismatch at {limit} KiB");
        let tree = with_query_budget(budget.clone(), || {
            f.rows(&format!("EXPLAIN ANALYZE {q}"))[0][0].to_display_string()
        });
        assert!(tree.contains("window_mode=partition_spool"), "{tree}");
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.spill_bytes(), 0);
    }
    // Variable-length results outlive the partition that produced them.
    let q =
        "SELECT id,LAG(s) OVER(PARTITION BY g ORDER BY id),COUNT(*) OVER(PARTITION BY h) FROM wide";
    let expected = f.rows(q);
    // A partition returns 19 x 2 KiB. The smaller budget cannot hold its
    // payload in the bounded replay workspace. Both exits must clean up.
    let err = with_query_budget(budget.clone(), || f.execute(q)).unwrap_err();
    assert_eq!(err.code(), 1037);
    assert_eq!(budget.used(), 0);
    assert_eq!(budget.spill_bytes(), 0);
    let budget = Arc::new(MemBudget::new(320 * 1024));
    let actual = with_query_budget(budget.clone(), || f.rows(q));
    assert!(actual == expected, "spooled LAG payload mismatch");
    let tree = with_query_budget(budget.clone(), || {
        f.rows(&format!("EXPLAIN ANALYZE {q}"))[0][0].to_display_string()
    });
    assert!(tree.contains("window_mode=partition_spool"), "{tree}");
    assert_eq!(budget.used(), 0);
    assert_eq!(budget.spill_bytes(), 0);
}

#[test]
fn window_spool_preserves_partition_collations_and_reports_actual_peak() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use std::sync::Arc;
    let mut f = fixture();
    f.execute("CREATE TABLE padded(id INT PRIMARY KEY,p VARCHAR(8) COLLATE utf8mb4_general_ci,h INT,s VARCHAR(4096))").unwrap();
    f.execute("INSERT INTO padded SELECT n,IF(n%2=0,'a','a '),n%10,REPEAT('a',2048) FROM generate_series(1,160) g(n)").unwrap();
    let budget = Arc::new(MemBudget::new(64 * 1024));
    for (key, peak) in [("p", 160), ("id % 8", 20)] {
        let q = format!("SELECT id,s,COUNT(*) OVER(PARTITION BY h),COUNT(*) OVER(PARTITION BY {key}) FROM padded");
        let expected = f.rows(&q);
        assert_eq!(expected.len(), 160);
        assert!(expected.iter().all(|r| r[3] == Value::Int(peak)));
        let rows = with_query_budget(budget.clone(), || f.rows(&q));
        assert!(rows == expected, "partition mismatch for {key}");
        let tree = with_query_budget(budget.clone(), || {
            f.rows(&format!("EXPLAIN ANALYZE {q}"))[0][0].to_display_string()
        });
        assert!(tree.contains("window_mode=partition_spool"), "{tree}");
        assert!(
            tree.contains(&format!("window_peak_partition_rows={peak}")),
            "{tree}"
        );
        assert_eq!(budget.used(), 0);
        assert_eq!(budget.spill_bytes(), 0);
    }
    assert_eq!(
        f.rows("SELECT COUNT(*) OVER(PARTITION BY p) FROM padded LIMIT 1"),
        vec![vec![Value::Int(160)]]
    );
}

#[test]
fn direct_and_computed_order_peers_agree_for_ties_and_nulls() {
    let mut f = fixture();
    f.execute("INSERT INTO c VALUES(8,20),(9,NULL)").unwrap();
    let query = |key: &str| {
        format!(
        "SELECT id,PERCENT_RANK() OVER(ORDER BY {key}),CUME_DIST() OVER(ORDER BY {key}),COUNT(*) OVER(ORDER BY {key}) FROM c ORDER BY id"
    )
    };
    let rows = f.rows(&query("x"));
    assert_eq!(rows, f.rows(&query("x+0")));
    assert_eq!(rows[0][1..], rows[4][1..]);
    assert_eq!(rows[3][1..], rows[5][1..]);
}
