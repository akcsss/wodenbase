//! Run with cargo run --release --locked --example json_edit_bench.
//! Measures embedded SQL on stored JSON columns. Seed and result checks are untimed.
use serde_json::{json, Value as Json};
use std::time::Instant;
use wodenbase::engine::{QueryResponse, StorageQueryEngine, Value};

#[cfg(feature = "fast-alloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn query(db: &StorageQueryEngine, sql: &str) -> Value {
    let QueryResponse::ResultSet(mut result) = db.execute(sql).unwrap() else {
        panic!("missing result for {sql}")
    };
    assert_eq!(result.rows.len(), 1);
    result.rows.pop().unwrap().pop().unwrap()
}

fn bench(db: &StorageQueryEngine, id: usize, label: &str, expression: &str, expected: &Json) {
    let sql = format!("SELECT {expression} FROM docs WHERE id={id}");
    let reference = query(db, &sql);
    assert!(matches!(reference, Value::Json(_)), "{sql}");
    assert_eq!(
        serde_json::from_str::<Json>(&reference.to_display_string()).unwrap(),
        *expected,
        "{sql}"
    );
    let mut samples = Vec::new();
    for i in 0..25 {
        let start = Instant::now();
        let result = query(db, &sql);
        let ns = start.elapsed().as_nanos();
        assert_eq!(result, reference, "{sql}");
        if i >= 4 {
            samples.push(ns);
        }
    }
    samples.sort_unstable();
    println!("{label},{id},{},{}", samples[10], samples[19]);
}

fn insert(db: &StorageQueryEngine, id: usize, doc: &Json) {
    db.execute(&format!("INSERT INTO docs VALUES ({id},'{doc}')"))
        .unwrap();
}

fn main() {
    let dir = tempfile::tempdir().unwrap();
    let db = StorageQueryEngine::open(dir.path()).unwrap();
    db.execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON)")
        .unwrap();
    println!("case,size,median_ns,p95_ns");
    for n in [16, 1024, 4096] {
        let obj: Json = (0..n).map(|i| (format!("k{i:05}"), json!(i))).collect();
        let doc = json!({"a":obj,"n":3});
        insert(&db, n, &doc);
        let run = |name: &str, expr: &str, want: &Json| bench(&db, n, name, expr, want);
        let mut changed = doc.clone();
        changed["n"] = json!(42);
        run("set", "JSON_SET(j,'$.n',42)", &changed);
        run("replace_miss", "JSON_REPLACE(j,'$.absent',1)", &doc);
        let mut nested = doc.clone();
        let last = format!("k{:05}", n - 1);
        nested["a"][&last] = json!(42);
        run(
            "replace_last",
            &format!("JSON_REPLACE(j,'$.a.{last}',42)"),
            &nested,
        );
        let mut inserted = doc.clone();
        inserted["a"]["k0000"] = json!(true);
        run("insert", "JSON_INSERT(j,'$.a.k0000',TRUE)", &inserted);
        changed["new"] = json!(true);
        run("set_pair", "JSON_SET(j,'$.new',TRUE,'$.n',42)", &changed);
        let mut removed = doc.clone();
        removed.as_object_mut().unwrap().remove("n");
        run("remove", "JSON_REMOVE(j,'$.n')", &removed);
        for count in [1, 2, 8, 32] {
            let indices = (0..count).map(|k| n - 1 - k % n).collect::<Vec<_>>();
            let paths = indices
                .iter()
                .map(|i| format!("'$.a.k{i:05}'"))
                .collect::<Vec<_>>()
                .join(",");
            let expected = if count == 1 {
                json!(n - 1)
            } else {
                json!(indices)
            };
            run(
                &format!("extract_{count}"),
                &format!("JSON_EXTRACT(j,{paths})"),
                &expected,
            );
        }
    }
    let n = 32768;
    let mut array = json!((0..n).collect::<Vec<_>>());
    insert(&db, n, &array);
    let args = (1..=16)
        .map(|i| format!("'$[last-{}]'", i - 1))
        .collect::<Vec<_>>()
        .join(",");
    bench(
        &db,
        n,
        "array_extract_16",
        &format!("JSON_EXTRACT(j,{args})"),
        &json!((n - 16..n).rev().collect::<Vec<_>>()),
    );
    array.as_array_mut().unwrap().push(json!(42));
    bench(
        &db,
        n,
        "array_append",
        "JSON_ARRAY_APPEND(j,'$',42)",
        &array,
    );
    array.as_array_mut().unwrap().pop();
    array.as_array_mut().unwrap().insert(1, json!(42));
    array.as_array_mut().unwrap().insert(2, json!(43));
    bench(
        &db,
        n,
        "array_insert_pair",
        "JSON_ARRAY_INSERT(j,'$[1]',42,'$[2]',43)",
        &array,
    );
    let n = 1048576;
    let mut padded = json!({"a": 0,"padding":"x".repeat(n)});
    insert(&db, n, &padded);
    bench(&db, n, "pad_miss", "JSON_REPLACE(j,'$.absent',1)", &padded);
    padded["a"] = json!(1);
    bench(&db, n, "pad_set", "JSON_SET(j,'$.a',1)", &padded);
}
