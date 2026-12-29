//! Node-wide limits. Keep startup values immutable and publish SQL overrides
//! separately so embedded listeners retain their supplied config until SET.
use super::super::{
    DataType, PersistedEntry, Registry, Scope, SetScope, SysVar, SysVarDef, SysVarValue,
};
use crate::types::QueryError;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};

pub(crate) struct Limit {
    name: &'static str,
    aliases: &'static [&'static str],
    env: &'static str,
    default: u64,
    min: u64,
    max: u64,
    value: OnceLock<AtomicU64>,
}

impl Limit {
    pub(crate) fn startup(&self) -> u64 {
        crate::util::env::var(self.env)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(self.default)
    }

    // Embedded callers can bypass server bootstrap. Keep rejecting invalid
    // HTTP and replication settings at the point of use for those callers.
    pub(crate) fn checked(&self) -> Result<u64, ()> {
        if let Some(v) = self.value.get() {
            return Ok(v.load(Ordering::Relaxed));
        }
        match crate::util::env::var(self.env) {
            Err(std::env::VarError::NotPresent) => Ok(self.default),
            Ok(raw) => raw
                .parse::<u64>()
                .ok()
                .filter(|n| (self.min..=self.max).contains(n))
                .ok_or(()),
            Err(_) => Err(()),
        }
    }

    pub(crate) fn runtime(&self) -> Option<u64> {
        self.value.get().map(|v| v.load(Ordering::Relaxed))
    }

    pub(crate) fn get_or(&self, fallback: u64) -> u64 {
        self.runtime().unwrap_or(fallback)
    }

    pub(crate) fn get(&self) -> u64 {
        self.value
            .get()
            .map_or_else(|| self.startup(), |v| v.load(Ordering::Relaxed))
    }

    fn set(&self, value: u64) {
        self.value
            .get_or_init(|| AtomicU64::new(value))
            .store(value, Ordering::Relaxed);
    }
}

// Generate the canonical name and file-name alias together. Only the
// canonical name is listed by SHOW and stored in mysqld-auto.cnf.
macro_rules! limits {
    ($($id:ident: $name:literal, $env:literal, $default:expr, $min:expr, $max:expr, $doc:literal;)+) => {
        $(
            pub(crate) static $id: Limit = Limit {
                name: concat!("wb_", $name),
                aliases: &[$name],
                env: $env,
                default: $default,
                min: $min,
                max: $max,
                value: OnceLock::new(),
            };
        )+
        const ALL: &[(&Limit, &str)] = &[$((&$id, $doc)),+];
    };
}

limits! {
    FILE_CACHE: "buffer_pool_file_cache_max", "WB_BUFFER_POOL_FILE_CACHE_MAX", 1024, 0, usize::MAX as u64,
        "Requested file handle cache capacity. Zero removes the cache bound.";
    SLOW_SQL: "slow_sql_ms", "WB_SLOW_SQL_MS", crate::engine::QueryLogConfig::DEFAULT_SLOW_SQL_MS, 0, u64::MAX,
        "Diagnostic slow SQL threshold in milliseconds, independent of long_query_time.";
    BACKUP_FREEZE: "backup_freeze_budget_ms", "WB_BACKUP_FREEZE_BUDGET_MS", 1000, 1, 30_000,
        "Budget for the next final backup freeze, in milliseconds.";
    RESULT: "session_result_limit_bytes", "WB_SESSION_RESULT_LIMIT", 0, 0, u64::MAX,
        "Retained response bytes per session. Zero disables the limit.";
    TEMP_TABLES: "session_temp_table_limit", "WB_SESSION_TEMP_TABLE_LIMIT", 1024, 0, u64::MAX,
        "Temporary table count for new sessions. Zero disables the limit.";
    TEMP_STORAGE: "session_temp_storage_limit_bytes", "WB_SESSION_TEMP_STORAGE_LIMIT", 1 << 30, 0, u64::MAX,
        "Temporary table storage bytes for new sessions. Zero disables the limit.";
    TEMP_UNDO: "session_temp_undo_limit_bytes", "WB_SESSION_TEMP_UNDO_LIMIT", 64 << 20, 0, u64::MAX,
        "Temporary table undo bytes for new sessions. Zero disables the limit.";
    HTTP_CALLS: "http_max_calls_per_statement", "WB_HTTP_MAX_CALLS_PER_STATEMENT", 1024, 1, 1_000_000,
        "Maximum outbound HTTP attempts per statement.";
    HTTP_HEADERS: "http_max_header_bytes", "WB_HTTP_MAX_HEADER_BYTES", 64 << 10, 1, 1 << 20,
        "Maximum outbound HTTP request or response header bytes.";
    HTTP_REQUEST: "http_max_request_bytes", "WB_HTTP_MAX_REQUEST_BYTES", 4 << 20, 1, 64 << 20,
        "Maximum outbound HTTP request body bytes.";
    HTTP_RESPONSE: "http_max_response_bytes", "WB_HTTP_MAX_RESPONSE_BYTES", 4 << 20, 1, 64 << 20,
        "Maximum outbound HTTP response body bytes.";
    REST_JSON: "rest_max_json_response_bytes", "WB_REST_MAX_JSON_RESPONSE_BYTES", 16 << 20, 1024, 1 << 30,
        "Maximum REST JSON response or single NDJSON row size in bytes.";
    MCP_ROWS: "mcp_max_result_rows", "WB_MCP_MAX_RESULT_ROWS", 1000, 1, 1 << 30,
        "Maximum rows in an MCP SQL result.";
    MCP_BYTES: "mcp_max_result_bytes", "WB_MCP_MAX_RESULT_BYTES", 1 << 20, 8192, 1 << 30,
        "Maximum MCP tool result bytes, including the envelope.";
    BACKUP_DRAIN: "repl_base_backup_drain_ms", "WB_REPL_BASE_BACKUP_DRAIN_MS", 3000, 0, 3_600_000,
        "Time in milliseconds to drain writers for a new native base backup.";
    REST_DEFAULT: "rest_default_timeout_ms", "WB_REST_DEFAULT_TIMEOUT_MS", 30_000, 1, 1 << 30,
        "Default REST and MCP SQL request timeout in milliseconds.";
    REST_MAX: "rest_max_timeout_ms", "WB_REST_MAX_TIMEOUT_MS", 300_000, 1, 1 << 30,
        "Maximum REST and MCP SQL request timeout in milliseconds.";
}

// REST and MCP must see one consistent pair, including during concurrent SET.
static TIMEOUTS: parking_lot::RwLock<()> = parking_lot::RwLock::new(());
pub(crate) fn timeouts(default: u64, max: u64) -> (u64, u64) {
    let _guard = TIMEOUTS.read();
    (REST_DEFAULT.get_or(default), REST_MAX.get_or(max))
}

fn check_timeouts(default: u64, max: u64) -> Result<(), QueryError> {
    if default > max {
        return Err(crate::error::catalog::ER_WRONG_VALUE_FOR_VAR
            .error("wb_rest_default_timeout_ms cannot exceed wb_rest_max_timeout_ms"));
    }
    Ok(())
}

fn persisted_pair<'a>(get: impl Fn(&str) -> Option<&'a PersistedEntry>) -> (u64, u64) {
    let effective = |limit: &Limit| {
        get(limit.name)
            .and_then(|e| e.value.parse().ok())
            .unwrap_or_else(|| limit.startup())
    };
    (effective(&REST_DEFAULT), effective(&REST_MAX))
}

pub(crate) fn check_persisted_timeouts(
    name: &str,
    entries: &std::collections::BTreeMap<String, PersistedEntry>,
) -> Result<(), QueryError> {
    if name == REST_DEFAULT.name || name == REST_MAX.name {
        let (default, max) = persisted_pair(|key| entries.get(key));
        check_timeouts(default, max)?;
    }
    Ok(())
}

// Check both sequences before a multi-variable SET can apply an earlier
// assignment. The actual writers recheck under their respective locks.
pub(crate) fn preflight_timeouts<'a>(
    db: &crate::storage::Database,
    assignments: impl Iterator<Item = (&'a str, SetScope, &'a SysVarValue)>,
) -> Result<(), QueryError> {
    let mut runtime = None;
    let mut persisted = None;
    for (name, scope, value) in assignments {
        let is_default = match name.strip_prefix("wb_").unwrap_or(name) {
            "rest_default_timeout_ms" => true,
            "rest_max_timeout_ms" => false,
            _ => continue,
        };
        let update = |pair: &mut (u64, u64)| {
            let n = value.as_u64().expect("validated timeout");
            if is_default {
                pair.0 = n;
            } else {
                pair.1 = n;
            }
            check_timeouts(pair.0, pair.1)
        };
        if !scope.is_persist_only() {
            update(
                runtime.get_or_insert_with(|| timeouts(REST_DEFAULT.startup(), REST_MAX.startup())),
            )?;
        }
        if scope.is_persist() {
            update(persisted.get_or_insert_with(|| {
                let entries = db.persisted_variables().snapshot();
                persisted_pair(|key| entries.iter().find(|e| e.name == key))
            }))?;
        }
    }
    Ok(())
}

// When both persisted values exceed the old maximum, replay the new
// maximum before the default. Decreases use the normal lexical order.
pub(crate) fn replay_max_first(entry: &PersistedEntry) -> bool {
    entry.name == REST_MAX.name
        && entry
            .value
            .parse::<u64>()
            .is_ok_and(|max| max > REST_MAX.get())
}

pub(super) fn register(reg: &mut Registry) {
    for &(limit, doc) in ALL {
        reg.register(
            SysVar::settable(
                SysVarDef::new(
                    limit.name,
                    Scope::Global,
                    DataType::UInt {
                        min: limit.min,
                        max: limit.max,
                    },
                )
                .with_aliases(limit.aliases)
                .with_doc(doc),
                move |_| SysVarValue::UInt(limit.get()),
                move |_, value| {
                    let n = value.as_u64().expect("validated unsigned integer");
                    if limit.name == REST_DEFAULT.name || limit.name == REST_MAX.name {
                        let _guard = TIMEOUTS.write();
                        if limit.name == REST_DEFAULT.name {
                            check_timeouts(n, REST_MAX.get())?;
                        } else {
                            check_timeouts(REST_DEFAULT.get(), n)?;
                        }
                        limit.set(n);
                    } else {
                        limit.set(n);
                    }
                    Ok(())
                },
            )
            .with_default(SysVarValue::UInt(limit.default)),
        );
    }
}
