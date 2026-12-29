//! System policies. Readers take immutable snapshots, and a writer builds the
//! full candidate before doing resource work. Server and embedded defaults
//! remain independent until the first explicit change to a given key.
use super::super::{
    Access, DataType, PersistedEntry, Registry, Scope, SetScope, SysVar, SysVarDef, SysVarValue,
};
use crate::{storage::Database, types::QueryError};
use arc_swap::ArcSwap;
use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

pub(crate) mod recovery;
const PLUGINS: &[&str] = &[
    "caching_sha2_password",
    "mysql_native_password",
    "sha256_password",
];
const MODES: &[&str] = &["async", "semi_sync"];
#[derive(Clone, Copy)]
enum Kind {
    Number(u64, u64),
    Auto(u64),
    Switch,
    Choice(&'static [&'static str]),
    DegreeValue,
    ByteLimit,
    OriginList,
}
use Kind::*;
struct Spec {
    key: Key,
    name: &'static str,
    aliases: &'static [&'static str],
    env: &'static str,
    default: u64,
    kind: Kind,
}
macro_rules! settings{
    ($($key:ident=>($name:literal,$env:literal,$default:expr,$ty:expr),)*)=>{
        #[derive(Clone,Copy,Debug,PartialEq,Eq)]
        pub(crate) enum Key{$($key,)*}
        static SPECS:&[Spec]=&[$(Spec{key:Key::$key,name:concat!("wb_",$name),aliases:&[$name],env:$env,default:$default,kind:$ty},)*];
    }
}
settings! {
    Degree => ("parallel_degree", "WB_PARALLEL_DEGREE", 4, DegreeValue),
    Disable => ("parallel_disable", "WB_PARALLEL_DISABLE", 0, Switch),
    Priority => ("workload_priority_enabled", "WB_WORKLOAD_PRIORITY_ENABLED", 1, Switch),
    BackupQueue => ("backup_queue_capacity", "WB_BACKUP_QUEUE_CAPACITY", 64, Number(1,256)),
    BackupWorkers => ("backup_workers", "WB_BACKUP_WORKERS", 2, Number(1,8)),
    Io => ("buffer_pool_io_threads", "WB_BUFFER_POOL_IO_THREADS", 0, Auto(16)),
    Event => ("event_workers", "WB_EVENT_WORKERS", 0, Auto(32)),
    BufferPct => ("buffer_pool_pct", "WB_BUFFER_POOL_PCT", 0, Auto(100)),
    ExecutorPct => ("executor_memory_pct", "WB_EXECUTOR_MEMORY_PCT", 30, Number(1,100)),
    LockWait => ("lock_wait_ms", "WB_LOCK_WAIT_MS", 30000, Number(0,u64::MAX)),
    QueryPct => ("query_mem_quota_pct", "WB_QUERY_MEM_QUOTA_PCT", 42, Number(1,100)),
    QueueBytes => ("repl_apply_queue_bytes", "WB_REPL_APPLY_QUEUE_BYTES", 16777216, Number(65536,1<<30)),
    ApplyWorkers => ("repl_apply_workers", "WB_REPL_APPLY_WORKERS", 1, Number(1,16)),
    Chunk => ("repl_chunk_bytes", "WB_REPL_CHUNK_BYTES", 1048576, Number(4096,(64<<20)-1024)),
    Heartbeat => ("repl_heartbeat_ms", "WB_REPL_HEARTBEAT_MS", 1000, Number(1,60000)),
    Window => ("repl_max_inflight_bytes", "WB_REPL_MAX_INFLIGHT_BYTES", 33554432, Number(4096,u64::MAX)),
    Reconnect => ("repl_reconnect_ms", "WB_REPL_RECONNECT_MS", 1000, Number(1,60000)),
    Segment => ("repl_relay_segment_bytes", "WB_REPL_RELAY_SEGMENT_BYTES", 33554432, Number(4096,1<<40)),
    Secure => ("repl_require_secure_transport", "WB_REPL_REQUIRE_SECURE_TRANSPORT", 0, Switch),
    Plugin => ("default_auth_plugin", "WB_DEFAULT_AUTH_PLUGIN", 0, Choice(PLUGINS)),
    Origins => ("mcp_allowed_origins", "WB_MCP_ALLOWED_ORIGINS", 0, OriginList),
    Mode => ("repl_mode", "WB_REPL_MODE", 0, Choice(MODES)),
    Timeout => ("repl_semi_sync_timeout_ms", "WB_REPL_SEMI_SYNC_TIMEOUT_MS", 10000, Number(1,u64::MAX)),
    WaitCount => ("repl_semi_sync_wait_count", "WB_REPL_SEMI_SYNC_WAIT_COUNT", 1, Number(1,1024)),
    Disk => ("disk_write_min_free_bytes", "WB_DISK_WRITE_MIN_FREE_BYTES", 0, Auto(u64::MAX)),
    Retained => ("repl_max_retained_bytes","WB_REPL_MAX_RETAINED_BYTES",16 << 30,Number(0,u64::MAX)),
    SlotTimeout => ("repl_slot_timeout_ms","WB_REPL_SLOT_TIMEOUT_MS",300_000,Number(1,u64::MAX)),
    BinlogBytes => ("binlog_retention_bytes","WB_BINLOG_RETENTION_BYTES",0,ByteLimit),
    HardLimit => ("memory_limit_mb","WB_MEMORY_LIMIT",0,Auto((usize::MAX >> 20) as u64)),
    WalSize => ("wal_segment_bytes","WB_WAL_SEGMENT_BYTES",256 << 20,Number(128,i64::MAX as u64)),
    Reserve => ("disk_recovery_reserve_bytes","WB_DISK_RECOVERY_RESERVE_BYTES",crate::storage::disk_pressure::DEFAULT_RECOVERY_RESERVE_BYTES,Number(0,i64::MAX as u64)),
    Sequence => ("sequence_wal_batch", "WB_SEQUENCE_WAL_BATCH", 32, Number(1,i64::MAX as u64)),
}
use Key::*;

fn find(name: &str) -> Option<&'static Spec> {
    let name = if matches!(name, "wb_memory_limit" | "memory_limit") {
        "memory_limit_mb"
    } else {
        name
    };
    SPECS
        .iter()
        .find(|s| s.name == name || s.aliases.contains(&name))
}
pub(crate) fn grouped(name: &str, scope: SetScope) -> bool {
    scope.requested_scope() == Scope::Global && find(name).is_some()
}
pub(crate) fn is_setting(name: &str) -> bool {
    find(name).is_some()
}
pub(crate) fn is_auto(name: &str) -> bool {
    find(name).is_some_and(|s| matches!(s.kind, Auto(_) | DegreeValue | ByteLimit))
}
pub(crate) fn coerce_auto(name: &str, value: SysVarValue) -> Result<SysVarValue, QueryError> {
    let s = find(name).unwrap();
    if value
        .as_str()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("auto"))
    {
        return Ok(SysVarValue::String("AUTO".into()));
    }
    let max = match s.kind {
        Auto(n) => n,
        DegreeValue => 256,
        ByteLimit => u64::MAX,
        _ => unreachable!(),
    };
    let v = DataType::UInt {
        min: if s.key == BinlogBytes { 0 } else { 1 },
        max,
    }
    .coerce(name, value)?;
    if s.key == Degree {
        Ok(v)
    } else {
        Ok(SysVarValue::String(v.to_config_string()))
    }
}
fn invalid(message: &str) -> QueryError {
    crate::error::catalog::ER_WRONG_VALUE_FOR_VAR.error(message.to_owned())
}
impl Key {
    fn spec(self) -> &'static Spec {
        &SPECS[self as usize]
    }
    pub fn get(self, initial: u64) -> u64 {
        current().get(self, initial)
    }
    pub fn flag(self, initial: bool) -> bool {
        self.get(initial as u64) != 0
    }
    pub fn raw(self) -> Option<u64> {
        current().raw(self)
    }
    fn startup(self) -> u64 {
        let s = self.spec();
        let Ok(value) = crate::util::env::var(s.env) else {
            return s.default;
        };
        match s.kind {
            Switch => crate::util::env::parse_bool_with_short(&value).map_or(s.default, u64::from),
            Choice(_) if self == Mode => u64::from(
                crate::repl::config::ReplMode::parse(&value)
                    == Some(crate::repl::config::ReplMode::SemiSync),
            ),
            Choice(values) => values
                .iter()
                .position(|v| value.eq_ignore_ascii_case(v))
                .unwrap_or(0) as u64,
            OriginList => 0,
            _ if self == SlotTimeout => value.parse::<u64>().unwrap_or(s.default).max(1),
            _ if self == WalSize => value.parse::<u64>().unwrap_or(s.default).max(128),
            _ => value.parse::<u64>().unwrap_or(s.default),
        }
    }
    fn value(self, n: u64) -> SysVarValue {
        match self.spec().kind {
            Switch => SysVarValue::Bool(n != 0),
            Choice(list) => SysVarValue::String(list[n as usize].into()),
            Auto(_) => SysVarValue::String(if n == 0 { "AUTO".into() } else { n.to_string() }),
            ByteLimit => SysVarValue::String(n.to_string()),
            DegreeValue if n == 0 => SysVarValue::String("AUTO".into()),
            OriginList => SysVarValue::String("[]".into()),
            _ => SysVarValue::UInt(n),
        }
    }
}
#[derive(Clone, Debug)]
pub(crate) struct Policy {
    values: [Option<u64>; SPECS.len()],
    pub origins: Option<Arc<Vec<String>>>,
    pub version: u64,
    pub plan_version: u64,
    pub handshake_version: u64,
    binlog_unlimited: bool,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            values: [None; SPECS.len()],
            origins: None,
            version: 0,
            plan_version: 0,
            handshake_version: 0,
            binlog_unlimited: false,
        }
    }
}
static ACTIVE: LazyLock<ArcSwap<Policy>> =
    LazyLock::new(|| ArcSwap::from_pointee(Policy::default()));
// SHOW must see the same confirmation count and connection cap when
// they are assigned in a single statement. Do not block it on preparation.
pub(crate) static PUBLICATION: parking_lot::RwLock<()> = parking_lot::RwLock::new(());
static WRITER: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
pub(crate) fn current() -> arc_swap::Guard<Arc<Policy>> {
    ACTIVE.load()
}
pub(crate) fn derive_pool(db: &Database) -> Result<(), QueryError> {
    let _guard = WRITER.lock();
    db.set_buffer_percentage(current().configured(BufferPct), true)
}
pub(crate) fn snapshot() -> Arc<Policy> {
    ACTIVE.load_full()
}
impl Policy {
    pub fn raw(&self, key: Key) -> Option<u64> {
        self.values[key as usize]
    }
    pub fn get(&self, key: Key, initial: u64) -> u64 {
        self.raw(key).unwrap_or(initial)
    }
    pub fn configured(&self, key: Key) -> u64 {
        match self.raw(key) {
            Some(0) if key == Degree => 4,
            Some(n) => n,
            None => key.startup(),
        }
    }
    pub(crate) fn assign(&mut self, key: Key, value: &SysVarValue) -> Result<(), QueryError> {
        if key == BinlogBytes {
            self.binlog_unlimited = value.as_str() == Some("AUTO");
        }
        let n = match key.spec().kind {
            Switch => u64::from(value.as_bool().unwrap()),
            Choice(list) => list
                .iter()
                .position(|s| Some(*s) == value.as_str())
                .ok_or_else(|| invalid("invalid choice"))? as u64,
            OriginList => {
                self.origins = Some(Arc::new(crate::mcp::parse_allowed_origins(
                    value
                        .as_str()
                        .ok_or_else(|| invalid("expected an origin list"))?,
                )?));
                0
            }
            Auto(_) | DegreeValue | ByteLimit if value.as_str() == Some("AUTO") => 0,
            _ => value
                .as_u64()
                .ok_or_else(|| invalid("expected unsigned value"))?,
        };
        self.values[key as usize] = Some(n);
        Ok(())
    }
    pub fn replica(
        &self,
        initial: &crate::repl::config::ReplConfig,
    ) -> crate::repl::config::ReplConfig {
        use crate::repl::config::ReplMode;
        let mut c = initial.clone();
        c.mode = if self.get(Mode, (c.mode == ReplMode::SemiSync) as u64) != 0 {
            ReplMode::SemiSync
        } else {
            ReplMode::Async
        };
        c.semi_sync_wait_count = self.get(WaitCount, c.semi_sync_wait_count as u64) as u32;
        c.semi_sync_timeout =
            Duration::from_millis(self.get(Timeout, c.semi_sync_timeout.as_millis() as u64));
        // Startup caps the handoff early for bootstrap. Retain the requested
        // size when a later queue expansion removes that cap.
        if self.raw(QueueBytes).is_some() && c.chunk_bytes == c.apply_queue_bytes {
            c.chunk_bytes = crate::repl::config::ReplConfig::requested_chunk();
        }
        c.apply_queue_bytes = self.get(QueueBytes, c.apply_queue_bytes as u64) as usize;
        c.chunk_bytes = self
            .get(Chunk, c.chunk_bytes as u64)
            .min(c.apply_queue_bytes as u64) as usize;
        c.heartbeat = Duration::from_millis(self.get(Heartbeat, c.heartbeat.as_millis() as u64));
        c.max_inflight_bytes = self.get(Window, c.max_inflight_bytes);
        c.reconnect_backoff =
            Duration::from_millis(self.get(Reconnect, c.reconnect_backoff.as_millis() as u64));
        c
    }
}
/// A connecting receiver marks itself running before making this check.
/// Serialize with the writer's active-channel scan through publication.
pub(crate) fn secure_transport() -> Option<bool> {
    let _guard = WRITER.lock();
    Secure.raw().map(|v| v != 0)
}
pub(crate) fn wait(initial: Duration) -> Duration {
    LockWait.raw().map(Duration::from_millis).unwrap_or(initial)
}
pub(crate) fn plugin(default: &'static str) -> &'static str {
    Plugin.raw().map_or(default, |n| PLUGINS[n as usize])
}
const CONNECTIONS: &str = "wb_repl_max_connections";
fn validate_pair(policy: &Policy, cap: u64) -> Result<(), QueryError> {
    if policy.configured(Mode) != 0 && policy.configured(WaitCount) > cap {
        return Err(invalid(
            "native semi-sync wait count exceeds wb_repl_max_connections",
        ));
    }
    Ok(())
}
pub(crate) fn native_key(name: &str) -> bool {
    matches!(
        name,
        CONNECTIONS | "wb_repl_mode" | "wb_repl_semi_sync_wait_count"
    )
}
pub(crate) fn validate_saved(entries: &BTreeMap<String, PersistedEntry>) -> Result<(), QueryError> {
    let mut policy = Policy::default();
    let mut cap = crate::repl::config::ReplConfig::from_env().max_connections as u64;
    for name in [CONNECTIONS, Mode.spec().name, WaitCount.spec().name] {
        if let Some(e) = entries.get(name) {
            let var = super::super::registry().get(name).unwrap();
            let value = var
                .def
                .data_type
                .coerce(name, SysVarValue::String(e.value.clone()))?;
            if name == CONNECTIONS {
                cap = value.as_u64().unwrap()
            } else {
                policy.assign(find(name).unwrap().key, &value)?
            }
        }
    }
    validate_pair(&policy, cap)
}

pub(crate) fn publish(
    changes: &[(&str, &SysVarValue)],
    db: Option<&Database>,
    other: impl FnOnce(),
) -> Result<(), QueryError> {
    publish_prepared(changes, db, other, &mut || Ok(()))
}
pub(crate) fn publish_prepared(
    changes: &[(&str, &SysVarValue)],
    db: Option<&Database>,
    other: impl FnOnce(),
    save: &mut dyn FnMut() -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    if !changes
        .iter()
        .any(|(k, _)| *k == CONNECTIONS || is_setting(k))
    {
        other();
        return Ok(());
    }
    let _guard = WRITER.lock();
    let old = current();
    let mut p = (**old).clone();
    let mut cap = None;
    for &(name, v) in changes {
        if name == CONNECTIONS {
            cap = v.as_u64();
        } else if let Some(s) = find(name) {
            p.assign(s.key, v)?;
        }
    }
    let changed = |k: Key| p.raw(k) != old.raw(k);
    if cap.is_some() || changed(Mode) || changed(WaitCount) {
        validate_pair(
            &p,
            cap.unwrap_or_else(|| {
                super::admission::read().requested(super::admission::Limit::Replicas) as u64
            }),
        )?;
    }
    if changed(Secure) && p.raw(Secure) == Some(1) {
        crate::replication::validate_secure_channels()?;
    }
    let physical = changes.iter().any(|(k, _)| recovery::special(k));
    if physical {
        let db = db.ok_or_else(|| invalid("requires a database"))?;
        recovery::apply(db, changes, &p, save)?;
    }
    let negotiation = changed(QueueBytes) || changed(Chunk) || changed(Heartbeat);
    let planning = changed(Degree) || changed(Disable) || changed(Priority);
    let memory = changed(ExecutorPct) || changed(QueryPct) || changed(BufferPct);

    let pools = changed(BackupQueue) || changed(BackupWorkers) || changed(Event);
    let mut prepared = pools
        .then(|| crate::util::job_queue::prepare(&p))
        .transpose()
        .map_err(|e| invalid(&format!("worker resize failed: {e}")))?;
    if let Some(db) = db {
        let update = |k| p.raw(k).filter(|_| changed(k));
        db.adjust_resources(
            update(Io),
            update(BufferPct),
            if physical { None } else { update(Disk) },
        )?;
    }
    if let Some(pools) = &mut prepared {
        pools.activate();
    }
    p.version = old.version.wrapping_add(1);
    if negotiation {
        p.handshake_version = p.version;
    }
    if planning {
        p.plan_version = p.version;
    }

    {
        let _publication = PUBLICATION.write();
        other();
        ACTIVE.store(Arc::new(p));
    }
    drop(prepared);
    if memory {
        crate::engine::executor::mem_budget::refresh_percentages();
    }
    if planning {
        crate::engine::cbo::consts::invalidate_plans();
    }

    Ok(())
}
pub(super) fn register(reg: &mut Registry) {
    for s in SPECS {
        let key = s.key;
        let ty = match s.kind {
            Number(min, max) => DataType::UInt { min, max },
            Switch => DataType::Bool,
            Choice(values) => DataType::Enum { values },
            Auto(_) | ByteLimit => DataType::String { max_len: None },
            DegreeValue => DataType::UInt { min: 1, max: 256 },
            OriginList => DataType::StrictString {
                max_len: Some(65536),
                null_as_empty: false,
            },
        };
        let scope = if key == Degree {
            Scope::Both
        } else {
            Scope::Global
        };
        let def = SysVarDef::new(s.name, scope, ty)
            .with_aliases(if key == HardLimit {
                &["memory_limit", "wb_memory_limit", "memory_limit_mb"]
            } else {
                s.aliases
            })
            .with_scope_access(Access::ReadWrite, Access::SuperReadWrite);
        let mut var = SysVar::settable(
            def,
            move |ctx| {
                if key == Degree && ctx.scope == Scope::Session {
                    if let Some(session) = ctx.session {
                        return SysVarValue::UInt(session.sysvars.wb_parallel_degree);
                    }
                }
                let p = ctx.systems.cloned().unwrap_or_else(snapshot);
                if key == Origins {
                    return SysVarValue::String(
                        p.origins
                            .as_deref()
                            .map(|o| serde_json::to_string(o).unwrap())
                            .unwrap_or_else(|| {
                                crate::util::env::var(s.env).unwrap_or_else(|_| "[]".into())
                            }),
                    );
                }
                if key == BinlogBytes && p.binlog_limit().is_none() {
                    return SysVarValue::String("AUTO".into());
                }
                key.value(p.configured(key))
            },
            move |ctx, v| {
                if key == Degree && ctx.scope == Scope::Session {
                    ctx.session.sysvars.wb_parallel_degree =
                        v.as_u64().unwrap_or_else(|| current().configured(Degree));
                    return Ok(());
                }
                publish(&[(s.name, &v)], ctx.db, || {})
            },
        )
        .with_default(if key == BinlogBytes {
            SysVarValue::String("AUTO".into())
        } else if key == Degree {
            key.value(0)
        } else {
            key.value(s.default)
        });
        var = var.with_validation(move |ctx, v| {
            if matches!(key, Timeout | LockWait)
                && std::time::Instant::now()
                    .checked_add(Duration::from_millis(v.as_u64().unwrap()))
                    .is_none()
            {
                return Err(invalid("timeout is not representable"));
            }
            if key == Origins {
                crate::mcp::parse_allowed_origins(
                    v.as_str().ok_or_else(|| invalid("expected a JSON array"))?,
                )?;
            }
            if let Some(session) = ctx.session.filter(|s| !s.internal_system_session) {
                use crate::engine::auth::{Privilege, PrivilegeScope, RequiredPrivilege};
                let privi = match key {
                    Origins => Privilege::Dynamic("API_KEY_ADMIN".into()),
                    Plugin => Privilege::CreateUser,
                    BinlogBytes => Privilege::Dynamic("BINLOG_ADMIN".into()),
                    Reserve | WalSize => Privilege::Reload,
                    Secure | Mode | WaitCount | Timeout | Retained | SlotTimeout => {
                        Privilege::Dynamic("REPLICATION_SLAVE_ADMIN".into())
                    }
                    _ => return Ok(()),
                };
                let required = RequiredPrivilege {
                    privilege: privi,
                    scope: PrivilegeScope::Global,
                };
                if !ctx.db.is_some_and(|db| {
                    db.auth_catalog().account_has_privilege(
                        &session.authorization_context(),
                        &required,
                        false,
                    )
                }) {
                    return Err(crate::engine::auth::privilege_denied(
                        &required.privilege,
                        &required.scope,
                    ));
                }
            }
            Ok(())
        });
        reg.register(var);
    }
}

// Non-planner paths also size work from these two options. Preserve the
// original path-specific defaults in automatic mode.
pub(crate) fn parallel_var(name: &str) -> Result<String, std::env::VarError> {
    let plan = super::tuning::planning();
    if name == "WB_PARALLEL_DISABLE" {
        if let Some(v) = plan.disable {
            return Ok(if v { "1" } else { "0" }.into());
        }
    } else {
        if plan.disable == Some(true) {
            return Ok("1".into());
        }
        match plan.degree {
            Some(0) => return Err(std::env::VarError::NotPresent),
            Some(n) => return Ok(n.to_string()),
            None => {}
        }
    }
    crate::util::env::var(name)
}

// One lease per native sender/receiver attempt, including the handshake.
// Retired generations disappear after their last connection closes.
static LINKS: parking_lot::Mutex<BTreeMap<u64, usize>> = parking_lot::Mutex::new(BTreeMap::new());
pub(crate) struct Link(u64);
impl Drop for Link {
    fn drop(&mut self) {
        let mut links = LINKS.lock();
        if let Some(count) = links.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                links.remove(&self.0);
            }
        }
    }
}
pub(crate) fn negotiate(
    initial: &crate::repl::config::ReplConfig,
) -> (crate::repl::config::ReplConfig, Link) {
    let policy = current();
    let version = policy.handshake_version;
    *LINKS.lock().entry(version).or_default() += 1;
    (policy.replica(initial), Link(version))
}

pub(crate) fn metrics(db: &Database) -> Vec<(String, String)> {
    let p = current();
    let (exec, query) = crate::engine::executor::mem_budget::explicit_targets();
    let native = p.replica(&crate::repl::config::ReplConfig::from_env());
    let links = LINKS.lock();
    let pending: usize = links
        .iter()
        .filter(|(v, _)| **v != p.handshake_version)
        .map(|(_, n)| *n)
        .sum();
    vec![
        (
            "repl_handshake_target_version".into(),
            p.handshake_version.to_string(),
        ),
        (
            "repl_handshake_oldest_version".into(),
            links
                .keys()
                .next()
                .copied()
                .unwrap_or(p.handshake_version)
                .to_string(),
        ),
        ("repl_links_pending_reconnect".into(), pending.to_string()),
        ("systems_policy_version".into(), p.version.to_string()),
        (
            "disk_recovery_reserve_bytes".into(),
            db.recovery_reserve().to_string(),
        ),
        (
            "repl_retention_pending".into(),
            u8::from(crate::repl::retention_pending()).to_string(),
        ),
        (
            "binlog_retention_paused".into(),
            u8::from(crate::binlog::retention_paused()).to_string(),
        ),
        ("disk_write_floor_bytes".into(), db.disk_floor().to_string()),
        (
            "buffer_pool_pct_overridden".into(),
            u8::from(db.pages_explicit()).to_string(),
        ),
        (
            "executor_memory_pct_overridden".into(),
            u8::from(exec).to_string(),
        ),
        (
            "query_mem_quota_pct_overridden".into(),
            u8::from(query).to_string(),
        ),
        (
            "repl_next_chunk_bytes".into(),
            native.chunk_bytes.to_string(),
        ),
        (
            "repl_next_apply_queue_bytes".into(),
            native.apply_queue_bytes.to_string(),
        ),
        (
            "repl_next_max_inflight_bytes".into(),
            native
                .max_inflight_bytes
                .max(native.chunk_bytes as u64)
                .to_string(),
        ),
    ]
}
