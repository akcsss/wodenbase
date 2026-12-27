use super::*;
use clap::{Parser, ValueEnum};
use mysql::{OptsBuilder, SslOpts};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::Duration};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Command {
    Dump,
    Load,
    /// Read back restored data, definitions, dependencies and selected grants.
    Verify,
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
    #[arg(short = 'h', long)]
    host: Option<String>,
    #[arg(short = 'P', long)]
    port: Option<u16>,
    #[arg(short = 'u', long)]
    user: Option<String>,
    /// Prompt without echo. Otherwise use WB_REPLICATION_PASSWORD.
    #[arg(short = 'p', long)]
    password: bool,
    /// Source database. Repeat once per dump directory, in the same order.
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
    /// Approximate rows per output file.
    #[arg(long)]
    chunk_rows: Option<usize>,
    /// Data format for dump (default csv). DDL is always SQL.
    #[arg(long)]
    format: Option<Format>,
    /// Load conflict policy (default error). Drop and truncate destroy data.
    #[arg(long)]
    on_existing: Option<Existing>,
    /// related, all, none, or comma-separated user@host names (dump).
    #[arg(long)]
    users: Option<String>,
    /// Disable TLS only for trusted local connections.
    #[arg(long)]
    no_tls: bool,
    /// Verify server certificate and host with this CA.
    #[arg(long)]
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
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    #[serde(deserialize_with = "one_or_many")]
    dir: Option<Vec<PathBuf>>,
    threads: Option<usize>,
    dump: Settings,
    load: Settings,
}

#[derive(Clone)]
pub struct Config {
    pub command: Command,
    pub database: String,
    pub dir: PathBuf,
    pub threads: usize,
    pub chunk_rows: usize,
    pub format: Format,
    pub existing: Existing,
    pub users: String,
    pub local: bool,
    pub restore_database_collations: bool,
    pub create_missing_srs: bool,
    opts: mysql::Opts,
}

pub const RESET_SQL_MODE: &str = "SET SESSION sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'";

impl Config {
    pub fn read() -> Result<Vec<Self>> {
        let cli = Cli::parse();
        let file: FileConfig = if let Some(path) = cli.config {
            let text =
                std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
            toml::from_str(&text).map_err(|e| anyhow::anyhow!("invalid TOML: {}", e.message()))?
        } else {
            FileConfig::default()
        };
        Self::merge(cli.command, cli.settings, file)
    }
    fn merge(command: Command, a: Settings, file: FileConfig) -> Result<Vec<Self>> {
        let b = match command {
            Command::Dump => file.dump,
            Command::Load | Command::Verify => file.load,
        };
        let dirs = a
            .dir
            .or(b.dir)
            .or(file.dir)
            .context("provide --dir or dir in TOML")?;
        ensure!(
            !dirs.is_empty() && dirs.iter().all(|p| !p.as_os_str().is_empty()),
            "provide a nonempty --dir"
        );
        let threads =
            a.threads.or(b.threads).or(file.threads).unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(4, |n| n.get().min(16))
            });
        let chunk_rows = a.chunk_rows.or(b.chunk_rows).unwrap_or(250_000);
        ensure!(
            (1..=256).contains(&threads) && chunk_rows > 0,
            "threads must be 1..256, chunk-rows must be positive"
        );
        let mut databases = a.database.or(b.database).unwrap_or_default();
        let users = a.users.or(b.users);
        let format = a.format.or(b.format);
        let existing = a.on_existing.or(b.on_existing);
        match command {
            Command::Dump => {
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
                databases.is_empty() && users.is_none() && format.is_none(),
                "load and verify read database, users and format from the manifest"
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
        let pass = if a.password || b.password {
            Some(rpassword::prompt_password("Password: ")?)
        } else {
            std::env::var("WB_REPLICATION_PASSWORD").ok()
        };
        let mut opts = OptsBuilder::new()
            .ip_or_hostname(Some(
                a.host.or(b.host).unwrap_or_else(|| "127.0.0.1".into()),
            ))
            .tcp_port(a.port.or(b.port).unwrap_or(3306))
            .prefer_socket(false)
            .user(Some(a.user.or(b.user).unwrap_or_else(|| "root".into())))
            .pass(pass)
            .tcp_connect_timeout(Some(Duration::from_secs(10)));
        let ca = a.ssl_ca.or(b.ssl_ca);
        if !a.no_tls && !b.no_tls {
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
        let opts: mysql::Opts = opts.into();
        databases.resize(dirs.len(), String::new());
        let users = users.unwrap_or_else(|| "related".into());
        Ok(dirs
            .into_iter()
            .zip(databases)
            .map(|(dir, database)| Self {
                command,
                dir,
                database,
                threads,
                chunk_rows,
                users: users.clone(),
                format: format.unwrap_or(Format::Csv),
                existing: existing.unwrap_or(Existing::Error),
                restore_database_collations,
                create_missing_srs,
                local: !a.no_local_infile && !b.no_local_infile,
                opts: opts.clone(),
            })
            .collect())
    }
    pub fn connect(&self) -> Result<Conn> {
        let mut c = Conn::new(self.opts.clone())?;
        c.query_drop("SET NAMES utf8mb4")?;
        c.query_drop("SET SESSION time_zone = '+00:00'")?;
        c.query_drop(RESET_SQL_MODE)?;
        Ok(c)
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
