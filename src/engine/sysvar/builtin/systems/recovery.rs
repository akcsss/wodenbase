//! Resource and retention settings whose activation can fail. Each SET has a
//! single commit point. Never publish another group before this one succeeds.
use super::*;
use crate::engine::sysvar::{registry, PersistedVariables};
use std::{path::Path, sync::OnceLock};

fn group(k: Key) -> u8 {
    match k {
        Retained | SlotTimeout => 1,
        BinlogBytes => 2,
        HardLimit => 3,
        WalSize | Reserve | Disk => 4,
        _ => 0,
    }
}
pub(crate) fn special(name: &str) -> bool {
    find(name).is_some_and(|s| group(s.key) != 0 && s.key != Disk)
}
pub(crate) fn context(name: &str) -> bool {
    find(name).is_some_and(|s| matches!(s.key, WalSize | Reserve | BinlogBytes))
}
pub(crate) fn replay_member(name: &str) -> bool {
    special(name) || name == "wb_disk_write_min_free_bytes"
}
pub(crate) fn related(name: &str) -> bool {
    find(name).is_some_and(|s| matches!(s.key, WalSize | Reserve | HardLimit | Disk))
        || name == "wb_buffer_pool_pages"
        || name == "innodb_buffer_pool_size"
}
pub(crate) fn check_group(changes: &[(&str, SetScope, &SysVarValue)]) -> Result<(), QueryError> {
    let Some((name, _, _)) = changes.iter().find(|(k, _, _)| special(k)) else {
        return Ok(());
    };
    let expected = group(find(name).unwrap().key);
    if changes
        .iter()
        .any(|(name, _, _)| find(name).is_none_or(|s| group(s.key) != expected))
    {
        return Err(invalid(
            "apply memory, disk, binlog and native retention policies separately",
        ));
    }
    Ok(())
}

impl Policy {
    pub(crate) fn binlog_limit(&self) -> Option<u64> {
        if self.binlog_unlimited {
            None
        } else {
            self.raw(BinlogBytes).or_else(|| {
                crate::util::env::var("WB_BINLOG_RETENTION_BYTES")
                    .ok()?
                    .parse()
                    .ok()
            })
        }
    }
}

fn disk_values(p: &Policy) -> Result<(u64, u64, u64), QueryError> {
    let s = p.configured(WalSize);
    let r = p.configured(Reserve);
    let low = p.configured(Disk);
    crate::storage::disk_pressure::validate_layout(s, r, low)
        .map_err(|err| invalid(err.message()))?;
    Ok((s, r, low))
}
pub(super) fn apply(
    db: &Database,
    changes: &[(&str, &SysVarValue)],
    p: &Policy,
    save: &mut dyn FnMut() -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let key = changes
        .iter()
        .find_map(|(k, _)| find(k).map(|s| s.key).filter(|k| group(*k) != 0))
        .unwrap();
    match key {
        WalSize | Reserve | Disk => {
            let (s, r, floor) = disk_values(p)?;
            db.apply_disk_layout(s, r, floor, save)
        }
        HardLimit => db.change_memory_limit(p.configured(HardLimit), p.configured(BufferPct), save),
        BinlogBytes => {
            let limit = p.binlog_limit();
            if crate::binlog::preview_retention(limit)["additional_files"]
                .as_u64()
                .is_some_and(|n| n > 0)
            {
                return Err(invalid(
                    "review and purge excess binlog files before lowering retention",
                ));
            }
            save()?;
            crate::binlog::set_retention_bytes(limit)
        }
        Retained | SlotTimeout => {
            let retained = p.configured(Retained);
            let timeout = p.configured(SlotTimeout);
            let plan = crate::repl::preview_retention(db, retained, timeout)?;
            if plan["seed_conflict"].as_bool() == Some(true) {
                return Err(invalid("a base backup or its reconnect lease is active"));
            }
            if plan["additional_losses"].as_u64().is_some_and(|n| n > 0) {
                return Err(invalid("let replicas catch up before reducing retention"));
            }
            save()?;
            crate::repl::set_retention(db, retained, timeout)
        }
        _ => unreachable!(),
    }
}

fn resource_policy(entries: &BTreeMap<String, PersistedEntry>) -> Result<Policy, QueryError> {
    let mut p = Policy::default();
    for k in [HardLimit, WalSize, Reserve, Disk] {
        let name = k.spec().name;
        if let Some(e) = entries.get(name) {
            let v = registry()
                .get(name)
                .unwrap()
                .def
                .data_type
                .coerce(name, SysVarValue::String(e.value.clone()))?;
            p.assign(k, &v)?;
        }
    }
    Ok(p)
}
pub(crate) fn validate_saved(entries: &BTreeMap<String, PersistedEntry>) -> Result<(), QueryError> {
    let p = resource_policy(entries)?;
    disk_values(&p)?;
    let cap = p.configured(HardLimit);
    if cap > 0 {
        let pages = entries
            .get("wb_buffer_pool_pages")
            .map(|e| e.value.parse::<u64>().unwrap_or(0))
            .unwrap_or_else(|| {
                crate::util::env::var("WB_BUFFER_POOL_PAGES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0)
            });
        let bytes = entries
            .get("innodb_buffer_pool_size")
            .and_then(|e| e.value.parse::<u64>().ok())
            .unwrap_or(0);
        if (if pages == 0 && bytes == 0 {
            1024
        } else {
            pages
        })
        .saturating_mul(crate::storage::PAGE_SIZE as u64)
        .max(bytes)
            > cap.saturating_mul(1024 * 1024)
        {
            return Err(invalid("saved buffer pool exceeds memory_limit"));
        }
    }
    Ok(())
}

// Read exactly the server's node-local resource overrides before the first
// recovery reserve probe. Backup workspaces never install this overlay.
static RETENTION_UNREADABLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub(crate) fn retention_unreadable() -> bool {
    RETENTION_UNREADABLE.load(std::sync::atomic::Ordering::Acquire)
}
static STARTUP_PAGES: OnceLock<u64> = OnceLock::new();
pub(crate) fn early_pages() -> Option<u64> {
    STARTUP_PAGES.get().copied()
}
static EARLY: OnceLock<Policy> = OnceLock::new();
pub(crate) fn early(k: Key) -> Option<u64> {
    EARLY.get()?.raw(k)
}
pub fn stage_resources(dir: &Path) -> Result<(), QueryError> {
    let store = PersistedVariables::open_or_default(&dir.join("system"));
    if store.check_writable().is_err() {
        // Preserve diagnostic startup with persistence disabled. Never
        // assume that losing the saved entries authorizes a log purge.
        RETENTION_UNREADABLE.store(true, std::sync::atomic::Ordering::Release);
        return Ok(());
    }
    let entries = store
        .snapshot()
        .into_iter()
        .map(|e| (e.name.clone(), e))
        .collect();
    let p = resource_policy(&entries)?;
    if p.raw(HardLimit).is_some() {
        let explicit = entries
            .get("wb_buffer_pool_pages")
            .and_then(|e| {
                if e.value == "AUTO" {
                    Some(0)
                } else {
                    e.value.parse::<u64>().ok().filter(|n| *n > 0)
                }
            })
            .or_else(|| {
                entries
                    .get("innodb_buffer_pool_size")
                    .and_then(|e| e.value.parse::<u64>().ok())
                    .map(|n| n / crate::storage::PAGE_SIZE as u64)
            });
        if let Some(n) = explicit {
            let _ = STARTUP_PAGES.set(n);
        }
    }
    if [WalSize, Reserve, Disk]
        .into_iter()
        .any(|k| p.raw(k).is_some())
    {
        disk_values(&p)?;
    }
    if let Some(mb) = p.raw(HardLimit) {
        crate::engine::executor::mem_budget::stage_hard_limit(mb);
    }
    EARLY
        .set(p)
        .map_err(|_| invalid("resources already staged"))
}

pub(crate) fn replay(
    db: &Database,
    entries: &[PersistedEntry],
    session: &crate::engine::SessionContext,
) {
    for id in 1..=4 {
        let selected: Vec<_> = entries
            .iter()
            .filter(|e| replay_member(&e.name) && group(find(&e.name).unwrap().key) == id)
            .collect();
        if selected.is_empty() {
            continue;
        }
        let result = (|| {
            let mut changes = Vec::new();
            for e in &selected {
                let value = registry().validate(
                    &e.name,
                    SetScope::Global,
                    session,
                    Some(db),
                    SysVarValue::String(e.value.clone()),
                )?;
                changes.push((e.name.as_str(), value));
            }
            let refs: Vec<_> = changes.iter().map(|(k, v)| (*k, v)).collect();
            publish(&refs, Some(db), || {})
        })();
        if let Err(err) = result {
            crate::util::logging::log_message(format_args!(
                "persisted recovery group {id} rejected, error {}",
                err.code()
            ));
        } else {
            for e in selected {
                registry().startup_provenance(
                    &e.name,
                    "PERSISTED",
                    Some(db.persisted_variables().file_path().display().to_string()),
                );
            }
        }
    }
}

pub(crate) fn retention_key(name: &str) -> bool {
    find(name).is_some_and(|s| matches!(s.key, Retained | SlotTimeout | BinlogBytes))
}
pub(crate) fn preview(
    db: &Database,
    values: &[(String, SysVarValue)],
) -> Result<serde_json::Value, QueryError> {
    let changes: Vec<_> = values
        .iter()
        .map(|(name, value)| (name.as_str(), SetScope::Global, value))
        .collect();
    check_group(&changes)?;
    let mut policy = (**current()).clone();
    for (name, value) in values {
        let key = find(name)
            .ok_or_else(|| invalid("unknown retention policy"))?
            .key;
        policy.assign(key, value)?;
    }
    if values
        .iter()
        .any(|(n, _)| find(n).is_some_and(|s| s.key == BinlogBytes))
    {
        Ok(crate::binlog::preview_retention(policy.binlog_limit()))
    } else {
        crate::repl::preview_retention(
            db,
            policy.configured(Retained),
            policy.configured(SlotTimeout),
        )
    }
}
