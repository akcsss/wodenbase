//! Wodenbase verification for live comparisons and direct copies.
//! Older servers reject the extra CHECKSUM TABLE option during parsing.
mod schedule;

use super::*;
use schedule::{Job, Queue};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[derive(Default)]
pub(super) struct Stats {
    legacy: AtomicBool,
    tables: AtomicUsize,
    max_workers: AtomicUsize,
}

pub(crate) fn read_all(cfg: &Config, plans: &[diff::Plan]) -> Result<Vec<Vec<Contents>>> {
    let stats = Stats::default();
    let mut budget = cfg.threads;
    let mut remaining: Vec<_> = (0..plans.len()).collect();
    let mut out = vec![vec![]; plans.len()];
    while !remaining.is_empty() {
        let count = remaining.len().min(budget);
        let queue = Queue::new(
            remaining.into_iter().map(|i| Job {
                table: i,
                rows: plans[i].table.rows,
                native: !cfg.client_verify && plans[i].table.native_digest(),
            }),
            budget,
        );
        let work = parallel_limit(cfg, count, vec![(); count], |conn, ()| {
            let mut finished = Vec::new();
            while let Some(lease) = queue.claim(&stats.legacy) {
                let i = lease.job.table;
                let plan = &plans[i];
                let result = if lease.job.native {
                    stats.read(conn, plan, lease.degree)
                } else {
                    Ok(None)
                };
                let result = result.and_then(|contents| match contents {
                    Some(actual) => Ok(actual),
                    None => plan.scan(conn, false, 0..plan.count()),
                });
                match result {
                    Ok(rows) => finished.push((i, Some(rows))),
                    Err(err) if budget > 1 && memory_pressure(&err) => finished.push((i, None)),
                    Err(err) => return Err(err.context(format!("verifying {}", plan.table.name))),
                }
                lease.finish();
            }
            Ok(finished)
        })?;
        remaining = vec![];
        for (i, result) in work.into_iter().flatten() {
            match result {
                Some(rows) => out[i] = rows,
                None => remaining.push(i),
            }
        }
        if !remaining.is_empty() {
            budget = (budget / 2).max(1);
            eprintln!(
                "server memory pressure (1037): retrying {} read-only scans with {budget} workers",
                remaining.len()
            );
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
    stats.report(plans.len());
    Ok(out)
}

fn parse_hash(text: &str) -> Result<u128> {
    ensure!(
        text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid WB_DIGEST_V1 result"
    );
    Ok(u128::from_str_radix(text, 16)?)
}

impl Stats {
    pub(super) fn read(
        &self,
        c: &mut Conn,
        plan: &diff::Plan,
        degree: usize,
    ) -> Result<Option<Vec<Contents>>> {
        let db = &plan.target_db;
        let t = &plan.table;
        if self.legacy.load(Relaxed) {
            return Ok(None);
        }
        let mut sql = format!(
            "CHECKSUM TABLE {}.{} WB_DIGEST_V1",
            ident(db),
            ident(&t.name)
        );
        if let Some(ranges) = &plan.ranges {
            sql.push_str(&ranges.suffix());
        }
        // Each verification connection is private and discarded after the
        // worker finishes. Never change global parallelism.
        let request = || -> mysql::Result<Vec<mysql::Row>> {
            c.query_drop(format!("SET SESSION wb_parallel_degree={degree}"))?;
            c.query(sql)
        };
        let start = Instant::now();
        let rows = match request() {
            Ok(rows) => rows,
            Err(mysql::Error::MySqlError(e))
                if e.code == 1064
                    || e.code == 1193 && e.message.contains("wb_parallel_degree")
                    || e.code == 1235
                        && e.message.contains("malformed CHECKSUM TABLE table list") =>
            {
                if !self.legacy.swap(true, Relaxed) {
                    eprintln!("target lacks WB_DIGEST_V1; using full client readback");
                }
                return Ok(None);
            }
            Err(mysql::Error::MySqlError(e))
                if e.code == 1235 && e.message.starts_with("WB_DIGEST_V1 requires ") =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(c.warnings() == 0, "warnings in WB_DIGEST_V1");
        ensure!(
            rows.len() == plan.count(),
            "unexpected WB_DIGEST_V1 result count"
        );
        let mut bins = Vec::with_capacity(rows.len());
        let mut workers = 0;
        let qualified = format!("{db}.{}", t.name);
        let mut names = vec!["Table", "Rows", "WB_DIGEST_V1", "Workers"];
        if plan.ranges.is_some() {
            names.push("Bucket");
        }
        let mut count = 0u64;
        for (index, row) in rows.into_iter().enumerate() {
            ensure!(
                row.columns_ref()
                    .iter()
                    .map(|col| col.name_str())
                    .eq(names.iter().copied()),
                "unexpected WB_DIGEST_V1 result columns"
            );
            let (table, n, hash, w): (String, u64, String, usize) = if plan.ranges.is_some() {
                let (table, n, hash, w, bucket): (String, u64, String, usize, usize) =
                    mysql::from_row_opt(row)?;
                ensure!(index == bucket, "missing or reordered digest bucket");
                (table, n, hash, w)
            } else {
                mysql::from_row_opt(row)?
            };
            ensure!(
                table == qualified && (1..=degree).contains(&w),
                "unexpected WB_DIGEST_V1 table or worker count"
            );
            workers = workers.max(w);
            count = count.checked_add(n).context("row count overflow")?;
            bins.push((n, parse_hash(&hash)?));
        }
        if degree > 1 {
            eprintln!(
                "digest {db}.{}: {count} rows, {workers} workers, {:.6}s",
                t.name,
                start.elapsed().as_secs_f64()
            );
        }
        self.tables.fetch_add(1, Relaxed);
        self.max_workers.fetch_max(workers, Relaxed);
        Ok(Some(bins))
    }

    pub(super) fn report(&self, count: usize) {
        let tables = self.tables.load(Relaxed);
        eprintln!("verification: WB_DIGEST_V1={tables} tables, max workers per table={}, client readback={} tables",
            self.max_workers.load(Relaxed), count - tables);
    }
}

#[test]
fn exact_digest_encoding() {
    assert_eq!(parse_hash(&"f".repeat(32)).unwrap(), u128::MAX);
    assert_eq!(parse_hash(&"0".repeat(32)).unwrap(), 0);
    for s in [
        "0",
        &"f".repeat(33),
        &format!("+{}", "0".repeat(31)),
        &"X".repeat(32),
    ] {
        assert!(parse_hash(s).is_err());
    }
}
