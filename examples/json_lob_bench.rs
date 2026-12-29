//! WB_DURABILITY=strict WB_LOB_COMPRESSION=off WB_UNDO_RETENTION_MS=600000 \
//! cargo run --release --locked --example json_lob_bench
//! Append `-- --extended` to compare the 32-byte and multi-edit formats.
//! Use `-- --spill` for longer integer samples and external edit streams.
//! Use `-- --integer` for 1,000 integer updates and buffer access counts.
//! Use `-- --ranges` for scattered edits, large growth and large replacements.
//! Use `-- --two-fields` for the 64 KiB latency and buffer access test.
//! Each case uses a fresh data directory. Keep old versions alive throughout
//! the timed updates so file growth measures new overflow allocations.
use std::{fs, path::Path, time::Instant};
use wodenbase::engine::{QueryResponse, StorageQueryEngine};

#[cfg(feature = "fast-alloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn lob_bytes(root: &Path) -> u64 {
    fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                lob_bytes(&path)
            } else if path.extension().is_some_and(|e| e == "lob") {
                path.metadata().unwrap().len()
            } else {
                0
            }
        })
        .sum()
}

fn letters(len: usize, mut seed: u32) -> String {
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (b'a' + ((seed >> 24) % 26) as u8) as char
        })
        .collect()
}

#[cfg(unix)]
fn thread_cpu_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: the kernel initializes the timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return 0;
    }
    let t = unsafe { time.assume_init() };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

#[cfg(not(unix))]
fn thread_cpu_ns() -> u64 {
    0
}

fn run(kib: usize, case: &str, updates: u32) {
    let dir = tempfile::tempdir().unwrap();
    let engine = StorageQueryEngine::open(dir.path()).unwrap();
    let db = engine.db_handle();
    let pad = letters(kib * 1024, 42);
    let initial_n = match case {
        "replace40k" => format!("'{}'", letters(40 * 1024, 0)),
        "replace96k" => format!("'{}'", letters(96 * 1024, 0)),
        "replace256k" => format!("'{}'", letters(256 * 1024, 0)),
        _ => "0".to_owned(),
    };
    engine
        .execute("CREATE TABLE docs(id INT PRIMARY KEY, j JSON)")
        .unwrap();
    engine
        .execute(&format!(
            "INSERT INTO docs VALUES(1,JSON_OBJECT('n',{initial_n},'pad','{pad}'))"
        ))
        .unwrap();
    db.checkpoint().unwrap();
    let initial = lob_bytes(dir.path());
    assert!(initial >= pad.len() as u64);
    let before = db.storage_status();
    let mut times = Vec::new();
    let mut cpu = Vec::new();
    let focus = case == "two-fields";
    let mut expected = String::new();
    let mut tail = String::new();
    for i in 1..=updates {
        let (func, token) = match case {
            "set" | "integer1000" => ("JSON_SET", i.to_string()),
            "resize" => (
                "JSON_REPLACE",
                format!("'{}'", "x".repeat(if i % 2 == 1 { 10 } else { 2 })),
            ),
            "replace96" | "fallback" => (
                "JSON_SET",
                format!("'{}'", (if i % 2 == 1 { "a" } else { "b" }).repeat(96)),
            ),
            "wide4k" => ("JSON_REPLACE", format!("'{}'", letters(4096, i))),
            "multi4k" => {
                let n = if i % 2 == 1 { 1024 } else { 3072 };
                tail = letters(4096 - n, i + 100);
                ("JSON_SET", format!("'{}'", letters(n, i)))
            }
            "over16k" => ("JSON_SET", format!("'{}'", letters(16384, i))),
            "multi24k" | "two-fields" => {
                let n = if i % 2 == 1 { 8192 } else { 16384 };
                tail = letters(24576 - n, i + 100);
                ("JSON_SET", format!("'{}'", letters(n, i)))
            }
            "multi96k" => {
                let n = if i % 2 == 1 { 32768 } else { 65536 };
                tail = letters(98304 - n, i + 100);
                ("JSON_SET", format!("'{}'", letters(n, i)))
            }
            "replace40k" => ("JSON_REPLACE", format!("'{}'", letters(40 * 1024, i))),
            "replace96k" => ("JSON_REPLACE", format!("'{}'", letters(96 * 1024, i))),
            "replace256k" => ("JSON_REPLACE", format!("'{}'", letters(256 * 1024, i))),
            "over64k" => ("JSON_SET", format!("'{}'", letters(65536, i))),
            _ => unreachable!(),
        };
        expected = token.trim_matches('\'').to_owned();
        let more = if tail.is_empty() {
            String::new()
        } else {
            format!(",'$.tail','{tail}'")
        };
        let sql = format!("UPDATE docs SET j={func}(j,'$.n',{token}{more}) WHERE id=1");
        let cpu_start = focus.then(thread_cpu_ns);
        let start = Instant::now();
        engine.execute(&sql).unwrap();
        times.push(start.elapsed().as_micros());
        if let Some(t) = cpu_start {
            cpu.push(thread_cpu_ns().saturating_sub(t));
        }
    }
    let after = db.storage_status();
    times.sort_unstable();
    db.checkpoint().unwrap();
    let flushed = db.storage_status();
    let growth = lob_bytes(dir.path()) - initial;
    let QueryResponse::ResultSet(rs) = engine.execute(
        "SELECT JSON_UNQUOTE(JSON_EXTRACT(j,'$.n')),JSON_UNQUOTE(JSON_EXTRACT(j,'$.pad')),JSON_UNQUOTE(JSON_EXTRACT(j,'$.tail')) FROM docs WHERE id=1"
    ).unwrap() else { panic!("missing result") };
    assert_eq!(rs.rows[0][0].to_display_string(), expected);
    assert!(rs.rows[0][1].to_display_string() == pad);
    if !tail.is_empty() {
        assert_eq!(rs.rows[0][2].to_display_string(), tail);
    }
    if focus {
        cpu.sort_unstable();
        let mid = times.len() / 2;
        let accesses =
            after.buffer_hits + after.buffer_misses - before.buffer_hits - before.buffer_misses;
        assert_eq!(
            after.dml_lob_chains_reused - before.dml_lob_chains_reused,
            u64::from(updates)
        );
        println!(
            "{kib},{},{updates},{},{},{:.3},{},{},{}",
            before.durability,
            (times[mid - 1] + times[mid]) as f64 / 2.0,
            times[times.len() * 95 / 100 - 1],
            (cpu[mid - 1] + cpu[mid]) as f64 / 2000.0,
            accesses,
            growth / 16384,
            after.wal_physical_write_bytes - before.wal_physical_write_bytes
        );
        return;
    }
    if case == "integer1000" {
        let accesses =
            after.buffer_hits + after.buffer_misses - before.buffer_hits - before.buffer_misses;
        assert_eq!(
            after.dml_lob_chains_reused - before.dml_lob_chains_reused,
            u64::from(updates)
        );
        assert_eq!(growth, 0);
        println!(
            "{kib},{},{updates},{},{},{},{}",
            before.durability,
            (times[times.len() / 2 - 1] + times[times.len() / 2]) as f64 / 2.0,
            times[times.len() * 95 / 100 - 1],
            accesses,
            after.wal_physical_write_bytes - before.wal_physical_write_bytes
        );
        return;
    }
    println!(
        "{case},{kib},{},{},{},{},{},{},{},{},{},{}",
        before.durability,
        times.len(),
        (times[times.len() / 2 - 1] + times[times.len() / 2]) as f64 / 2.0,
        after.dml_lob_chains_reused - before.dml_lob_chains_reused,
        after.dml_lob_chains_externalized - before.dml_lob_chains_externalized,
        growth / 16384,
        after.wal_other_page_payload_bytes - before.wal_other_page_payload_bytes,
        after.wal_physical_write_bytes - before.wal_physical_write_bytes,
        after.buffer_pool_dirty_pages,
        flushed.buffer_pool_write_ios - before.buffer_pool_write_ios
    );
}

fn main() {
    if std::env::args().any(|arg| arg == "--two-fields") {
        println!("pad_kib,durability,updates,median_us,p95_us,median_thread_cpu_us,buffer_accesses,lob_growth_pages,wal_physical_bytes");
        run(64, "two-fields", 400);
        return;
    }
    if std::env::args().any(|arg| arg == "--integer") {
        println!("pad_kib,durability,updates,median_us,p95_us,buffer_accesses,wal_physical_bytes");
        run(1024, "integer1000", 1000);
        return;
    }
    println!("case,pad_kib,durability,updates,median_us,reused,allocated,lob_growth_pages,wal_other_page_bytes,wal_physical_bytes,dirty_pages,buffer_page_writes");
    if std::env::args().any(|arg| arg == "--ranges") {
        for (pad, case, n) in [
            (64, "multi24k", 100),
            (24, "replace40k", 48),
            (64, "over64k", 48),
            (64, "replace96k", 32),
            (256, "multi96k", 32),
            (1024, "over64k", 32),
            (1024, "replace256k", 24),
            (4, "replace96k", 24),
            (1024, "set", 96),
            (1024, "over16k", 32),
        ] {
            run(pad, case, n);
        }
        return;
    }
    let spill = std::env::args().any(|arg| arg == "--spill");
    let cases: &[&str] = if spill {
        &["set", "wide4k", "over16k", "multi24k", "over64k"]
    } else if std::env::args().any(|arg| arg == "--extended") {
        &["set", "replace96", "wide4k", "multi4k", "over16k"]
    } else {
        &["set", "resize", "fallback"]
    };
    for kib in [64, 256, 1024] {
        for case in cases {
            run(kib, case, if spill && *case == "set" { 96 } else { 12 });
        }
    }
}
