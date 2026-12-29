//! Overrides are process-wide. The counters and startup fallback belong to
//! the service accepting the work, including embedded servers.
use super::super::{DataType, Registry, Scope, SysVar, SysVarDef, SysVarValue};
use crate::types::QueryError;
use parking_lot::RwLock;

pub(crate) const PER_KEY: &str = "wb_rest_max_sessions_per_key";
const MAX: usize = 1 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    Connections,
    Sessions,
    PerKey,
    Execution,
    Mcp,
    Replicas,
    Backups,
}
use Limit::*;

struct Spec {
    limit: Limit,
    name: &'static str,
    aliases: &'static [&'static str],
    env: &'static str,
    default: usize,
    max: usize,
    doc: &'static str,
}

macro_rules! spec {
    ($limit:ident, $name:literal, $env:literal, $default:expr, $max:expr, $doc:literal) => {
        Spec {
            limit: $limit,
            name: concat!("wb_", $name),
            aliases: &[$name],
            env: $env,
            default: $default,
            max: $max,
            doc: $doc,
        }
    };
}

const SPECS: [Spec; 7] = [
    spec!(
        Connections,
        "rest_max_connections",
        "WB_REST_MAX_CONNECTIONS",
        512,
        MAX,
        "REST and MCP connections across both listeners, subject to the file limit."
    ),
    spec!(
        Sessions,
        "rest_max_sessions",
        "WB_REST_MAX_SESSIONS",
        256,
        MAX,
        "Total temporary and persistent API sessions."
    ),
    spec!(
        PerKey,
        "rest_max_sessions_per_key",
        "WB_REST_MAX_SESSIONS_PER_KEY",
        0,
        MAX,
        "Sessions per API key. AUTO follows the total session limit."
    ),
    spec!(
        Execution,
        "rest_max_inflight",
        "WB_REST_MAX_INFLIGHT",
        64,
        MAX,
        "Shared API session initialization and SQL execution permits."
    ),
    spec!(
        Mcp,
        "mcp_max_inflight",
        "WB_MCP_MAX_INFLIGHT",
        16,
        MAX,
        "MCP SQL calls including result delivery."
    ),
    spec!(
        Replicas,
        "repl_max_connections",
        "WB_REPL_MAX_CONNECTIONS",
        16,
        1024,
        "Native replication connections on the source."
    ),
    spec!(
        Backups,
        "repl_max_base_backups",
        "WB_REPL_MAX_BASE_BACKUPS",
        1,
        16,
        "Concurrent native replication base backup transfers."
    ),
];

fn find(name: &str) -> Option<&'static Spec> {
    SPECS
        .iter()
        .find(|s| s.name == name || s.aliases.contains(&name))
}
pub(crate) fn is_setting(name: &str) -> bool {
    find(name).is_some()
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Policy {
    values: [Option<usize>; SPECS.len()],
    pub version: u64,
}

static POLICY: RwLock<Policy> = RwLock::new(Policy {
    values: [None; SPECS.len()],
    version: 0,
});

pub(crate) fn read() -> parking_lot::RwLockReadGuard<'static, Policy> {
    POLICY.read()
}

impl Policy {
    pub fn get(&self, limit: Limit, fallback: usize) -> usize {
        self.values[limit as usize].unwrap_or(fallback)
    }

    pub fn requested(&self, limit: Limit) -> usize {
        self.values[limit as usize].unwrap_or_else(|| {
            let s = &SPECS[limit as usize];
            crate::util::env::var(s.env)
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .map(|n| n.clamp(1, s.max as u64) as usize)
                .unwrap_or(s.default)
        })
    }
}

impl Limit {
    pub fn name(self) -> &'static str {
        SPECS[self as usize].aliases[0]
    }

    fn value(self, n: usize) -> SysVarValue {
        if self == PerKey {
            SysVarValue::String(if n == 0 { "AUTO".into() } else { n.to_string() })
        } else {
            SysVarValue::UInt(n as u64)
        }
    }
}

// Store the mode itself so replay under a different total can derive a new quota.
pub(crate) fn coerce_per_key(raw: SysVarValue) -> Result<SysVarValue, QueryError> {
    if raw
        .as_str()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("AUTO"))
    {
        return Ok(PerKey.value(0));
    }
    let n = DataType::UInt {
        min: 1,
        max: MAX as u64,
    }
    .coerce(PER_KEY, raw)?;
    Ok(PerKey.value(n.as_u64().unwrap() as usize))
}

// The registry calls this only after coercion, permission checks and any
// durable write. Under the write lock only merge the named, validated fields.
pub(crate) fn apply(changes: &[(&str, &SysVarValue)]) {
    let mut policy = POLICY.write();
    for &(name, value) in changes {
        let limit = find(name).expect("registered admission setting").limit;
        let n = if limit == PerKey {
            match value.as_str().expect("coerced API key quota") {
                "AUTO" => 0,
                raw => raw.parse().expect("canonical API key quota"),
            }
        } else {
            value.as_u64().expect("coerced admission limit") as usize
        };
        policy.values[limit as usize] = Some(n);
    }
    policy.version = policy.version.wrapping_add(1);
}

fn validate_replica_limit(db: Option<&crate::storage::Database>, n: u64) -> Result<(), QueryError> {
    use crate::repl::config::{ReplConfig, ReplMode};
    // Replay precedes init_global. Use the same normalized startup settings.
    let manager = crate::repl::global_manager();
    let startup;
    let config = if let Some(manager) = manager.as_ref() {
        manager.config()
    } else {
        startup = ReplConfig::from_env();
        &startup
    };
    if config.mode == ReplMode::SemiSync && n < u64::from(config.semi_sync_wait_count) {
        return Err(crate::error::catalog::ER_WRONG_VALUE_FOR_VAR.error(
            "wb_repl_max_connections cannot be lower than the native semi-sync wait count",
        ));
    }
    if let Some(db) = db {
        let sync = db.sequence_sync_config();
        if sync.remote_apply && n < sync.replicas.len() as u64 {
            let local = match manager {
                Some(manager) => Some(manager.role_snapshot().node_uuid),
                None => crate::repl::role::load(db.data_dir())
                    .ok()
                    .flatten()
                    .map(|s| s.node_uuid),
            };
            let required = sync
                .replicas
                .iter()
                .filter(|id| Some(*id) != local.as_ref())
                .count();
            if n < required as u64 {
                return Err(crate::error::catalog::ER_WRONG_VALUE_FOR_VAR.error(
                    "wb_repl_max_connections cannot accommodate the required remote sequence replicas",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn register(reg: &mut Registry) {
    for spec in &SPECS {
        let limit = spec.limit;
        let ty = if limit == PerKey {
            DataType::String { max_len: None }
        } else {
            DataType::UInt {
                min: 1,
                max: spec.max as u64,
            }
        };
        let mut var = SysVar::settable(
            SysVarDef::new(spec.name, Scope::Global, ty)
                .with_aliases(spec.aliases)
                .with_doc(spec.doc),
            move |ctx| {
                let policy = ctx.admission.copied().unwrap_or_else(|| *read());
                limit.value(policy.requested(limit))
            },
            move |_, value| {
                apply(&[(spec.name, &value)]);
                Ok(())
            },
        )
        .with_default(limit.value(spec.default));
        if limit == Replicas {
            var = var.with_validation(|ctx, value| {
                validate_replica_limit(ctx.db, value.as_u64().unwrap())
            });
        }
        reg.register(var);
    }
}
