//! WB_VECTORIZED=off cargo run --release --locked --example json_read_bench
//! SQL cases include execution and materialization. MVI cases measure
//! TableSchema::index_keys on the same already encoded JSON row each time.
use std::time::Instant;
use wodenbase::engine::{QueryResponse, StorageQueryEngine, Value};

#[cfg(feature = "fast-alloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn query(db: &StorageQueryEngine, sql: &str) -> Value {
    let QueryResponse::ResultSet(mut rs) = db.execute(sql).unwrap() else {
        panic!("missing result for {sql}");
    };
    assert_eq!(rs.rows.len(), 1);
    rs.rows.pop().unwrap().pop().unwrap()
}

fn measure<T: PartialEq>(name: &str, n: usize, mut run: impl FnMut() -> T) -> T {
    let expected = run();
    let mut samples = vec![];
    for i in 0..25 {
        let start = Instant::now();
        let actual = run();
        let ns = start.elapsed().as_nanos();
        assert!(actual == expected, "{name} result changed");
        if i >= 4 {
            samples.push(ns);
        }
    }
    samples.sort_unstable();
    println!("{name},{n},{},{}", samples[10], samples[19]);
    expected
}

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let db = StorageQueryEngine::open(dir.path()).unwrap();
    db.execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON, txt LONGTEXT)")
        .unwrap();
    for (table, ty) in [
        ("ints", "UNSIGNED"),
        ("chars", "CHAR(12)"),
        ("decimals", "DECIMAL(20,2)"),
    ] {
        db.execute(&format!(
            "CREATE TABLE {table}(j JSON, KEY mx ((CAST(j AS {ty} ARRAY))))"
        ))
        .unwrap();
    }
    println!("case,size,median_ns,p95_ns");
    for n in [16, 1024, 4096] {
        let keys = (0..n).map(|i| format!(r#""k{i:05}""#)).collect::<Vec<_>>();
        let obj = keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("{k}:{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let doc = format!(r#"{{"obj":{{{obj}}},"flag":1}}"#);
        db.execute(&format!("INSERT INTO docs VALUES({n},'{doc}','{doc}')"))
            .unwrap();
        for (name, expr, expected) in [
            (
                "keys",
                "JSON_KEYS(j,'$.obj')",
                format!("[{}]", keys.join(", ")),
            ),
            ("free_json", "JSON_STORAGE_FREE(j)", "0".into()),
            ("free_text", "JSON_STORAGE_FREE(txt)", "0".into()),
        ] {
            let sql = format!("SELECT {expr} FROM docs WHERE id={n}");
            let actual = measure(name, n, || query(&db, &sql));
            assert_eq!(actual.to_display_string(), expected);
        }
        let a = (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(",");
        let row = [query(&db, &format!("SELECT CAST('[{a}]' AS JSON)"))];
        for table in ["ints", "chars", "decimals"] {
            let schema = db.db_handle().table(table).unwrap();
            let index = schema.indexes.iter().find(|idx| idx.name == "mx").unwrap();
            let result = measure(&format!("mvi_{table}"), n, || {
                schema.index_keys(index, &row).unwrap()
            });
            assert_eq!(result.len(), n);
        }
        for (name, num, depth) in [
            ("plain", "18446744073709551615", 0),
            ("wide", "18446744073709551616", 0),
            ("deep_plain", "18446744073709551615", 48),
            ("deep_wide", "18446744073709551616", 48),
        ] {
            let payload = format!("{}[{num},{a}]{}", "[".repeat(depth), "]".repeat(depth));
            db.execute(&format!("UPDATE docs SET txt='{payload}' WHERE id={n}"))
                .unwrap();
            let sql = format!("SELECT CAST(txt AS JSON) FROM docs WHERE id={n}");
            let result = measure(name, n, || query(&db, &sql));
            assert_eq!(result.to_display_string().replace(' ', ""), payload);
        }
    }
    let n = 1 << 20;
    db.execute(&format!(
        "INSERT INTO docs VALUES({n},JSON_OBJECT('o',JSON_OBJECT('k',REPEAT('x',{n}))),NULL)"
    ))
    .unwrap();
    for (name, expr, expected) in [
        ("padded_keys", "JSON_KEYS(j,'$.o')", r#"["k"]"#),
        ("padded_free", "JSON_STORAGE_FREE(j)", "0"),
    ] {
        let sql = format!("SELECT {expr} FROM docs WHERE id={n}");
        let result = measure(name, n, || query(&db, &sql));
        assert_eq!(result.to_display_string(), expected);
    }
}
