use super::*;
use clap::ValueEnum;
use serde::Deserialize;

#[derive(Default, PartialEq, clap::Args)]
#[command(next_help_heading = "SQL comparison")]
#[group(skip)]
pub struct Args {
    /// Workload source. Preview only unless --execute is set.
    #[arg(long)]
    pub from: Option<Source>,
    /// Run selected queries on both servers.
    #[arg(long)]
    pub execute: bool,
    /// UTF-8 input for --from file. Non-query statements and table-free queries are skipped.
    #[arg(long)]
    pub sql_file: Option<PathBuf>,
    /// Local MySQL slow log copy for --from slow-file.
    #[arg(long)]
    pub slow_log_file: Option<PathBuf>,
    /// Write sensitive, executable SQL to a new file during automatic preview.
    #[arg(long)]
    pub export_sql: Option<PathBuf>,
    /// Inclusive RFC3339 start for slow logs.
    #[arg(long)]
    pub since: Option<DateTime<Utc>>,
    /// Exclusive RFC3339 end for slow logs.
    #[arg(long)]
    pub until: Option<DateTime<Utc>>,
    /// Minimum historical query time for slow logs in milliseconds (default 0).
    #[arg(long)]
    pub min_ms: Option<u64>,
    /// Read a sampled statement per digest or individual history events (default digest).
    #[arg(long)]
    pub pfs_mode: Option<PfsMode>,
    /// Order automatic templates by historical cost or frequency (default total-time).
    #[arg(long)]
    pub rank: Option<Rank>,
    /// Maximum number of automatically selected templates (default 20).
    #[arg(long)]
    pub top: Option<usize>,
    /// Distinct statements per template (default 3, fixed at 1 for digest).
    #[arg(long)]
    pub samples_per_template: Option<usize>,
    #[command(flatten)]
    pub(super) tuning: Tuning,
}

#[derive(Clone, Copy, PartialEq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    File,
    SlowFile,
    SlowTable,
    Pfs,
}
impl Source {
    pub fn online(self) -> bool {
        matches!(self, Self::SlowTable | Self::Pfs)
    }
}

#[derive(Clone, Copy, PartialEq, ValueEnum, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum PfsMode {
    #[default]
    Digest,
    HistoryLong,
}

#[derive(Clone, Copy, PartialEq, ValueEnum, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Rank {
    #[default]
    TotalTime,
    Count,
    MaxTime,
}

#[derive(Default, Deserialize, PartialEq, clap::Args)]
#[group(skip)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Tuning {
    /// Warmup pairs per sample, from 0 to 20 (default 2).
    #[arg(long)]
    warmup: Option<usize>,
    /// Measured pairs per sample, from 1 to 1000 (default 20). Fewer than 20 are exploratory.
    #[arg(long)]
    runs: Option<usize>,
    /// Seed for sampling and paired run order (default 42).
    #[arg(long)]
    seed: Option<u64>,
    /// Maximum candidate queries per second across both endpoints (default 5).
    #[arg(long)]
    max_qps: Option<u32>,
    /// Per-query timeout in milliseconds (default 5000).
    #[arg(long)]
    timeout_ms: Option<u32>,
    /// Total time budget in seconds (default 1800).
    #[arg(long)]
    max_duration_s: Option<u32>,
    /// Minimum median target/source ratio for a regression (default 1.20).
    #[arg(long)]
    regression_ratio: Option<f64>,
    /// Minimum absolute paired median change in milliseconds (default 1).
    #[arg(long)]
    regression_ms: Option<f64>,
    /// Minimum covered fraction of observed executions, 0 to 1 (default 0).
    #[arg(long)]
    min_coverage: Option<f64>,
}

#[derive(Serialize)]
pub struct Limits {
    pub warmup: usize,
    pub runs: usize,
    pub seed: u64,
    pub max_qps: u32,
    pub timeout_ms: u32,
    pub max_duration_s: u32,
    pub regression_ratio: f64,
    pub regression_ms: f64,
    pub min_coverage: f64,
    pub top: usize,
    pub samples_per_template: usize,
    pub rank: Rank,
}
pub struct Task {
    pub db: String,
    pub args: Args,
    pub output: Option<PathBuf>,
    pub source: Source,
    pub limits: Limits,
    pub source_opts: Option<mysql::Opts>,
    pub target_opts: Option<mysql::Opts>,
}
impl Task {
    pub fn digest(&self) -> bool {
        self.source == Source::Pfs && self.args.pfs_mode.unwrap_or_default() == PfsMode::Digest
    }
    pub fn new(db: String, args: Args, f: Tuning, output: Option<PathBuf>) -> Result<Self> {
        let source = args.from.context("compare-sql requires --from")?;
        ensure!(
            args.sql_file.is_some() == (source == Source::File)
                && args.slow_log_file.is_some() == (source == Source::SlowFile),
            "use --sql-file only for file and --slow-log-file only for slow-file"
        );
        ensure!(
            source == Source::Pfs || args.pfs_mode.is_none(),
            "--pfs-mode requires pfs"
        );
        ensure!(
            source != Source::File
                || (args.top.is_none()
                    && args.rank.is_none()
                    && args.samples_per_template.is_none()),
            "ranking options require an automatic source"
        );
        ensure!(
            matches!(source, Source::SlowFile | Source::SlowTable)
                || (args.min_ms.is_none() && args.since.is_none() && args.until.is_none()),
            "time filters require slow logs"
        );
        ensure!(
            args.since.zip(args.until).is_none_or(|(s, u)| s < u)
                && args.min_ms.unwrap_or_default() <= 3_020_399_999,
            "invalid slow log window or minimum time"
        );
        if let Some(path) = &args.export_sql {
            ensure!(
                source != Source::File
                    && !args.execute
                    && path != Path::new("-")
                    && Some(path) != output.as_ref(),
                "use --export-sql only for automatic previews with a separate file"
            );
        }
        for path in output.iter().chain(args.export_sql.iter()) {
            ensure!(
                !path.try_exists()? && path.file_name().is_some(),
                "output path must be a new file"
            );
        }
        let a = &args.tuning;
        let digest = source == Source::Pfs && args.pfs_mode.unwrap_or_default() == PfsMode::Digest;
        let limits = Limits {
            warmup: a.warmup.or(f.warmup).unwrap_or(2),
            runs: a.runs.or(f.runs).unwrap_or(20),
            seed: a.seed.or(f.seed).unwrap_or(42),
            max_qps: a.max_qps.or(f.max_qps).unwrap_or(5),
            timeout_ms: a.timeout_ms.or(f.timeout_ms).unwrap_or(5000),
            max_duration_s: a.max_duration_s.or(f.max_duration_s).unwrap_or(1800),
            regression_ratio: a.regression_ratio.or(f.regression_ratio).unwrap_or(1.2),
            regression_ms: a.regression_ms.or(f.regression_ms).unwrap_or(1.0),
            min_coverage: a.min_coverage.or(f.min_coverage).unwrap_or(0.0),
            top: args.top.unwrap_or(20),
            samples_per_template: args
                .samples_per_template
                .unwrap_or(if digest { 1 } else { 3 }),
            rank: args.rank.unwrap_or_default(),
        };
        let l = &limits;
        ensure!(
            l.warmup <= 20
                && (1..=1000).contains(&l.runs)
                && l.timeout_ms > 0
                && l.max_qps > 0
                && l.max_duration_s > 0
                && l.regression_ratio.is_finite()
                && l.regression_ratio > 1.0
                && l.regression_ms.is_finite()
                && l.regression_ms >= 0.0
                && (0.0..=1.0).contains(&l.min_coverage)
                && (1..=100).contains(&l.top)
                && (1..=100).contains(&l.samples_per_template)
                && (!digest || l.samples_per_template == 1),
            "invalid comparison limits (digest permits one sample per template)"
        );
        Ok(Self {
            db,
            args,
            output,
            source,
            limits,
            source_opts: None,
            target_opts: None,
        })
    }
}
