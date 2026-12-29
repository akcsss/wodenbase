mod auth;
mod auth_scope;
mod collation;
mod compare_sql;
mod config;
mod copy;
mod creation;
mod csv_pipe;
mod csv_scan;
mod data;
mod definition;
mod diff;
mod domain;
mod dump;
mod foreign;
mod json;
mod load;
mod names;
mod schema;
mod sequence;
mod spatial;
mod storage;
mod table_options;
mod views;
#[cfg(windows)]
mod windows;

use anyhow::{bail, ensure, Context, Result};
use config::Config;
use mysql::{prelude::Queryable, Conn};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Instant,
};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(status) => std::process::ExitCode::from(status),
        Err(e) => {
            eprintln!("Error: {e:#}");
            if e.is::<diff::Mismatch>() {
                std::process::ExitCode::from(2)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

fn run() -> Result<u8> {
    let configs = match Config::read()? {
        config::Invocation::Compare(task) => return compare_sql::run(*task),
        config::Invocation::Transfer(configs) => configs,
    };
    let command = configs[0].command;
    let start = Instant::now();
    let rows = match command {
        config::Command::CompareSql => unreachable!(),
        config::Command::Repair => diff::repair::run(&configs)?,
        config::Command::Diff => diff::run(&configs, None)?,
        config::Command::Dump => dump::run(&configs)?,
        config::Command::Load | config::Command::Copy => load::run(&configs)?,
        config::Command::Verify => load::verify(&configs)?,
    };
    let elapsed = start.elapsed().as_secs_f64();
    eprintln!(
        "{:?}: {rows} rows, {elapsed:.3}s, {:.0} rows/s",
        command,
        rows as f64 / elapsed
    );
    Ok(0)
}

// Keep connections thread-local. Only jobs and completed metadata cross threads.
// Stop taking work on the first failure and join every in-flight worker.
fn parallel<T: Send, R: Send>(
    cfg: &Config,
    jobs: Vec<T>,
    f: impl Fn(&mut Conn, T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    parallel_limit(cfg, cfg.threads, jobs, f)
}

fn parallel_limit<T: Send, R: Send>(
    cfg: &Config,
    limit: usize,
    jobs: Vec<T>,
    f: impl Fn(&mut Conn, T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    ensure!(limit > 0, "worker limit cannot be zero");
    let count = jobs.len().min(cfg.threads).min(limit);
    let jobs = Mutex::new(jobs.into_iter());
    parallel_queue(
        cfg,
        count,
        |_| jobs.lock().unwrap().next(),
        |conn, job, _| f(conn, job),
    )
}

fn worker_error(error: &anyhow::Error) {
    eprintln!("worker {:?} failed: {error:#}", std::thread::current().id());
}

fn rollback_after_error(conn: &mut Conn, error: anyhow::Error) -> anyhow::Error {
    eprintln!(
        "worker {:?} starting rollback after error: {error:#}",
        std::thread::current().id()
    );
    match conn.query_drop("ROLLBACK") {
        Ok(()) => error,
        Err(rollback) => error.context(format!("ROLLBACK also failed: {rollback}")),
    }
}

// A worker may be stuck in server-side cleanup long before the coordinator
// can join it. Report errors in the failing worker and keep the final summary.
fn parallel_queue<T, R: Send>(
    cfg: &Config,
    count: usize,
    next: impl Fn(usize) -> Option<T> + Sync,
    f: impl Fn(&mut Conn, T, &AtomicBool) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    ensure!(count <= cfg.threads, "worker count exceeds thread budget");
    let failed = AtomicBool::new(false);
    let out = Mutex::new(Vec::new());
    let report = |err: &anyhow::Error| {
        failed.store(true, Ordering::Release);
        worker_error(err);
    };
    let run = |worker| -> Result<()> {
        let mut conn = cfg
            .connect()
            .context("connecting worker")
            .inspect_err(report)?;
        while !failed.load(Ordering::Acquire) {
            let Some(job) = next(worker) else { break };
            let value = f(&mut conn, job, &failed).inspect_err(report)?;
            out.lock().unwrap().push(value);
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for worker in 0..count {
            let run = &run;
            workers.push(scope.spawn(move || run(worker)));
        }
        let mut errors = Vec::new();
        for worker in workers {
            if let Err(e) = worker
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("worker panicked")))
            {
                errors.push(format!("{e:#}"))
            }
        }
        if !errors.is_empty() {
            bail!("{}", errors.join("\n"))
        }
        Ok::<_, anyhow::Error>(())
    })?;
    Ok(out.into_inner().unwrap())
}

fn ident(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}
fn lit(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
}

fn checked(conn: &mut Conn, sql: &str) -> Result<u64> {
    conn.query_drop(sql).context("executing statement")?;
    diagnostics(conn, sql)
}
fn diagnostics(conn: &mut Conn, sql: &str) -> Result<u64> {
    let rows = conn.affected_rows();
    if conn.warnings() != 0 {
        let warnings: Vec<(String, u16, String)> = conn.query("SHOW WARNINGS")?;
        // SHOW CREATE can include deprecated widths (e.g. BOOLEAN as
        // tinyint(1)). Never suppress data, conversion or constraint warnings.
        ensure!(
            !warnings.is_empty()
                && warnings.iter().all(|(level, code, text)| {
                    (level == "Note" && matches!(code, 1681 | 3719))
                        || (level == "Warning"
                            && (sql.starts_with("CREATE TABLE ")
                                || sql.starts_with("CREATE TEMPORARY TABLE ")
                                || sql.starts_with("CREATE DATABASE ")
                                || sql.starts_with("ALTER DATABASE "))
                            && ddl_notice(*code, text))
                }),
            "server diagnostics: {warnings:?}"
        );
        for (level, code, message) in warnings {
            if level == "Warning" {
                eprintln!("DDL warning {code}: {message}");
            }
        }
    }
    Ok(rows)
}

fn ddl_notice(code: u16, text: &str) -> bool {
    const LEGACY_CHARSETS: [&str; 5] = ["dec8", "hp8", "macce", "macroman", "ucs2"];
    match code {
        1681 => {
            text.starts_with("Integer display width is deprecated")
                || text.starts_with("The ZEROFILL attribute is deprecated")
                || text.starts_with(
                    "Specifying number of digits for floating point data types is deprecated",
                )
                || text
                    .starts_with("UNSIGNED for decimal and floating point data types is deprecated")
                || text == "Deprecated numeric type declaration syntax"
        }
        1235 => text.starts_with("Descending key parts are retained as metadata;"),
        1287 => {
            // Neither the default physical row format nor the average row
            // length hint changes logical rows. Keep reporting both notices.
            text == "table option ROW_FORMAT=DYNAMIC is retained as metadata only"
                || text.strip_prefix("table option AVG_ROW_LENGTH=")
                    .and_then(|s| s.strip_suffix(" is retained as metadata only"))
                    .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u64>().is_ok())
                || text.starts_with("'BINARY expr' is deprecated")
                || text.starts_with("'utf8mb3' is deprecated")
                || LEGACY_CHARSETS.iter().any(|cs| {
                    text == format!("'{cs}' is deprecated and will be removed in a future release. Please use utf8mb4 instead")
                })
        }
        4079 => LEGACY_CHARSETS.iter().any(|cs| {
            text.starts_with(&format!("'{cs}_"))
                && text.ends_with(&format!("' is a collation of the deprecated character set {cs}. Please consider using utf8mb4 with an appropriate collation instead."))
        }),
        // MySQL still creates the spatial index. Its optimizer requires
        // an SRID restriction to use it, which cannot be inferred for a
        // mixed-SRID column. Keep reporting the notice without rewriting DDL.
        3674 => text.starts_with("The spatial index on column '")
            && text.ends_with("' will not be used by the query optimizer since the column does not have an SRID attribute. Consider adding an SRID attribute to the column."),
        3778 => {
            text.starts_with("utf8mb3 collation is deprecated")
                || text.contains("is a collation of the deprecated character set UTF8MB3.")
        }
        _ => false,
    }
}

#[test]
fn average_row_length_notice_requires_a_retained_numeric_hint() {
    for value in ["0", "688", "1475", "16384"] {
        let notice = format!("table option AVG_ROW_LENGTH={value} is retained as metadata only");
        assert!(ddl_notice(1287, &notice));
        assert!(!ddl_notice(1265, &notice));
    }
    for value in ["", "-1", "+1", "18446744073709551616", "1 ENCRYPTION=Y"] {
        let notice = format!("table option AVG_ROW_LENGTH={value} is retained as metadata only");
        assert!(!ddl_notice(1287, &notice));
    }
    assert!(!ddl_notice(
        1287,
        "table option AVG_ROW_LENGTH=1475 was discarded"
    ));
}

#[test]
fn spatial_index_notice_requires_the_optimizer_diagnostic() {
    let notice = "The spatial index on column 'g' will not be used by the query optimizer since the column does not have an SRID attribute. Consider adding an SRID attribute to the column.";
    assert!(ddl_notice(3674, notice));
    assert!(!ddl_notice(
        3674,
        "The spatial index on column 'g' could not be created"
    ));
    assert!(!ddl_notice(3548, notice));
}

#[test]
fn no_suppression_of_data_warnings() {
    let notice = "table option ROW_FORMAT=DYNAMIC is retained as metadata only";
    assert!(ddl_notice(1287, notice));
    assert!(!ddl_notice(1265, notice));
    assert!(!ddl_notice(
        1287,
        "table option ROW_FORMAT=DYNAMIC was discarded"
    ));
    assert!(!ddl_notice(
        1287,
        "table option ENCRYPTION=Y is retained as metadata only"
    ));
    assert!(ddl_notice(
        1681,
        "Deprecated numeric type declaration syntax"
    ));
    assert!(!ddl_notice(1235, "engine converted to InnoDB"));
    assert!(!ddl_notice(1265, "Data truncated"));
    assert!(ddl_notice(
        1287,
        "'ucs2' is deprecated and will be removed in a future release. Please use utf8mb4 instead"
    ));
    assert!(ddl_notice(4079,"'dec8_swedish_ci' is a collation of the deprecated character set dec8. Please consider using utf8mb4 with an appropriate collation instead."));
    assert!(!ddl_notice(4079, "'dec8_swedish_ci' is not supported"));
    assert!(!ddl_notice(
        1287,
        "'dec8' is deprecated and was converted to utf8mb4"
    ));
}
