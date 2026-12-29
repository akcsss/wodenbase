//! Offline MySQL -> Wodenbase transfer. Only metadata survives a table
//! transfer. The target pulls blocks from a live MySQL result set.
mod batch;
mod local;
use super::*;
pub use batch::{Batch, Limits, Progress};
use schema::Table;
use std::collections::{BTreeMap, HashSet, VecDeque};
use storage::Manifest;

pub fn plan(configs: &[Config]) -> Result<Vec<Manifest>> {
    let limits = configs[0].commit;
    eprintln!(
        "copy commit limits: {} rows, {} bytes (0 disables a limit)",
        limits.rows, limits.bytes
    );
    let mut c = configs[0]
        .source
        .as_ref()
        .context("missing copy source")?
        .connect()
        .context("connecting to MySQL source")?;
    let version = c
        .query_first::<String, _>("SELECT VERSION()")?
        .context("missing source version")?;
    ensure!(
        !version.to_ascii_lowercase().contains("wodenbase"),
        "copy requires a MySQL source"
    );
    let mut group = Vec::new();
    let mut seen = HashSet::new();
    for target in configs {
        let mut cfg = target
            .source
            .as_deref()
            .context("missing copy source")?
            .clone();
        c.query_drop(format!("USE {}", ident(&cfg.database)))?;
        cfg.database = c
            .query_first("SELECT DATABASE()")?
            .context("missing database")?;
        ensure!(
            seen.insert(cfg.database.clone()),
            "duplicate source database {}",
            cfg.database
        );
        let (mut m, estimates) = dump::metadata(&mut c, &cfg)?;
        // Only scheduling and index build decisions use statistics. The
        // verifier compares the exact counts and digests from the stream.
        for (table, estimate) in m.tables.iter_mut().zip(estimates) {
            table.rows = estimate;
        }
        // With no prior dump we must discover row SRIDs before target DDL.
        let mut observed = BTreeMap::new();
        for (i, table) in m.tables.iter().enumerate() {
            for col in table.read_columns().filter(|col| col.spatial()) {
                let name = ident(&col.name);
                let ids: Vec<u32> = c.query(format!(
                    "SELECT DISTINCT ST_SRID({name}) FROM {} WHERE {name} IS NOT NULL",
                    ident(&table.name)
                ))?;
                ensure!(
                    c.warnings() == 0,
                    "warnings reading SRIDs for {}",
                    table.name
                );
                observed
                    .entry(i)
                    .or_insert_with(spatial::Ids::new)
                    .extend(ids);
            }
        }
        m.spatial = spatial::capture(&mut c, &m, &cfg, observed)?;
        eprintln!(
            "copy: {} ({} tables), {} workers",
            cfg.database,
            m.tables.len(),
            cfg.threads
        );
        group.push(m);
    }
    Ok(group)
}

fn can_stream(t: &Table) -> bool {
    !t.columns.is_empty()
        && t.json_paths.is_empty()
        && !t.has_domains()
        && !t.columns.iter().any(|col| col.spatial() || col.hex_input())
}

pub const MAX_LARGE_TABLES: usize = 2;
pub const LARGE_ROWS: u64 = 250_000;

// A writer owns a table across all of its commits. Reserve only the first few
// writers for large tables so that a fast small-table worker cannot start
// another large transaction while both big transfers are still running.
pub struct Schedule {
    pub workers: usize,
    large_workers: usize,
    large: VecDeque<(usize, usize)>,
    small: VecDeque<usize>,
}

impl Schedule {
    fn new(
        group: Vec<usize>,
        threads: usize,
        databases: usize,
        stats: impl Fn(usize) -> (u64, bool),
    ) -> Self {
        let mut small = VecDeque::new();
        let mut large = VecDeque::new();
        let mut total = 0u128;
        for i in group {
            let (rows, splittable) = stats(i);
            total += u128::from(rows);
            if rows >= LARGE_ROWS {
                large.push_back((i, rows, splittable));
            } else {
                small.push_back(i);
            }
        }
        assert!(threads > 0 && (1..=MAX_LARGE_TABLES).contains(&databases));
        let reserve_small = usize::from(!small.is_empty() && threads > 1);
        let large_workers = large
            .len()
            .min(MAX_LARGE_TABLES / databases)
            .min(threads - reserve_small);
        let extra_budget = threads.saturating_sub(large_workers + reserve_small);
        let mut extra = 0;
        let large = large
            .into_iter()
            .map(|(i, rows, splittable)| {
                // Retain proportional splitting for dominant tables, but use
                // at most two readers per table. One is already in the budget.
                let split = splittable
                    && u128::from(rows) * threads as u128 >= 2 * total
                    && (extra < extra_budget || extra == large_workers);
                if split {
                    extra = (extra + 1).min(large_workers);
                }
                (i, 1 + usize::from(split))
            })
            .collect();
        let workers = (threads - extra).min(large_workers + small.len());
        Self {
            workers,
            large_workers,
            large,
            small,
        }
    }

    pub fn claim(&mut self, worker: usize) -> Option<(usize, usize)> {
        if worker < self.large_workers {
            if let Some(job) = self.large.pop_front() {
                return Some(job);
            }
        }
        self.small.pop_front().map(|i| (i, 1))
    }
}

pub fn schedule(
    m: &Manifest,
    group: Vec<usize>,
    threads: usize,
    slots: usize,
    local: bool,
) -> Schedule {
    let plan = Schedule::new(group, threads, slots, |i| {
        let t = &m.tables[i];
        (t.rows, local && t.split_key.is_some() && can_stream(t))
    });
    eprintln!(
        "copy {}: {} large tables (at most {} concurrent), {} smaller tables, {} writers",
        m.database,
        plan.large.len(),
        plan.large_workers,
        plan.small.len(),
        plan.workers
    );
    plan
}

pub fn table(
    target: &mut Conn,
    cfg: &Config,
    m: &Manifest,
    t: &Table,
    local: bool,
    readers: usize,
    failed: &AtomicBool,
) -> Result<(u64, u128)> {
    let mut source = cfg.connect()?;
    let mut original = t.clone();
    original.name = t.file_name().to_owned();
    let query = original.select(m.source_database.as_deref().unwrap_or(&m.database));
    let name = format!("{}.{}", m.database, t.name);
    let mut progress = Progress::new(&name, cfg.commit);
    let contents = if local && can_stream(t) {
        let mut reader_cfg = cfg.clone();
        reader_cfg.threads = readers;
        let filters = if readers > 1 {
            dump::filters(&mut source, &reader_cfg, &original)?
        } else {
            vec![]
        };
        let sql = load::infile_sql(t, Some(readers.clamp(2, 16)), false);
        local::transfer(
            target,
            &sql,
            &mut progress,
            failed,
            local::Source {
                conn: source,
                cfg: &reader_cfg,
                table: &original,
                query: &query,
                filters,
            },
        )
    } else {
        data::insert_stream(target, t, &mut source, &query, &mut progress, failed)
    }
    .with_context(|| {
        format!(
            "{name} confirmed batches={}, rows={}; inspect target before retry",
            progress.batches, progress.rows
        )
    })?;
    ensure!(
        contents.0 == progress.rows,
        "read {} rows, committed {} for {name}",
        contents.0,
        progress.rows
    );
    eprintln!("committed {name} ({} rows)", contents.0);
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_tables_can_finish_while_two_large_tables_are_busy() {
        let sizes = [
            36_000_000,
            9_000_000,
            4_000_000,
            LARGE_ROWS,
            LARGE_ROWS - 1,
            5,
            0,
        ];
        let mut plan = Schedule::new((0..sizes.len()).collect(), 8, 1, |i| (sizes[i], i != 1));
        assert_eq!(plan.claim(0), Some((0, 2)));
        assert_eq!(plan.claim(1), Some((1, 1)));
        assert_eq!(plan.claim(2), Some((4, 1)));
        assert_eq!(plan.claim(2), Some((5, 1)));
        assert_eq!(plan.claim(2), Some((6, 1)));
        assert_eq!(plan.claim(2), None);
        assert_eq!(plan.claim(1), Some((2, 1)));
        assert_eq!(plan.claim(0), Some((3, 1)));
    }

    #[test]
    fn schedules_cover_every_table_once_within_the_reader_budget() {
        for slots in 1..=MAX_LARGE_TABLES {
            for threads in [1, 2, 3, 4, 8, 16, 256] {
                for (big, small) in [(0, 0), (0, 10), (1, 0), (1, 10), (5, 0), (12, 50)] {
                    let mut plan = Schedule::new((0..big + small).collect(), threads, slots, |i| {
                        (if i < big { LARGE_ROWS } else { 0 }, true)
                    });
                    assert!(plan.large_workers * slots <= MAX_LARGE_TABLES);
                    if threads > 1 && small > 0 {
                        assert!(plan.workers > plan.large_workers);
                    }
                    let mut seen = Vec::new();
                    let mut splits = 0;
                    for worker in (0..plan.workers).rev() {
                        while let Some((i, readers)) = plan.claim(worker) {
                            assert!((1..=2).contains(&readers));
                            if i >= big {
                                assert_eq!(readers, 1);
                            }
                            splits += readers - 1;
                            seen.push(i);
                        }
                    }
                    assert!(plan.workers + splits.min(plan.large_workers) <= threads);
                    seen.sort_unstable();
                    assert_eq!(seen, (0..big + small).collect::<Vec<_>>());
                }
            }
        }
    }
}
