//! Live comparison with optional explicit repair. No dump files are read.
//! Compare independent scans first, then fetch only divergent ranges.
mod detail;
mod plan;
pub(crate) mod repair;
mod report;
mod scan;

use super::*;
use report::Report;
use scan::Ranges;
use schema::Table;
use storage::Manifest;

type Contents = (u64, u128);
type Copied<'a> = (&'a Manifest, &'a [Contents]);

#[derive(Debug)]
pub struct Mismatch;

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "live comparison detected differences")
    }
}
impl std::error::Error for Mismatch {}

pub(crate) struct Plan {
    pub table: Table,
    source_db: String,
    pub target_db: String,
    key: Vec<usize>,
    pub ranges: Option<Ranges>,
    transferred: Option<Contents>,
}

impl Plan {
    fn select(&self, source: bool) -> String {
        if source {
            self.table
                .select_named(&self.source_db, self.table.file_name())
        } else {
            self.table.select(&self.target_db)
        }
    }

    pub fn count(&self) -> usize {
        self.ranges.as_ref().map_or(1, |r| r.count)
    }
}

fn totals(bins: &[Contents]) -> Result<Contents> {
    let mut total = (0u64, 0u128);
    for &(rows, hash) in bins {
        total.0 = total.0.checked_add(rows).context("row count overflow")?;
        total.1 = total.1.wrapping_add(hash);
    }
    Ok(total)
}

pub fn run(configs: &[Config], copied: Option<&[Copied<'_>]>) -> Result<u64> {
    let started = Instant::now();
    let mut report = Report::new(&configs[0]);
    compare(configs, copied, &mut report)?;
    let summary = report.finish()?;
    eprintln!("live comparison: {} tables, {} ranges, {} dirty, {} missing, {} extra, {} modified, {} fields, {} other differences, {:.6}s",
        summary.tables, summary.ranges, summary.dirty_ranges, summary.missing, summary.extra,
        summary.modified,summary.fields,summary.issues, started.elapsed().as_secs_f64());
    if summary.different() {
        return Err(Mismatch.into());
    }
    Ok(summary.source_rows)
}

fn compare(
    configs: &[Config],
    copied: Option<&[Copied<'_>]>,
    report: &mut Report<'_>,
) -> Result<()> {
    for (db_idx, target) in configs.iter().enumerate() {
        let source = target.source.as_deref().context("missing MySQL endpoint")?;
        let mut a = source
            .connect()
            .context("connecting to MySQL for live comparison")?;
        let mut b = target
            .connect()
            .context("connecting to Wodenbase for live comparison")?;
        let plans = plan::build(
            &mut a,
            &mut b,
            source,
            target,
            copied.map(|g| g[db_idx]),
            report,
        )?;
        let scan = Instant::now();
        let (left, right) = std::thread::scope(|scope| -> Result<_> {
            let mysql = scope.spawn(|| scan::source(source, &plans));
            let wb = load::digest::read_all(target, &plans);
            let mysql = mysql
                .join()
                .map_err(|_| anyhow::anyhow!("source scan panicked"))?;
            Ok((mysql?, wb?))
        })?;
        eprintln!(
            "live scan {}: {:.6}s",
            source.database,
            scan.elapsed().as_secs_f64()
        );
        for ((plan, src), dst) in plans.iter().zip(left).zip(right) {
            ensure!(
                src.len() == plan.count() && dst.len() == plan.count(),
                "incomplete comparison"
            );
            let original = totals(&src)?;
            report.scanned(original.0, totals(&dst)?.0, src.len())?;
            if src == dst {
                if plan.transferred.is_some_and(|n| n != original) {
                    report.issue(
                        &plan.source_db,
                        plan.table.file_name(),
                        "CHANGED_SINCE_COPY",
                    )?;
                }
                continue;
            }
            let detail = Instant::now();
            let mut dirty = 0;
            for (i, (x, y)) in src.iter().zip(&dst).enumerate() {
                if x == y {
                    continue;
                }
                dirty += 1;
                detail::compare(&mut a, &mut b, plan, i, *x, *y, report).with_context(|| {
                    format!(
                        "comparing {}.{} range {i}",
                        plan.source_db,
                        plan.table.file_name()
                    )
                })?;
            }
            report.summary.dirty_ranges += dirty;
            eprintln!(
                "diff {}.{}: {dirty}/{} ranges, {:.6}s",
                plan.source_db,
                plan.table.file_name(),
                src.len(),
                detail.elapsed().as_secs_f64()
            );
        }
    }
    Ok(())
}
