//! Read-only probe for the fixed wr_100m benchmark. No output files or DDL.
//! Run against a disposable loopback MySQL instance with a frozen source.
use anyhow::{ensure, Context, Result};
use mysql::{prelude::Queryable, Conn, OptsBuilder, SslOpts};
use serde::Deserialize;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

#[derive(Deserialize)]
struct Reference {
    version: u32,
    database: String,
    tables: Vec<Table>,
    parts: Vec<Part>,
}
#[derive(Deserialize)]
struct Table {
    name: String,
    rows: u64,
}
#[derive(Deserialize)]
struct Part {
    table: usize,
    rows: u64,
    digest: u128,
}

const TABLES: usize = 10;
const WORKERS: usize = 8;
const ROWS: u64 = 10_000_000;
const CHUNK: u64 = 250_000;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let port = args.next().context("expected local MySQL port")?.parse()?;
    let path = args
        .next()
        .context("expected path to wr_100m/manifest.json")?;
    let m: Reference = serde_json::from_slice(&std::fs::read(path)?)?;
    ensure!(m.version == 3, "unsupported manifest version {}", m.version);
    ensure!(
        m.database == "wr_100m" && m.tables.len() == TABLES,
        "use the 100M fixture"
    );
    for (i, t) in m.tables.iter().enumerate() {
        ensure!(
            t.name == format!("sb{i}") && t.rows == ROWS,
            "unexpected fixture table"
        );
    }
    let mut reference = [(0u64, 0u128); TABLES];
    for part in m.parts {
        let slot = reference.get_mut(part.table).context("unknown table")?;
        slot.0 += part.rows;
        slot.1 = slot.1.wrapping_add(part.digest);
    }
    ensure!(
        reference.iter().all(|s| s.0 == ROWS),
        "invalid fixture row count"
    );
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some("127.0.0.1"))
        .tcp_port(port)
        .prefer_socket(false)
        .user(Some("root"))
        .pass(std::env::var("WR_MYSQL_PASSWORD").ok())
        .ssl_opts(Some(
            SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
        ));
    let next = AtomicUsize::new(0);
    let start = Instant::now();
    let results = std::thread::scope(|scope| -> Result<Vec<_>> {
        let mut handles = vec![];
        for _ in 0..WORKERS {
            handles.push(scope.spawn(|| -> Result<_> {
                let mut c = Conn::new(opts.clone())?;
                c.query_drop("SET NAMES utf8mb4")?;
                c.query_drop("SET SESSION time_zone = '+00:00'")?;
                c.query_drop("SET SESSION sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'")?;
                let mut got = [(0u64, 0u128); TABLES];
                loop {
                    let task = next.fetch_add(1, Ordering::Relaxed);
                    let i = task % TABLES;
                    let lo = 1 + (task / TABLES) as u64 * CHUNK;
                    if lo > ROWS {
                        break;
                    }
                    let hi = if lo + CHUNK > ROWS {
                        String::new()
                    } else {
                        format!(" AND `id`<{}", lo + CHUNK)
                    };
                    let stmt = format!(
                        "SELECT `id`,`k`,`c`,`pad` FROM `wr_100m`.`sb{i}` WHERE `id`>={lo}{hi}"
                    );
                    let mut result = c.query_iter(stmt)?;
                    while let Some(hash) = result.next_text_packet(xxhash_rust::xxh3::xxh3_128) {
                        got[i].0 += 1;
                        got[i].1 = got[i].1.wrapping_add(hash?);
                    }
                    drop(result);
                    ensure!(c.warnings() == 0, "unexpected server warnings");
                }
                Ok(got)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().map_err(|_| anyhow::anyhow!("worker panicked"))?)
            .collect()
    })?;
    let mut actual = [(0u64, 0u128); TABLES];
    for worker in results {
        for (sum, (n, hash)) in actual.iter_mut().zip(worker) {
            sum.0 += n;
            sum.1 = sum.1.wrapping_add(hash);
        }
    }
    ensure!(actual == reference, "source count or digest mismatch");
    println!(
        "{}",
        serde_json::json!({"seconds":start.elapsed().as_secs_f64(),"rows":ROWS*TABLES as u64,"matched":true})
    );
    Ok(())
}
