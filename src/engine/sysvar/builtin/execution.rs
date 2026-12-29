//! Execution settings with one immutable snapshot per classification or query.
//! Validate the final pair, not a transient combination of old and new values.
use super::super::{DataType, PersistedEntry, Registry, Scope, SysVar, SysVarDef, SysVarValue};
use crate::types::QueryError;
use crate::util::workload;
use std::collections::BTreeMap;
use std::sync::Arc;

const HIGH: &str = "wb_workload_high_cost_limit";
const NORMAL: &str = "wb_workload_normal_cost_limit";

#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    pub workload: workload::Config,
}

impl Policy {
    fn startup() -> Self {
        Self {
            workload: workload::startup_config(),
        }
    }

    fn assign(&mut self, name: &str, value: &SysVarValue) -> Result<(), QueryError> {
        match name {
            HIGH => self.workload.high_limit = value.as_f64().unwrap(),
            NORMAL => self.workload.normal_limit = value.as_f64().unwrap(),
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
        "workload_high_cost_limit" | "workload_normal_cost_limit"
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
    static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = WRITER.lock();
    let next = candidate(changes)?;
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
