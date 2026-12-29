//! Execution settings with one immutable snapshot per classification or query.
//! Validate the final pair, not a transient combination of old and new values.
use super::super::{DataType, PersistedEntry, Registry, Scope, SysVar, SysVarDef, SysVarValue};
use crate::types::QueryError;
use crate::util::workload;
use std::collections::BTreeMap;
use std::sync::Arc;

const HIGH: &str = "wb_workload_high_cost_limit";
const NORMAL: &str = "wb_workload_normal_cost_limit";

pub(crate) const MEMORY: &str = "wb_hash_join_mem_limit_mb";
const PARTITIONS: &str = "wb_hash_join_grace_partitions";
const DEPTH: &str = "wb_hash_join_grace_max_depth";
const WORK_AREA: &str = "wb_hash_join_work_area";
const FALLBACK: &str = "wb_hash_join_fallback";
const MIB: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HashJoinPolicy {
    pub mem_limit_bytes: Option<u64>,
    pub partitions: u32,
    pub depth: u32,
    pub work_area: bool,
    pub fallback_error: bool,
}

impl HashJoinPolicy {
    fn load() -> Self {
        let number = |key: &str| crate::util::env::var(key).ok()?.parse::<u64>().ok();
        Self {
            mem_limit_bytes: number("WB_HASH_JOIN_MEM_LIMIT_MB").and_then(|n| n.checked_mul(MIB)),
            partitions: number("WB_HASH_JOIN_GRACE_PARTITIONS")
                .filter(|n| (2..=256).contains(n))
                .unwrap_or(128) as u32,
            depth: number("WB_HASH_JOIN_GRACE_MAX_DEPTH")
                .filter(|n| (1..=8).contains(n))
                .unwrap_or(4) as u32,
            work_area: crate::util::env::flag("WB_HASH_JOIN_WORK_AREA", true),
            fallback_error: crate::util::env::var("WB_HASH_JOIN_FALLBACK")
                .is_ok_and(|s| s.eq_ignore_ascii_case("error")),
        }
    }

    fn startup() -> Self {
        #[cfg(not(test))]
        {
            static CONFIG: std::sync::OnceLock<HashJoinPolicy> = std::sync::OnceLock::new();
            *CONFIG.get_or_init(Self::load)
        }
        #[cfg(test)]
        Self::load()
    }
}

// AUTO must survive SET DEFAULT and file replay without colliding with a
// zero-byte cap. Normalize before persisting, including PERSIST_ONLY.
pub(crate) fn coerce_memory(value: SysVarValue) -> Result<SysVarValue, QueryError> {
    let raw = match value {
        SysVarValue::UInt(n) => n.to_string(),
        SysVarValue::Int(n) => n.to_string(),
        SysVarValue::String(s) => s.trim().to_owned(),
        _ => return Err(super::super::wrong_type_for_var(MEMORY)),
    };
    if raw.eq_ignore_ascii_case("AUTO") {
        return Ok(SysVarValue::String("AUTO".into()));
    }
    let n = raw
        .parse::<u64>()
        .ok()
        .filter(|n| {
            n.checked_mul(MIB)
                .is_some_and(|bytes| usize::try_from(bytes).is_ok())
        })
        .ok_or_else(|| super::super::wrong_value_for_var(MEMORY, &raw))?;
    Ok(SysVarValue::String(n.to_string()))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    pub hash_join: HashJoinPolicy,
    pub workload: workload::Config,
}

impl Policy {
    fn startup() -> Self {
        Self {
            workload: workload::startup_config(),
            hash_join: HashJoinPolicy::startup(),
        }
    }

    fn assign(&mut self, name: &str, value: &SysVarValue) -> Result<(), QueryError> {
        match name {
            HIGH => self.workload.high_limit = value.as_f64().unwrap(),
            NORMAL => self.workload.normal_limit = value.as_f64().unwrap(),
            MEMORY => {
                self.hash_join.mem_limit_bytes = match value.as_str() {
                    Some("AUTO") => None,
                    Some(raw) => Some(
                        raw.parse::<u64>()
                            .ok()
                            .and_then(|n| n.checked_mul(MIB))
                            .ok_or_else(|| super::super::wrong_value_for_var(MEMORY, raw))?,
                    ),
                    None => return Err(super::super::wrong_type_for_var(MEMORY)),
                };
            }
            PARTITIONS => self.hash_join.partitions = value.as_u64().unwrap() as u32,
            DEPTH => self.hash_join.depth = value.as_u64().unwrap() as u32,
            WORK_AREA => self.hash_join.work_area = value.as_bool().unwrap(),
            FALLBACK => self.hash_join.fallback_error = value.as_str() == Some("error"),
            _ => return Err(super::super::unknown_system_variable(name)),
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), QueryError> {
        if self.workload.high_limit >= self.workload.normal_limit {
            return Err(crate::error::catalog::ER_WRONG_VALUE_FOR_VAR.error(
                "wb_workload_high_cost_limit must be less than wb_workload_normal_cost_limit",
            ));
        }
        Ok(())
    }
}

pub(crate) fn is_cost(name: &str) -> bool {
    matches!(name, HIGH | NORMAL)
}

pub(crate) fn is_setting(name: &str) -> bool {
    matches!(
        name.strip_prefix("wb_").unwrap_or(name),
        "workload_high_cost_limit"
            | "workload_normal_cost_limit"
            | "hash_join_mem_limit_mb"
            | "hash_join_grace_partitions"
            | "hash_join_grace_max_depth"
            | "hash_join_work_area"
            | "hash_join_fallback"
    )
}

static ACTIVE: std::sync::OnceLock<arc_swap::ArcSwap<Policy>> = std::sync::OnceLock::new();

pub(crate) fn current() -> Policy {
    ACTIVE
        .get()
        .map_or_else(Policy::startup, |slot| **slot.load())
}

pub(crate) fn candidate(changes: &[(&str, &SysVarValue)]) -> Result<Policy, QueryError> {
    let mut policy = current();
    for &(name, value) in changes {
        policy.assign(name, value)?;
    }
    policy.validate()?;
    Ok(policy)
}

// Persistence acquires its entries lock before calling this function.
// No I/O or session locks are taken while publishing a new snapshot.
pub(crate) fn apply(changes: &[(&str, &SysVarValue)]) -> Result<(), QueryError> {
    apply_after(changes, || Ok(()))
}
pub(crate) fn apply_after(
    changes: &[(&str, &SysVarValue)],
    prepare: impl FnOnce() -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    if changes.is_empty() {
        return prepare();
    }
    static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = WRITER.lock();
    let next = candidate(changes)?;
    prepare()?;
    ACTIVE
        .get_or_init(|| arc_swap::ArcSwap::from_pointee(Policy::startup()))
        .store(Arc::new(next));
    Ok(())
}

pub(crate) fn validate_persisted(
    entries: &BTreeMap<String, PersistedEntry>,
) -> Result<(), QueryError> {
    let mut policy = Policy::startup();
    for name in [HIGH, NORMAL] {
        if let Some(entry) = entries.get(name) {
            let value = COST_TYPE.coerce(name, SysVarValue::String(entry.value.clone()))?;
            policy.assign(name, &value)?;
        }
    }
    policy.validate()
}

const COST_TYPE: DataType = DataType::Double {
    min: 0.0,
    max: f64::MAX,
};

pub(super) fn register(reg: &mut Registry) {
    let joins: &[(
        &'static str,
        &'static [&'static str],
        DataType,
        SysVarValue,
        &'static str,
    )] = &[
        (
            MEMORY,
            &["hash_join_mem_limit_mb"],
            DataType::String { max_len: None },
            SysVarValue::String("AUTO".into()),
            "Per-operator MiB. AUTO follows the live budget, zero forces spill.",
        ),
        (
            PARTITIONS,
            &["hash_join_grace_partitions"],
            DataType::UInt { min: 2, max: 256 },
            SysVarValue::UInt(128),
            "Upper bound on Grace hash join partition count.",
        ),
        (
            DEPTH,
            &["hash_join_grace_max_depth"],
            DataType::UInt { min: 1, max: 8 },
            SysVarValue::UInt(4),
            "Maximum Grace hash join recursion depth.",
        ),
        (
            WORK_AREA,
            &["hash_join_work_area"],
            DataType::Bool,
            SysVarValue::Bool(true),
            "Use shared work-area grants for hash join.",
        ),
        (
            FALLBACK,
            &["hash_join_fallback"],
            DataType::Enum {
                values: &["chunked", "error"],
            },
            SysVarValue::String("chunked".into()),
            "Hash join overflow strategy.",
        ),
    ];
    for &(name, aliases, ref ty, ref default, doc) in joins {
        reg.register(
            SysVar::settable(
                SysVarDef::new(name, Scope::Global, ty.clone())
                    .with_aliases(aliases)
                    .with_doc(doc),
                move |ctx| {
                    let join = ctx.execution.copied().unwrap_or_else(current).hash_join;
                    match name {
                        MEMORY => SysVarValue::String(
                            join.mem_limit_bytes
                                .map_or_else(|| "AUTO".into(), |n| (n / MIB).to_string()),
                        ),
                        PARTITIONS => SysVarValue::UInt(join.partitions.into()),
                        DEPTH => SysVarValue::UInt(join.depth.into()),
                        WORK_AREA => SysVarValue::Bool(join.work_area),
                        FALLBACK => SysVarValue::String(
                            if join.fallback_error {
                                "error"
                            } else {
                                "chunked"
                            }
                            .into(),
                        ),
                        _ => unreachable!(),
                    }
                },
                move |_, v| apply(&[(name, &v)]),
            )
            .with_default(default.clone()),
        );
    }

    for (name, aliases, default, doc) in [
        (
            HIGH,
            &["workload_high_cost_limit"] as &'static [&'static str],
            100.0,
            "Inclusive upper cost for HIGH admission.",
        ),
        (
            NORMAL,
            &["workload_normal_cost_limit"],
            10_000.0,
            "Inclusive upper cost for NORMAL admission.",
        ),
    ] {
        reg.register(
            SysVar::settable(
                SysVarDef::new(name, Scope::Global, COST_TYPE)
                    .with_aliases(aliases)
                    .with_doc(doc),
                move |ctx| {
                    let cost = ctx.execution.copied().unwrap_or_else(current).workload;
                    SysVarValue::Double(if name == HIGH {
                        cost.high_limit
                    } else {
                        cost.normal_limit
                    })
                },
                move |_, value| apply(&[(name, &value)]),
            )
            .with_default(SysVarValue::Double(default)),
        );
    }
}
