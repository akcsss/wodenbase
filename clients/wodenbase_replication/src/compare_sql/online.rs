use super::*;
use chrono::NaiveDateTime;
use input::{Event, Inventory};
use mysql::Row;
use session::{sanitized, Session};

pub fn read(task: &Task, inv: &mut Inventory, watch: &Watch) -> Result<()> {
    let timeout = Duration::from_secs(30);
    let mut session = Session::open(task.source_opts.as_ref().unwrap(), timeout, watch)
        .context("collector connection")?;
    session.timed(watch, timeout, |c| {
        for init in [
            "SET NAMES utf8mb4",
            "SET SESSION time_zone='+00:00'",
            "SET SESSION max_execution_time=30000",
        ] {
            c.query_drop(init).map_err(sanitized)?;
        }
        if task.source == Source::SlowTable {
            slow(c, task, inv)
        } else {
            pfs(c, task, inv)
        }
    })
}
fn value<T: mysql::prelude::FromValue>(row: &Row, i: usize) -> Result<T> {
    row.get_opt(i)
        .and_then(Result::ok)
        .context("missing or invalid collector field")
}
fn bytes(row: &Row, i: usize) -> Option<&[u8]> {
    match row.as_ref(i) {
        Some(mysql::Value::Bytes(s)) => Some(s),
        _ => None,
    }
}
fn stream(c: &mut Conn, sql: String, mut add: impl FnMut(Row) -> Result<()>) -> Result<()> {
    let mut query = c
        .query_iter(sql)
        .map_err(sanitized)
        .context("collection query failed; check table privileges and column availability")?;
    query.enable_result_metadata();
    let mut n = 0;
    while let Some(row) = query.next() {
        n += 1;
        if n > 50000 {
            query.abort();
            bail!("collection exceeds 50000 rows; narrow scope")
        }
        if let Err(err) = row.map_err(sanitized).and_then(&mut add) {
            query.abort();
            return Err(err);
        }
    }
    ensure!(
        query
            .completed_result()
            .is_some_and(|ok| ok.warnings() == 0),
        "collection warnings or incomplete result"
    );
    Ok(())
}

fn slow(c: &mut Conn, task: &Task, inv: &mut Inventory) -> Result<()> {
    let (enabled, output, now, version): (u8, String, String, String) = c
        .query_first(
            "SELECT @@global.slow_query_log,@@global.log_output,UTC_TIMESTAMP(6),VERSION()",
        )
        .map_err(sanitized)?
        .context("missing log configuration")?;
    let active =
        enabled != 0 && output.split(',').any(|x| x == "TABLE") && !output.contains("NONE");
    let now = NaiveDateTime::parse_from_str(&now, "%F %T%.f")?.and_utc();
    let until = task.args.until.unwrap_or(now);
    let since = task.args.since.unwrap_or(
        until
            .checked_sub_signed(chrono::Duration::hours(1))
            .context("invalid window")?,
    );
    ensure!(since < until, "invalid slow log window");
    inv.details =
        json!({"active":active,"output":output,"since":since,"until":until,"version":version});
    ensure!(
        active || !task.args.execute,
        "slow log TABLE output disabled; preview historical rows or use slow-file"
    );
    let ms = task.args.min_ms.unwrap_or_default();
    let min = format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3600000,
        ms / 60000 % 60,
        ms / 1000 % 60,
        ms % 1000
    );
    // Only fixed-format timestamps, numbers and hex bytes enter this text query.
    let sql = format!(
        "SELECT start_time,query_time,lock_time,rows_sent,rows_examined,db,thread_id,sql_text
         FROM mysql.slow_log WHERE start_time >= '{}' AND start_time < '{}'
         AND CAST(db AS BINARY)=X'{}' AND query_time >= '{}' LIMIT 50001",
        since.format("%F %T%.6f"),
        until.format("%F %T%.6f"),
        hex::encode(&task.db),
        min
    );
    stream(c, sql, |row| {
        let total = time_ps(&value::<String>(&row, 1)?)?;
        let location = json!({
            "time": value::<String>(&row, 0)?,
            "lock_ps": time_ps(&value::<String>(&row, 2)?)?,
            "rows_sent": value::<u64>(&row, 3)?,
            "rows_examined": value::<u64>(&row, 4)?,
            "thread": value::<u64>(&row, 6)?,
        });
        let raw = bytes(&row, 7).unwrap_or_default();
        let s = std::str::from_utf8(raw);
        let reject = if s.is_err() {
            Some("INVALID_ENCODING")
        } else if raw.len() > policy::MAX_SQL {
            Some("TOO_LONG")
        } else {
            None
        };
        inv.add(
            task,
            Event {
                text: s.unwrap_or_default(),
                count: 1,
                total: Some(total),
                max: Some(total),
                location,
                reject,
            },
        )
    })
    .context("mysql.slow_log; check SELECT and log_output=TABLE")
}

// TIME(6) may exceed 24 hours. Retain subsecond precision in the text protocol.
pub(super) fn time_ps(raw: &str) -> Result<u128> {
    let mut parts = raw.split(':');
    let h = parts.next().context("hours")?.parse::<u32>()?;
    let m = parts.next().context("minutes")?.parse::<u32>()?;
    let seconds = input::ps(parts.next().context("seconds")?)?;
    ensure!(
        h <= 838 && m < 60 && seconds < 60_000_000_000_000 && parts.next().is_none(),
        "invalid TIME"
    );
    Ok((h * 3600 + m * 60) as u128 * 1_000_000_000_000 + seconds)
}

fn pfs(c: &mut Conn, task: &Task, inv: &mut Inventory) -> Result<()> {
    let (enabled, cap, version): (u8, usize, String) = c
        .query_first(
            "SELECT @@performance_schema,@@performance_schema_max_sql_text_length,VERSION()",
        )
        .map_err(sanitized)?
        .context("missing Performance Schema configuration")?;
    ensure!(
        enabled != 0 && cap > 0,
        "Performance Schema or SQL text collection disabled"
    );
    let digest = task.digest();
    let consumer = if digest {
        "statements_digest"
    } else {
        "events_statements_history_long"
    };
    let enabled: Option<String> = c
        .query_first(format!(
            "SELECT ENABLED FROM performance_schema.setup_consumers WHERE NAME='{consumer}'"
        ))
        .map_err(sanitized)
        .context("cannot read setup_consumers")?;
    ensure!(
        enabled.as_deref() == Some("YES"),
        "PFS consumer {consumer} disabled"
    );
    if !digest {
        let size: Option<i64> = c
            .query_first("SELECT @@performance_schema_events_statements_history_long_size")
            .map_err(sanitized)?;
        ensure!(size != Some(0), "history-long size is zero");
    }
    inv.details = json!({"consumer":consumer,"max_sql_text_length":cap,"version":version});
    let db = hex::encode(&task.db);
    let sql = if digest {
        format!("SELECT QUERY_SAMPLE_TEXT,COUNT_STAR,SUM_TIMER_WAIT,MAX_TIMER_WAIT,DIGEST,SUM_ERRORS,FIRST_SEEN,LAST_SEEN,QUERY_SAMPLE_SEEN
        FROM performance_schema.events_statements_summary_by_digest WHERE CAST(SCHEMA_NAME AS BINARY)=X'{db}' LIMIT 50001")
    } else {
        format!("SELECT SQL_TEXT,1,TIMER_WAIT,TIMER_WAIT,DIGEST,ERRORS,THREAD_ID,EVENT_ID,NESTING_EVENT_TYPE,ROWS_SENT,ROWS_EXAMINED
        FROM performance_schema.events_statements_history_long WHERE CAST(CURRENT_SCHEMA AS BINARY)=X'{db}' AND END_EVENT_ID IS NOT NULL LIMIT 50001")
    };
    let mut seen = std::collections::HashSet::new();
    stream(c, sql, |r| {
        let count = value::<u64>(&r, 1)?;
        let total = value::<Option<u64>>(&r, 2)?.map(u128::from);
        let max = value::<Option<u64>>(&r, 3)?.map(u128::from);
        let errors = value::<u64>(&r, 5)?;
        let mut reject = None;
        let location = if digest {
            let d = value::<Option<String>>(&r, 4)?;
            if d.is_none() {
                reject = Some("NULL_DIGEST")
            }
            json!({
                "digest": d,
                "errors": errors,
                "first": value::<Option<String>>(&r, 6)?,
                "last": value::<Option<String>>(&r, 7)?,
                "sample_seen": value::<Option<String>>(&r, 8)?,
            })
        } else {
            let thread = value::<u64>(&r, 6)?;
            let event = value::<u64>(&r, 7)?;
            if !seen.insert((thread, event)) {
                return Ok(());
            }
            let parent = value::<Option<String>>(&r, 8)?;
            if errors > 0 {
                reject = Some("FAILED_EVENT")
            } else if parent.as_deref().is_some_and(|p| p != "TRANSACTION") {
                reject = Some("NESTED_EVENT")
            }
            json!({
                "thread": thread, "event": event, "parent": parent,
                "rows_sent": value::<u64>(&r, 9)?,
                "rows_examined": value::<u64>(&r, 10)?,
            })
        };
        let raw = bytes(&r, 0).unwrap_or_default();
        if raw.is_empty() {
            reject = Some("MISSING_TEXT")
        } else if raw.len() >= cap || raw.ends_with(b"...") || raw.ends_with("…".as_bytes()) {
            reject = Some("TRUNCATED_TEXT")
        }
        let text = std::str::from_utf8(raw).unwrap_or_else(|_| {
            reject = Some("INVALID_ENCODING");
            ""
        });
        inv.add(
            task,
            Event {
                text,
                count,
                total,
                max,
                location,
                reject,
            },
        )
    })
    .context(
        "PFS collection failed; check SELECT access and sample columns, or use another --pfs-mode",
    )
}
