//! P0-A2 + P0-B regression: `SharedCteSelected` selection-based pushdown and
//! cross-reference hash-build cache must be invisible to query results.
//!
//! Two differential layers:
//!  * **A2**: a CTE referenced N times in a comma-join, each reference filtered
//!    on a distinct partition, must return the same rows as a baseline single
//!    reference filtered the same way (the Arc-COW selection path is just a
//!    rewrite of the per-reference deep-copy).
//!  * **B**: a CTE self-joined on a column key must return the same rows whether
//!    the hash build is cached cross-reference or built fresh per reference.
//!    We exercise the year_total self-join shape (4 references on customer_id,
//!    each filtered on a different (sale_type, dyear)).

use super::*;

fn extract_rows(response: QueryResponse) -> Vec<Vec<Value>> {
    match response {
        QueryResponse::ResultSet(r) => r.rows,
        other => panic!("expected result set, got {other:?}"),
    }
}

fn rows(engine: &StorageQueryEngine, sql: &str) -> Vec<Vec<Value>> {
    extract_rows(engine.execute(sql).unwrap())
}

fn sort_rows(mut v: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    v.sort_by_cached_key(|row| format!("{row:?}"));
    v
}

/// A2: 4-way self join on a CTE with distinct per-reference filters must
/// not change row content vs the legacy `Owned(kept)` deep-copy path.
#[test]
fn cte_n_way_self_join_with_distinct_filters_matches_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());

    engine
        .execute(
            "CREATE TABLE seed ( \
                cust INT NOT NULL, \
                sale CHAR(1) NOT NULL, \
                dyear INT NOT NULL, \
                amt INT NOT NULL \
            )",
        )
        .unwrap();
    // 6 customers × 4 (sale, dyear) combinations = 24 rows.
    for cust in 1..=6 {
        for (sale, year) in [("s", 2001), ("s", 2002), ("w", 2001), ("w", 2002)] {
            engine
                .execute(&format!(
                    "INSERT INTO seed VALUES ({cust}, '{sale}', {year}, {})",
                    cust * 10 + year,
                ))
                .unwrap();
        }
    }

    let actual = sort_rows(rows(
        &engine,
        "WITH yt AS (SELECT cust, sale, dyear, amt FROM seed) \
         SELECT t1.cust, t1.amt, t2.amt, t3.amt, t4.amt \
         FROM yt t1, yt t2, yt t3, yt t4 \
         WHERE t1.cust = t2.cust AND t1.cust = t3.cust AND t1.cust = t4.cust \
           AND t1.sale = 's' AND t1.dyear = 2001 \
           AND t2.sale = 's' AND t2.dyear = 2002 \
           AND t3.sale = 'w' AND t3.dyear = 2001 \
           AND t4.sale = 'w' AND t4.dyear = 2002",
    ));

    // Each customer contributes exactly one row: (cust, cust*10+2001,
    // cust*10+2002, cust*10+2001, cust*10+2002).
    let expected: Vec<Vec<Value>> = (1..=6)
        .map(|c| {
            vec![
                Value::Int(c),
                Value::Int(c * 10 + 2001),
                Value::Int(c * 10 + 2002),
                Value::Int(c * 10 + 2001),
                Value::Int(c * 10 + 2002),
            ]
        })
        .collect();
    assert_eq!(
        actual, expected,
        "selection-based pushdown must preserve row content across 4 references"
    );
}

/// B: hash-build cache hit/miss paths must agree. We force a CTE self-join
/// that exercises the cache (right side = CTE-backed, simple-column key)
/// and compare against an Owned-rows baseline (right side = a regular
/// subquery whose rows aren't `SharedCte`).
#[test]
fn cte_self_join_with_hash_build_cache_matches_owned_path() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE base (k INT NOT NULL, v INT NOT NULL)")
        .unwrap();
    for k in 1..=20 {
        engine
            .execute(&format!("INSERT INTO base VALUES ({k}, {})", k * 7))
            .unwrap();
    }

    // CTE-backed self join: cache participates (cte_handle Some, simple
    // column key, Inner join).
    let cached = sort_rows(rows(
        &engine,
        "WITH c AS (SELECT k, v FROM base) \
         SELECT a.k, a.v, b.v FROM c a, c b WHERE a.k = b.k AND a.k <= 5",
    ));

    // Same join via inline derived tables (rows materialised as `Owned`):
    // the hash join goes through the original local-build path. Used as
    // an oracle.
    let oracle = sort_rows(rows(
        &engine,
        "SELECT a.k, a.v, b.v \
         FROM (SELECT k, v FROM base) a, (SELECT k, v FROM base) b \
         WHERE a.k = b.k AND a.k <= 5",
    ));

    assert_eq!(
        cached, oracle,
        "cross-reference shared hash build must produce the same rows as the local-build path"
    );
}

/// B: cache key uses column *positions*, so two references with different
/// aliases must hit the same cache slot. Re-runs the same SQL inside one
/// engine session twice (sharing the registry's CteStore) and asserts row
/// content stability — the second invocation hits the cache built by the
/// first within its statement, but a fresh statement gets a fresh registry
/// so this also exercises the from-scratch path. Both must agree.
#[test]
fn cte_hash_build_cache_repeated_invocation_is_stable() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE t (k INT NOT NULL, v INT NOT NULL)")
        .unwrap();
    for k in 1..=12 {
        engine
            .execute(&format!("INSERT INTO t VALUES ({k}, {k})"))
            .unwrap();
    }
    let q = "WITH c AS (SELECT k, v FROM t) \
             SELECT a.k FROM c a, c b, c d \
             WHERE a.k = b.k AND a.k = d.k AND a.v >= 4";
    let first = sort_rows(rows(&engine, q));
    let second = sort_rows(rows(&engine, q));
    assert_eq!(
        first, second,
        "repeated invocations must be deterministic under the shared hash-build cache"
    );
    assert!(
        !first.is_empty(),
        "expected at least one matching row; got empty"
    );
}

/// T2-1 gate: a CTE referenced exactly once (`consumer_count == 1`) must not
/// engage the cross-reference build cache — the shared full-store build never
/// amortises with a single consumer. Joining the CTE once against a base table
/// drives the `consumer_count > 1` false branch; the result must still be
/// correct via the ordinary local-build hash join.
#[test]
fn single_consumer_cte_join_skips_cache_and_matches_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE base (k INT NOT NULL, v INT NOT NULL)")
        .unwrap();
    engine
        .execute("CREATE TABLE dim (k INT NOT NULL, label INT NOT NULL)")
        .unwrap();
    for k in 1..=10 {
        engine
            .execute(&format!("INSERT INTO base VALUES ({k}, {})", k * 3))
            .unwrap();
        if k % 2 == 0 {
            engine
                .execute(&format!("INSERT INTO dim VALUES ({k}, {})", k + 100))
                .unwrap();
        }
    }

    // `c` is referenced once → consumer_count == 1 → cache gate is closed.
    let actual = sort_rows(rows(
        &engine,
        "WITH c AS (SELECT k, v FROM base) \
         SELECT c.k, c.v, dim.label FROM c, dim WHERE c.k = dim.k",
    ));
    // Oracle: the same join with `c` inlined as a derived table (always Owned,
    // never CTE-backed, so the cache is structurally impossible).
    let oracle = sort_rows(rows(
        &engine,
        "SELECT c.k, c.v, dim.label \
         FROM (SELECT k, v FROM base) c, dim WHERE c.k = dim.k",
    ));
    assert_eq!(
        actual, oracle,
        "single-consumer CTE join must match the cache-free oracle"
    );
    assert_eq!(actual.len(), 5, "expected 5 even-keyed matches");
}

#[test]
fn sibling_cte_workers_preserve_prepared_join_parameters_on_rebind() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::default();
    for sql in [
        "CREATE TABLE labels(kind VARCHAR(16),obj VARCHAR(16),tag INT)",
        "CREATE TABLE items(id INT PRIMARY KEY,org INT,source_id VARCHAR(16),obj VARCHAR(16))",
        "INSERT INTO labels VALUES ('item','a',10),('item','b',94),('source','s',10),('item','a',94)",
        "INSERT INTO items VALUES (1,1,'s','a'),(2,1,'s','b'),(3,1,'s','c'),(4,2,'u','a')",
        "PREPARE p FROM 'WITH src AS (
            SELECT kind,obj,MAX(tag) AS t FROM labels GROUP BY kind,obj
         ), a AS (
            SELECT i.id FROM src JOIN items i ON i.org=? AND i.obj=src.obj WHERE src.kind=''item''
         ), b AS (
            SELECT obj FROM src WHERE kind=''source''
         ), m AS (
            SELECT id FROM a UNION ALL SELECT i.id FROM b JOIN items i ON i.source_id=b.obj
            LEFT JOIN a ON a.id=i.id WHERE a.id IS NULL
         ) SELECT id FROM m ORDER BY id'",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    for (org, expected) in [("1", 3), ("2", 4), ("NULL", 3), ("2", 4)] {
        engine
            .execute_with_session(&mut session, &format!("SET @org={org}"))
            .unwrap();
        let rows = extract_rows(
            engine
                .execute_with_session(&mut session, "EXECUTE p USING @org")
                .unwrap()
                .materialize()
                .unwrap(),
        );
        assert_eq!(
            rows.iter()
                .map(|r| r[0].to_display_string())
                .collect::<Vec<_>>(),
            (1..=expected).map(|i| i.to_string()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn cte_case_unsigned_min_survives_join_materialization() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE lab(k VARCHAR(16),tag BIGINT UNSIGNED)",
        "CREATE TABLE objects(id INT PRIMARY KEY,k VARCHAR(16))",
        "INSERT INTO lab VALUES ('a',10),('a',94),('b',94),('c',NULL)",
        "INSERT INTO objects VALUES (1,'a'),(2,'b'),(3,'c')",
    ] {
        engine.execute(sql).unwrap();
    }
    let result = rows(
        &engine,
        "WITH tags AS (
        SELECT k,CASE WHEN MAX(tag=10)=1 THEN 10 ELSE MIN(tag) END AS tag FROM lab GROUP BY k
    ), scope AS (
        SELECT tags.tag, objects.id FROM tags JOIN objects ON tags.k=objects.k
    ) SELECT id,tag FROM scope ORDER BY id",
    );
    assert_eq!(result.len(), 3);
    assert_eq!(result[0][1].to_display_string(), "10");
    assert_eq!(result[1][1].to_display_string(), "94");
    assert_eq!(result[2][1], Value::Null);
}

#[test]
fn union_cte_validates_only_published_names() {
    let _guard = test_env_lock();
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for mode in ["on", "off"] {
        with_test_env(&[("WB_CTE_UNION_BRANCH_PARALLEL", Some(mode))], || {
            for sql in [
                "WITH t AS (SELECT 1 AS id,1 AS a,1 AS b UNION ALL SELECT 2,0,0) SELECT * FROM t ORDER BY id",
                "WITH t(id,a,b) AS (SELECT 1,1,1 UNION ALL SELECT 2,0,0) SELECT * FROM t ORDER BY id",
                "WITH t AS (SELECT 1 AS id,1 AS a,1 AS b UNION ALL SELECT 2,0 AS v,0 AS v) SELECT id,MAX(a),MAX(b) FROM t GROUP BY id ORDER BY id",
            ] {
                assert_eq!(rows(&engine,sql),vec![
                    vec![Value::Int(1),Value::Int(1),Value::Int(1)],
                    vec![Value::Int(2),Value::Int(0),Value::Int(0)]],"{mode} {sql}");
            }
            for sql in [
                "WITH t AS (SELECT 1 AS x,2 AS X UNION ALL SELECT 1,2) SELECT * FROM t",
                "WITH t(x,X) AS (SELECT 1,2 UNION ALL SELECT 3,4) SELECT * FROM t",
            ] {
                assert_eq!(
                    engine.execute(sql).unwrap_err().code(),
                    1060,
                    "{mode} {sql}"
                );
            }
        });
    }
}
