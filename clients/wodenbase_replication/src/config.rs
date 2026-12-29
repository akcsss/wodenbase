use super::*;
use clap::{Parser, ValueEnum};
use mysql::{OptsBuilder, SslOpts};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Command {
    /// Stream MySQL databases directly into Wodenbase.
    Copy,
    /// Compare live MySQL and Wodenbase data. Write a JSON difference report.
    Diff,
    /// Insert, update and delete Wodenbase rows to match live MySQL.
    Repair,
    Dump,
    Load,
    /// Read back restored data, definitions, dependencies and selected grants.
    Verify,
    /// Preview or time read-only table queries on MySQL and Wodenbase.
    CompareSql,
}

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Parquet,
    Sql,
}

#[derive(Debug, Clone, Copy, ValueEnum, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Existing {
    Error,
    Drop,
    Truncate,
    Append,
    Skip,
}

#[derive(Debug, Default, Clone, Copy, ValueEnum, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JsonMode {
    #[default]
    Text,
    Typed,
}

#[derive(Debug, Default, Clone, Copy, ValueEnum, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ForeignKeyChecks {
    #[default]
    Off,
    On,
}

// Preserve scalar TOML keys and allow the same repeated arguments as the CLI.
fn one_or_many<'de, D, T>(d: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Values<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(Some(match Values::deserialize(d)? {
        Values::One(v) => vec![v],
        Values::Many(v) => v,
    }))
}

#[derive(Default, Parser, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Settings {
    #[arg(short = 'h', long, alias = "source-host")]
    host: Option<String>,
    #[arg(short = 'P', long, alias = "source-port")]
    port: Option<u16>,
    #[arg(short = 'u', long, alias = "source-user")]
    user: Option<String>,
    /// Prompt without echo. Prompt separately for each required endpoint.
    #[arg(short = 'p', long)]
    password: bool,
    /// Source database. Repeat for a group (one --dir each for dump).
    #[arg(short = 'D', long)]
    #[serde(deserialize_with = "one_or_many")]
    database: Option<Vec<String>>,
    /// Repeat to process multiple dump directories as a group.
    #[arg(long)]
    #[serde(deserialize_with = "one_or_many")]
    dir: Option<Vec<PathBuf>>,
    /// Data workers (default: number of CPUs, capped at 16).
    #[arg(long)]
    threads: Option<usize>,
    /// Copy only: commit after this many rows per table (default 1000000, 0 disables).
    #[arg(long)]
    commit_rows: Option<u64>,
    /// Copy only: source row bytes per commit (default 268435456, 0 disables).
    /// Set both limits to 0 for one transaction per table.
    #[arg(long)]
    commit_bytes: Option<u64>,
    /// Approximate rows per output file.
    #[arg(long)]
    chunk_rows: Option<usize>,
    /// Data format for dump (default csv). DDL is always SQL.
    #[arg(long)]
    format: Option<Format>,
    /// JSON columns: text skips discovery (default), typed preserves MySQL scalar types.
    /// Load and verify follow the dump unless a matching mode is specified.
    #[arg(long, value_enum)]
    json_mode: Option<JsonMode>,
    /// Enforce foreign keys in copy and load target sessions (default off).
    /// Off preserves existing orphan rows and still restores foreign key definitions.
    #[arg(long, value_enum)]
    foreign_key_checks: Option<ForeignKeyChecks>,
    /// Load conflict policy (default error). Drop and truncate destroy data.
    #[arg(long)]
    on_existing: Option<Existing>,
    /// related (default), all, none, or comma-separated user@host names (dump or copy).
    #[arg(long)]
    users: Option<String>,
    /// Transfer selected login hashes (copy and dump, default true). Protect dump files.
    #[arg(long, num_args=0..=1, require_equals=true, default_missing_value="true")]
    include_password_hashes: Option<bool>,
    /// Export grants with locked identities and no passwords (copy and dump).
    #[arg(long, conflicts_with = "include_password_hashes")]
    #[serde(skip)]
    skip_password_hashes: bool,
    /// Disable TLS only for trusted local connections.
    #[arg(long, alias = "source-no-tls")]
    no_tls: bool,
    /// Verify server certificate and host with this CA.
    #[arg(long, alias = "source-ssl-ca")]
    ssl_ca: Option<PathBuf>,
    /// Temporarily switch database defaults for historical stored objects (load only).
    #[arg(long)]
    restore_database_collations: bool,
    /// Create missing server-wide spatial reference systems on MySQL (load only).
    #[arg(long)]
    create_missing_srs: bool,
    /// Use multi-row INSERT instead of LOCAL INFILE.
    #[arg(long)]
    no_local_infile: bool,
}

#[derive(Parser)]
#[command(version, about, disable_help_flag = true)]
struct Cli {
    #[arg(long,action=clap::ArgAction::Help)]
    help: Option<bool>,
    command: Command,
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(flatten)]
    settings: Settings,
    #[command(flatten)]
    target: TargetArgs,
    #[command(flatten)]
    compare: compare_sql::Args,
}

#[derive(Default, PartialEq, clap::Args)]
#[group(skip)]
struct TargetArgs {
    /// Wodenbase host for dual-endpoint commands (default 127.0.0.1).
    #[arg(long)]
    target_host: Option<String>,
    /// Wodenbase port for dual-endpoint commands (default 8738).
    #[arg(long)]
    target_port: Option<u16>,
    /// Wodenbase user for dual-endpoint commands (default root).
    #[arg(long)]
    target_user: Option<String>,
    /// CA for the Wodenbase connection.
    #[arg(long)]
    target_ssl_ca: Option<PathBuf>,
    /// Disable TLS on the Wodenbase connection only.
    #[arg(long)]
    target_no_tls: bool,
    /// Force client-side readback for live comparisons.
    #[arg(long)]
    client_verify: bool,
    /// New JSON report file (default: stdout). No dump files are used.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Limit reported differences, still count all of them.
    #[arg(long)]
    max_diffs: Option<u64>,
    /// Repair only: use a complete diff JSON report. Otherwise compare live.
    #[arg(long, alias = "report", alias = "diff")]
    input: Option<PathBuf>,
    /// Repair only: check the live repair plan without writing.
    #[arg(long)]
    dry_run: bool,
    /// Repair only: parallel writers with separate commits (bounded by --threads).
    #[arg(long)]
    parallel: bool,
    /// Compare or repair only this source table (repeatable).
    #[arg(long, short = 't')]
    table: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    #[serde(deserialize_with = "one_or_many")]
    dir: Option<Vec<PathBuf>>,
    threads: Option<usize>,
    #[serde(rename = "commit-rows")]
    commit_rows: Option<u64>,
    #[serde(rename = "commit-bytes")]
    commit_bytes: Option<u64>,
    #[serde(rename = "json-mode")]
    json_mode: Option<JsonMode>,
    #[serde(rename = "foreign-key-checks")]
    foreign_key_checks: Option<ForeignKeyChecks>,
    #[serde(alias = "source")]
    dump: Settings,
    #[serde(alias = "target")]
    load: Settings,
    #[serde(rename = "compare-sql")]
    compare: compare_sql::Tuning,
}

pub enum Invocation {
    Transfer(Vec<Config>),
    Compare(Box<compare_sql::Task>),
}

#[derive(Clone)]
pub struct Config {
    pub command: Command,
    pub source: Option<Box<Config>>,
    pub database: String,
    pub dir: PathBuf,
    pub threads: usize,
    pub chunk_rows: usize,
    pub commit: copy::Limits,
    pub format: Format,
    pub json_mode: Option<JsonMode>,
    pub foreign_key_checks: ForeignKeyChecks,
    pub existing: Existing,
    pub users: String,
    pub include_password_hashes: bool,
    pub local: bool,
    pub client_verify: bool,
    pub output: Option<PathBuf>,
    pub max_diffs: Option<u64>,
    pub tables: Vec<String>,
    pub input: Option<PathBuf>,
    pub dry_run: bool,
    pub parallel: bool,
    pub restore_database_collations: bool,
    pub create_missing_srs: bool,
    opts: mysql::Opts,
}

pub const RESET_SQL_MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'";
const SOURCE_WRITE_TIMEOUT_SECS: u64 = 3600;

impl Config {
    pub fn read() -> Result<Invocation> {
        // Reserve status 2 for a completed comparison with differences.
        // Clap otherwise uses the same status for invalid arguments.
        let cli = Cli::try_parse().unwrap_or_else(|e| {
            let status = if e.use_stderr() { 1 } else { 0 };
            let _ = e.print();
            std::process::exit(status);
        });
        let file: FileConfig = if let Some(path) = cli.config {
            let text =
                std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            toml::from_str(&text).map_err(|e| anyhow::anyhow!("invalid TOML: {}", e.message()))?
        } else {
            FileConfig::default()
        };
        ensure!(
            matches!(cli.command, Command::Copy)
                || (cli.settings.commit_rows.is_none() && cli.settings.commit_bytes.is_none()),
            "--commit-rows and --commit-bytes apply to copy only"
        );
        if matches!(cli.command, Command::CompareSql) {
            return Self::compare(cli.settings, cli.target, cli.compare, file);
        }
        ensure!(
            cli.compare == compare_sql::Args::default(),
            "SQL comparison options require compare-sql"
        );
        let repair = matches!(cli.command, Command::Repair);
        ensure!(
            cli.settings.foreign_key_checks.is_none()
                || matches!(cli.command, Command::Copy | Command::Load),
            "--foreign-key-checks applies to copy and load only"
        );
        ensure!(
            repair || (cli.target.input.is_none() && !cli.target.dry_run && !cli.target.parallel),
            "--input, --parallel and --dry-run apply to repair"
        );
        ensure!(
            !repair || cli.target.max_diffs.is_none(),
            "repair requires all differences"
        );
        if matches!(cli.command, Command::Copy | Command::Diff | Command::Repair) {
            let diff = matches!(cli.command, Command::Diff | Command::Repair);
            ensure!(
                diff || cli.target.table.is_empty(),
                "--table applies to diff or repair"
            );
            if diff {
                ensure!(
                    cli.settings.users.is_none()
                        && cli.settings.include_password_hashes.is_none()
                        && !cli.settings.skip_password_hashes
                        && cli.settings.on_existing.is_none()
                        && !cli.settings.no_local_infile
                        && !cli.settings.restore_database_collations,
                    "diff and repair accept no restore or account options"
                );
            }
            if let Some(path) = &cli.target.output {
                ensure!(
                    !path.try_exists()?,
                    "report already exists: {}",
                    path.display()
                );
            }
            let mut configs = Self::copy(cli.settings, cli.target, file)?;
            for cfg in &mut configs {
                cfg.command = cli.command;
            }
            return Ok(Invocation::Transfer(configs));
        }
        ensure!(
            cli.target == TargetArgs::default(),
            "target and difference options apply to copy, diff or repair"
        );
        Self::merge(cli.command, cli.settings, file).map(Invocation::Transfer)
    }

    fn compare(
        mut a: Settings,
        t: TargetArgs,
        args: compare_sql::Args,
        file: FileConfig,
    ) -> Result<Invocation> {
        ensure!(
            a.threads.is_none()
                && a.dir.is_none()
                && a.format.is_none()
                && a.chunk_rows.is_none()
                && a.json_mode.is_none()
                && a.foreign_key_checks.is_none()
                && a.users.is_none()
                && a.include_password_hashes.is_none()
                && !a.skip_password_hashes
                && a.on_existing.is_none()
                && !a.no_local_infile
                && !a.restore_database_collations
                && !a.create_missing_srs
                && !t.client_verify
                && t.max_diffs.is_none()
                && t.input.is_none()
                && !t.parallel
                && !t.dry_run
                && t.table.is_empty(),
            "compare-sql does not accept migration or diff options"
        );
        let db = a
            .database
            .take()
            .or(file.dump.database.clone())
            .unwrap_or_default();
        ensure!(
            db.len() == 1
                && !db[0].trim().is_empty()
                && !db[0].contains('\0')
                && !matches!(
                    db[0].to_ascii_lowercase().as_str(),
                    "mysql"
                        | "sys"
                        | "performance_schema"
                        | "information_schema"
                        | "__wb_recyclebin__"
                ),
            "compare-sql requires exactly one business database (-D)"
        );
        let mut task = compare_sql::Task::new(db[0].clone(), args, file.compare, t.output)?;
        let dst = Settings {
            host: t.target_host,
            port: t.target_port,
            user: t.target_user,
            password: a.password,
            ssl_ca: t.target_ssl_ca,
            no_tls: t.target_no_tls,
            ..Default::default()
        };
        if task.args.execute || task.source.online() {
            task.source_opts = Some(Self::endpoint(a, file.dump, true)?);
        }
        if task.args.execute {
            task.target_opts = Some(Self::endpoint(dst, file.load, false)?);
        }
        Ok(Invocation::Compare(Box::new(task)))
    }
    fn merge(command: Command, mut a: Settings, file: FileConfig) -> Result<Vec<Self>> {
        let mut b = match command {
            Command::Dump => file.dump,
            Command::Load | Command::Verify => file.load,
            Command::CompareSql | Command::Copy | Command::Diff | Command::Repair => {
                bail!("copy requires two endpoints")
            }
        };
        b.json_mode = b.json_mode.or(file.json_mode);
        if matches!(command, Command::Load) {
            b.foreign_key_checks = b.foreign_key_checks.or(file.foreign_key_checks);
        }
        let dirs = a
            .dir
            .take()
            .or(b.dir.take())
            .or(file.dir)
            .context("provide --dir or dir in TOML")?;
        ensure!(
            !dirs.is_empty() && dirs.iter().all(|p| !p.as_os_str().is_empty()),
            "provide a nonempty --dir"
        );
        Self::resolve(command, a, b, file.threads, dirs, false)
    }

    fn copy(mut a: Settings, target: TargetArgs, file: FileConfig) -> Result<Vec<Self>> {
        ensure!(
            a.dir.is_none() && a.format.is_none() && a.chunk_rows.is_none(),
            "copy, diff and repair do not use --dir, --format or --chunk-rows"
        );
        ensure!(
            a.on_existing
                .or(file.load.on_existing)
                .unwrap_or(Existing::Error)
                == Existing::Error,
            "copy requires --on-existing error; use a fresh destination"
        );
        ensure!(
            !a.create_missing_srs && !file.load.create_missing_srs,
            "--create-missing-srs is not supported on Wodenbase"
        );
        let count = a
            .database
            .as_ref()
            .or(file.dump.database.as_ref())
            .map_or(0, Vec::len);
        ensure!(count > 0, "provide -D DATABASE or [source].database");
        let threads = a
            .threads
            .or(file.load.threads)
            .or(file.dump.threads)
            .or(file.threads);
        // A live comparison must project the same fields on both endpoints.
        if a.json_mode.is_none() {
            if let (Some(src), Some(dst)) = (file.dump.json_mode, file.load.json_mode) {
                ensure!(
                    src == dst,
                    "conflicting source and target json-mode settings"
                );
            }
            a.json_mode = file
                .dump
                .json_mode
                .or(file.load.json_mode)
                .or(file.json_mode);
        }
        let defaults = copy::Limits::default();
        let commit = copy::Limits {
            rows: a
                .commit_rows
                .or(file.load.commit_rows)
                .or(file.dump.commit_rows)
                .or(file.commit_rows)
                .unwrap_or(defaults.rows),
            bytes: a
                .commit_bytes
                .or(file.load.commit_bytes)
                .or(file.dump.commit_bytes)
                .or(file.commit_bytes)
                .unwrap_or(defaults.bytes),
        };
        let dest = Settings {
            json_mode: a.json_mode,
            foreign_key_checks: a
                .foreign_key_checks
                .take()
                .or(file.load.foreign_key_checks)
                .or(file.foreign_key_checks),
            host: target.target_host,
            port: target.target_port,
            user: target.target_user,
            password: a.password,
            ssl_ca: target.target_ssl_ca,
            no_tls: target.target_no_tls,
            no_local_infile: std::mem::take(&mut a.no_local_infile),
            restore_database_collations: std::mem::take(&mut a.restore_database_collations),
            on_existing: a.on_existing.take(),
            threads,
            ..Default::default()
        };
        a.threads = threads;
        let dirs = vec![PathBuf::new(); count];
        let sources = Self::resolve(Command::Dump, a, file.dump, threads, dirs.clone(), true)?;
        let mut targets = Self::resolve(Command::Load, dest, file.load, threads, dirs, true)?;
        for (dest, mut source) in targets.iter_mut().zip(sources) {
            source.commit = commit;
            dest.commit = commit;
            dest.source = Some(Box::new(source));
            dest.client_verify = target.client_verify;
            dest.output = target.output.clone();
            dest.max_diffs = target.max_diffs;
            dest.tables = target.table.clone();
            dest.input = target.input.clone();
            dest.dry_run = target.dry_run;
            dest.parallel = target.parallel;
        }
        Ok(targets)
    }

    fn resolve(
        command: Command,
        a: Settings,
        b: Settings,
        shared_threads: Option<usize>,
        dirs: Vec<PathBuf>,
        direct: bool,
    ) -> Result<Vec<Self>> {
        let threads = a
            .threads
            .or(b.threads)
            .or(shared_threads)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get().min(16)));
        let chunk_rows = a.chunk_rows.or(b.chunk_rows).unwrap_or(250_000);
        ensure!(
            (1..=256).contains(&threads) && chunk_rows > 0,
            "threads must be 1..256, chunk-rows must be positive"
        );
        let mut databases = a.database.or(b.database).unwrap_or_default();
        let users = a.users.or(b.users);
        let hashes = if a.skip_password_hashes {
            Some(false)
        } else {
            a.include_password_hashes.or(b.include_password_hashes)
        };
        let format = a.format.or(b.format);
        let existing = a.on_existing.or(b.on_existing);
        match command {
            Command::CompareSql | Command::Copy | Command::Diff | Command::Repair => {
                bail!("expected source or destination settings")
            }
            Command::Dump => {
                ensure!(
                    b.foreign_key_checks.is_none(),
                    "foreign-key-checks belongs in [load] or [target]"
                );
                ensure!(
                    databases.len() == dirs.len(),
                    "provide one -D DATABASE per --dir"
                );
                let mut seen = std::collections::HashSet::new();
                for database in &databases {
                    ensure!(
                        !database.is_empty() && seen.insert(database),
                        "empty or duplicate source database: {database}"
                    );
                    ensure!(
                        !matches!(
                            database.to_ascii_lowercase().as_str(),
                            "mysql"
                                | "sys"
                                | "information_schema"
                                | "performance_schema"
                                | "__wb_recyclebin__"
                        ),
                        "system schemas are not supported"
                    );
                }
                ensure!(existing.is_none(), "--on-existing applies to load");
            }
            Command::Load | Command::Verify => ensure!(
                databases.is_empty() && users.is_none() && hashes.is_none() && format.is_none(),
                "load and verify read database, users, password hashes and format from the manifest"
            ),
        }
        ensure!(
            !matches!(command, Command::Verify) || a.on_existing.is_none(),
            "verify is read-only"
        );
        ensure!(
            !a.restore_database_collations || matches!(command, Command::Load),
            "--restore-database-collations applies to load"
        );
        ensure!(
            !matches!(command, Command::Dump) || !b.restore_database_collations,
            "restore-database-collations belongs in [load]"
        );
        let restore_database_collations = matches!(command, Command::Load)
            && (a.restore_database_collations || b.restore_database_collations);
        ensure!(
            !a.create_missing_srs || matches!(command, Command::Load),
            "--create-missing-srs applies to load"
        );
        ensure!(
            !matches!(command, Command::Dump) || !b.create_missing_srs,
            "create-missing-srs belongs in [load]"
        );
        let create_missing_srs =
            matches!(command, Command::Load) && (a.create_missing_srs || b.create_missing_srs);
        let opts = Self::build_opts(
            command,
            direct,
            a.password || b.password,
            a.host.or(b.host),
            a.port.or(b.port),
            a.user.or(b.user),
            a.ssl_ca.or(b.ssl_ca),
            a.no_tls || b.no_tls,
        )?;
        databases.resize(dirs.len(), String::new());
        let users = users.unwrap_or_else(|| "related".into());
        Ok(dirs
            .into_iter()
            .zip(databases)
            .map(|(dir, database)| Self {
                command: if direct { Command::Copy } else { command },
                source: None,
                dir,
                database,
                threads,
                chunk_rows,
                commit: copy::Limits::default(),
                users: users.clone(),
                include_password_hashes: hashes.unwrap_or(true) && users != "none",
                format: format.unwrap_or(Format::Csv),
                json_mode: a.json_mode.or(b.json_mode),
                foreign_key_checks: a
                    .foreign_key_checks
                    .or(b.foreign_key_checks)
                    .unwrap_or_default(),
                existing: existing.unwrap_or(Existing::Error),
                restore_database_collations,
                create_missing_srs,
                input: None,
                dry_run: false,
                parallel: false,
                client_verify: false,
                output: None,
                max_diffs: None,
                tables: Vec::new(),
                local: !a.no_local_infile && !b.no_local_infile,
                opts: opts.clone(),
            })
            .collect())
    }
    fn endpoint(a: Settings, b: Settings, source: bool) -> Result<mysql::Opts> {
        Self::build_opts(
            if source { Command::Dump } else { Command::Load },
            true,
            a.password || b.password,
            a.host.or(b.host),
            a.port.or(b.port),
            a.user.or(b.user),
            a.ssl_ca.or(b.ssl_ca),
            a.no_tls || b.no_tls,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_opts(
        command: Command,
        direct: bool,
        prompt_password: bool,
        host: Option<String>,
        tcp_port: Option<u16>,
        user: Option<String>,
        ca: Option<PathBuf>,
        no_tls: bool,
    ) -> Result<mysql::Opts> {
        let (prompt, variable, port) = match (direct, command) {
            (true, Command::Dump) => ("Source password: ", "WB_REPLICATION_SOURCE_PASSWORD", 3306),
            (true, Command::Load) => ("Target password: ", "WB_REPLICATION_TARGET_PASSWORD", 8738),
            _ => ("Password: ", "WB_REPLICATION_PASSWORD", 3306),
        };
        let pass = if prompt_password {
            Some(rpassword::prompt_password(prompt)?)
        } else {
            std::env::var(variable).ok()
        };
        let mut opts = OptsBuilder::new()
            .ip_or_hostname(Some(host.unwrap_or_else(|| "127.0.0.1".into())))
            .tcp_port(tcp_port.unwrap_or(port))
            .prefer_socket(false)
            .user(Some(user.unwrap_or_else(|| "root".into())))
            .pass(pass)
            .tcp_connect_timeout(Some(Duration::from_secs(10)));
        if !no_tls {
            let tls = if let Some(path) = ca {
                SslOpts::default().with_root_cert_path(Some(path))
            } else {
                SslOpts::default()
                    .with_danger_accept_invalid_certs(true)
                    .with_danger_skip_domain_validation(true)
            };
            opts = opts.ssl_opts(Some(tls));
        } else {
            ensure!(ca.is_none(), "--ssl-ca conflicts with --no-tls")
        }
        Ok(opts.into())
    }

    // Both ends of a direct copy have Command::Copy. Only the destination
    // owns a source config. Diff and repair reuse the endpoint options.
    fn target_fk_sql(&self) -> Option<&'static str> {
        match self.command {
            Command::Load => (),
            Command::Copy if self.source.is_some() => (),
            _ => return None,
        }
        Some(match self.foreign_key_checks {
            ForeignKeyChecks::Off => "SET SESSION foreign_key_checks=0",
            ForeignKeyChecks::On => "SET SESSION foreign_key_checks=1",
        })
    }

    pub fn connect(&self) -> Result<Conn> {
        let mut c = Conn::new(self.opts.clone())?;
        c.query_drop("SET NAMES utf8mb4")?;
        c.query_drop("SET SESSION time_zone = '+00:00'")?;
        c.query_drop(RESET_SQL_MODE)?;
        // A slow target can stop the reader draining the source result for
        // minutes. Preserve a longer server timeout or a disabled limit.
        if self.is_source() {
            let timeout: u64 = c
                .query_first("SELECT @@session.net_write_timeout")?
                .context("missing source net_write_timeout")?;
            if (1..SOURCE_WRITE_TIMEOUT_SECS).contains(&timeout) {
                c.query_drop(format!(
                    "SET SESSION net_write_timeout={SOURCE_WRITE_TIMEOUT_SECS}"
                ))
                .context("setting source net_write_timeout")?;
            }
        }
        // Coordinators and workers own dedicated connections. Closing each
        // connection discards the setting, including on interrupted uploads.
        if matches!(self.command, Command::Copy) && self.source.is_some() {
            // Each direct LOCAL statement must commit before the next upload.
            c.query_drop("SET SESSION autocommit=1")
                .context("enabling target autocommit for copy")?;
        }
        if let Some(sql) = self.target_fk_sql() {
            c.query_drop(sql)
                .context("setting target foreign_key_checks")?;
        }
        Ok(c)
    }

    fn is_source(&self) -> bool {
        matches!(self.command, Command::Dump | Command::Copy) && self.source.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn precedence_and_defaults() {
        let cli = Cli::try_parse_from(["wr", "dump", "--threads", "3"]).unwrap();
        let file =
            toml::from_str("dir='./dump'\nthreads=6\n[dump]\ndatabase='db'\nthreads=4\n").unwrap();
        let c = Config::merge(cli.command, cli.settings, file)
            .unwrap()
            .remove(0);
        assert_eq!(
            (c.threads, c.format, c.existing, c.users.as_str()),
            (3, Format::Csv, Existing::Error, "related")
        );
    }
}

#[test]
fn example_config_is_valid() -> Result<()> {
    for (command, port) in [(Command::Dump, 3306), (Command::Load, 8738)] {
        let file = toml::from_str(include_str!("../replication.example.toml"))?;
        let cfg = Config::merge(command, Settings::default(), file)?.remove(0);
        assert_eq!(cfg.opts.get_tcp_port(), port);
        assert_eq!(cfg.dir, PathBuf::from("./dump"));
    }
    Ok(())
}

#[test]
fn pair_repeated_options_and_toml_arrays() -> Result<()> {
    let cli = Cli::try_parse_from([
        "wr", "dump", "-D", "a", "--dir", "x", "-D", "b", "--dir", "y",
    ])?;
    let configs = Config::merge(cli.command, cli.settings, FileConfig::default())?;
    let pairs = |inputs: &[Config]| {
        inputs
            .iter()
            .map(|c| (c.database.clone(), c.dir.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        pairs(&configs),
        [
            ("a".to_owned(), PathBuf::from("x")),
            ("b".to_owned(), PathBuf::from("y"))
        ]
    );
    let text = "dir=['x','y']\n[dump]\ndatabase=['a','b']";
    let list = Config::merge(Command::Dump, Settings::default(), toml::from_str(text)?)?;
    assert_eq!(pairs(&configs), pairs(&list));
    for cmd in [Command::Load, Command::Verify] {
        let list = Config::merge(cmd, Settings::default(), toml::from_str(text)?)?;
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|c| c.database.is_empty()));
    }
    Ok(())
}

#[test]
fn invalid_groups_are_rejected_before_connect() {
    for inputs in ["['a']", "['a','a']", "['a','mysql']", "['a','']"] {
        let f = toml::from_str(&format!("dir=['x','y']\n[dump]\ndatabase={inputs}")).unwrap();
        assert!(Config::merge(Command::Dump, Settings::default(), f).is_err());
    }
    let f = toml::from_str("dir=[]").unwrap();
    assert!(Config::merge(Command::Load, Settings::default(), f).is_err());
}

#[test]
fn database_collation_changes_require_load_opt_in() -> Result<()> {
    let merge = |command| {
        Config::merge(
            command,
            Settings::default(),
            toml::from_str("dir='out'\n[load]\nrestore-database-collations=true")?,
        )
    };
    assert!(merge(Command::Load)?[0].restore_database_collations);
    assert!(!merge(Command::Verify)?[0].restore_database_collations);
    let cli = Cli::try_parse_from([
        "wr",
        "verify",
        "--dir",
        "out",
        "--restore-database-collations",
    ])?;
    assert!(Config::merge(cli.command, cli.settings, FileConfig::default()).is_err());
    Ok(())
}

#[test]
fn direct_copy_pairs_sources_and_targets_without_paths() -> Result<()> {
    let cli = Cli::try_parse_from([
        "wr",
        "copy",
        "--source-port",
        "3308",
        "--target-host",
        "dest",
        "--target-user",
        "writer",
        "--threads",
        "4",
        "--no-local-infile",
    ])?;
    let cfg = Config::copy(cli.settings, cli.target, toml::from_str(
        "threads=2\n[source]\nhost='src'\nuser='reader'\ndatabase=['a','b']\n[target]\nport=9876")?)?;
    assert_eq!(cfg.len(), 2);
    for (target, db) in cfg.iter().zip(["a", "b"]) {
        let source = target.source.as_ref().unwrap();
        assert_eq!(source.database, db);
        assert_eq!(source.opts.get_ip_or_hostname(), "src");
        assert_eq!(source.opts.get_tcp_port(), 3308);
        assert_eq!(source.opts.get_user(), Some("reader"));
        assert_eq!(source.users, "related");
        assert!(source.include_password_hashes);
        assert_eq!(target.opts.get_ip_or_hostname(), "dest");
        assert_eq!(target.opts.get_tcp_port(), 9876);
        assert_eq!(target.opts.get_user(), Some("writer"));
        assert_eq!(target.threads, 4);
        assert!(!target.local);
        assert_eq!(target.existing, Existing::Error);
        let sql = storage::Artifact::sql(source, "ddl.sql".into(), "SELECT 1;")?;
        assert_eq!(sql.statement(&target.dir)?, "SELECT 1");
        assert!(sql.inline.is_some());
    }
    Ok(())
}

#[test]
fn direct_copy_rejects_file_options_and_unsafe_destinations() -> Result<()> {
    for args in [
        vec![],
        vec!["-D", "mysql"],
        vec!["-D", "a", "-D", "a"],
        vec!["-D", "a", "--dir", "ignored"],
        vec!["-D", "a", "--format", "parquet"],
        vec!["-D", "a", "--on-existing", "drop"],
        vec!["-D", "a", "--on-existing", "append"],
    ] {
        let cli = Cli::try_parse_from(["wr", "copy"].into_iter().chain(args))?;
        assert!(Config::copy(cli.settings, cli.target, FileConfig::default()).is_err());
    }
    let file = toml::from_str(include_str!("../replication.example.toml"))?;
    let target = Config::copy(Settings::default(), TargetArgs::default(), file)?.remove(0);
    assert_eq!(target.opts.get_tcp_port(), 8738);
    assert_eq!(target.source.unwrap().database, "app");
    Ok(())
}

#[test]
fn password_hash_selection() -> Result<()> {
    for (args, setting, expected) in [
        (vec![], "", true),
        (vec!["--users", "none"], "", false),
        (
            vec!["--skip-password-hashes"],
            "include-password-hashes=true",
            false,
        ),
        (vec!["--include-password-hashes=false"], "", false),
        (vec![], "include-password-hashes=false", false),
        (
            vec!["--include-password-hashes"],
            "include-password-hashes=false",
            true,
        ),
    ] {
        let file = || toml::from_str(&format!("dir='out'\n[dump]\ndatabase='app'\n{setting}"));
        let cli = Cli::try_parse_from(["wr", "copy"].into_iter().chain(args.iter().copied()))?;
        let cfg = Config::copy(cli.settings, cli.target, file()?)?;
        assert_eq!(
            cfg[0].source.as_ref().unwrap().include_password_hashes,
            expected
        );
        let cli = Cli::try_parse_from(["wr", "dump"].into_iter().chain(args))?;
        assert_eq!(
            Config::merge(Command::Dump, cli.settings, file()?)?[0].include_password_hashes,
            expected
        );
    }
    Ok(())
}

#[test]
fn json_mode_defaults_and_precedence() -> Result<()> {
    use JsonMode::{Text, Typed};
    for (args, settings, expected) in [
        (vec![], "", Text),
        (vec![], "json-mode='typed'", Typed),
        (vec!["--json-mode", "typed"], "", Typed),
        (vec!["--json-mode", "text"], "json-mode='typed'", Text),
    ] {
        let cli = Cli::try_parse_from(["wr", "copy", "-D", "app"].into_iter().chain(args))?;
        let cfg = Config::copy(cli.settings, cli.target, toml::from_str(settings)?)?.remove(0);
        assert_eq!(cfg.json_mode.unwrap_or_default(), expected);
        assert_eq!(cfg.source.unwrap().json_mode, cfg.json_mode);
    }
    let file = toml::from_str("dir='out'\n[dump]\ndatabase='db'\njson-mode='typed'")?;
    let dump = Config::merge(Command::Dump, Settings::default(), file)?.remove(0);
    assert_eq!(dump.json_mode, Some(Typed));
    assert!(Cli::try_parse_from(["wr", "copy", "--json-mode", "auto"]).is_err());
    Ok(())
}

#[test]
fn foreign_key_checks_only_apply_to_copy_and_load_targets() -> Result<()> {
    let off = Some("SET SESSION foreign_key_checks=0");
    let on = Some("SET SESSION foreign_key_checks=1");
    for (args, settings, expected) in [
        (vec![], "", off),
        (vec!["--foreign-key-checks", "on"], "", on),
        (vec![], "foreign-key-checks='on'", on),
        (vec![], "[target]\nforeign-key-checks='on'", on),
        (
            vec!["--foreign-key-checks", "off"],
            "[load]\nforeign-key-checks='on'",
            off,
        ),
    ] {
        let cli =
            Cli::try_parse_from(["wr", "copy", "-D", "a", "-D", "b"].into_iter().chain(args))?;
        for mut target in Config::copy(cli.settings, cli.target, toml::from_str(settings)?)? {
            assert_eq!(target.target_fk_sql(), expected);
            assert!(!target.is_source());
            assert!(target.source.as_ref().unwrap().is_source());
            assert_eq!(target.source.as_ref().unwrap().target_fk_sql(), None);
            for command in [Command::Diff, Command::Repair] {
                target.command = command;
                assert!(!target.is_source());
                assert!(target.source.as_ref().unwrap().is_source());
                assert_eq!(target.target_fk_sql(), None);
            }
        }
    }
    let file = "dir='out'\n[dump]\ndatabase='app'\n[load]\nforeign-key-checks='on'";
    for (command, expected) in [
        (Command::Dump, None),
        (Command::Verify, None),
        (Command::Load, on),
    ] {
        let cfg = Config::merge(command, Settings::default(), toml::from_str(file)?)?;
        assert_eq!(cfg[0].target_fk_sql(), expected);
        assert_eq!(cfg[0].is_source(), matches!(command, Command::Dump));
    }
    assert!(Cli::try_parse_from(["wr", "copy", "--foreign-key-checks", "auto"]).is_err());
    Ok(())
}

#[test]
fn commit_limits_are_independent_and_accept_zero() -> Result<()> {
    for (args, file, rows, bytes) in [
        (vec![], "", 1_000_000, 268_435_456),
        (vec!["--commit-rows", "0"], "", 0, 268_435_456),
        (vec!["--commit-bytes", "0"], "", 1_000_000, 0),
        (
            vec!["--commit-rows", "0", "--commit-bytes", "0"],
            "commit-rows=2\ncommit-bytes=5",
            0,
            0,
        ),
        (
            vec!["--commit-rows", "7"],
            "commit-rows=2\ncommit-bytes=5\n[target]\ncommit-bytes=13",
            7,
            13,
        ),
    ] {
        let cli = Cli::try_parse_from(
            ["wr", "copy", "-D", "one", "-D", "two"]
                .into_iter()
                .chain(args),
        )?;
        for cfg in Config::copy(cli.settings, cli.target, toml::from_str(file)?)? {
            assert_eq!(cfg.commit, copy::Limits { rows, bytes });
            assert_eq!(cfg.commit, cfg.source.unwrap().commit);
        }
    }
    for arg in ["--commit-rows", "--commit-bytes"] {
        assert!(Cli::try_parse_from(["wr", "copy", arg, "-1"]).is_err());
    }
    Ok(())
}
