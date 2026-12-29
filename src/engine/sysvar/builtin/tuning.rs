//! Runtime overrides. Callers supply the startup value so embedded services
//! and test engines keep their own configuration until the first SET.
use super::super::{DataType, Registry, Scope, SysVar, SysVarDef, SysVarValue};
use crate::types::QueryError;
use parking_lot::RwLock;
use std::cell::Cell;

#[derive(Clone, Copy)]
enum Kind {
    Number(u64, u64),
    Mode,
    Auto,
    Switch,
}
use Kind::*;
const MODES: &[&str] = &["off", "on", "auto"];

struct Spec {
    key: Key,
    name: &'static str,
    aliases: &'static [&'static str],
    env: &'static str,
    default: u64,
    kind: Kind,
}
macro_rules! settings {
    ($($id:ident => ($short:literal,$env:literal,$default:expr,$kind:expr),)*) => {
        #[derive(Clone,Copy,Debug,PartialEq,Eq)]
        pub(crate) enum Key { $($id,)* }
        static SPECS:&[Spec]=&[$(Spec{key:Key::$id,name:concat!("wb_",$short),aliases:&[$short],env:$env,default:$default,kind:$kind},)*];
    }
}
settings! {
    IdleSession => ("rest_session_idle_timeout_ms", "WB_REST_SESSION_IDLE_TIMEOUT_MS", 300000, Number(1, 1073741824)),
    IdleTxn => ("rest_transaction_idle_timeout_ms", "WB_REST_TRANSACTION_IDLE_TIMEOUT_MS", 60000, Number(1, 1073741824)),
    RestMemory => ("rest_memory_limit_mb", "WB_REST_MEMORY_LIMIT_MB", 128, Number(1, 1073741824)),
    HttpMemory => ("http_memory_limit_mb", "WB_HTTP_MEMORY_LIMIT_MB", 128, Number(1, 65536)),
    AiMemory => ("ai_memory_limit_mb", "WB_AI_MEMORY_LIMIT_MB", 128, Number(1, 65536)),
    Request => ("rest_max_request_bytes", "WB_REST_MAX_REQUEST_BYTES", 8388608, Number(1, 1073741824)),
    Header => ("rest_max_header_bytes", "WB_REST_MAX_HEADER_BYTES", 16384, Number(1, 1073741824)),
    HttpInflight => ("http_max_inflight", "WB_HTTP_MAX_INFLIGHT", 32, Number(1, 256)),
    HttpQueue => ("http_max_queue", "WB_HTTP_MAX_QUEUE", 128, Number(1, 4096)),
    AiInflight => ("ai_max_inflight", "WB_AI_MAX_INFLIGHT", 32, Number(1, 256)),
    AiQueue => ("ai_max_queue", "WB_AI_MAX_QUEUE", 128, Number(1, 4096)),
    Files => ("backup_open_files", "WB_BACKUP_OPEN_FILES", 64, Number(16, 4096)),
    Copies => ("backup_copy_threads", "WB_BACKUP_COPY_THREADS", 0, Auto),
    Chunks => ("backup_chunk_memory_bytes", "WB_BACKUP_CHUNK_MEMORY_BYTES", 134217728, Number(8 << 20, 1 << 30)),
    Spool => ("backup_spool_limit_bytes", "WB_BACKUP_SPOOL_LIMIT_BYTES", 17179869184, Number(4 << 20, u64::MAX)),
    Bandwidth => ("backup_bandwidth_bytes_per_sec", "WB_BACKUP_BANDWIDTH_BYTES_PER_SEC", 0, Number(0,u64::MAX)),
    Feedback => ("backup_foreground_commit_target_us", "WB_BACKUP_FOREGROUND_COMMIT_TARGET_US", 0, Number(0, 60_000_000)),
    BatchCount => ("repl_apply_batch_txns", "WB_REPL_APPLY_BATCH_TXNS", 16, Number(1, 1_000_000)),
    BatchBytes => ("repl_apply_batch_bytes", "WB_REPL_APPLY_BATCH_BYTES", 4194304, Number(1, 1_099_511_627_776)),
    ProgressCount => ("repl_progress_sync_txns", "WB_REPL_PROGRESS_SYNC_TXNS", 64, Number(1, 1_000_000)),
    ProgressMs => ("repl_progress_sync_interval_ms", "WB_REPL_PROGRESS_SYNC_INTERVAL_MS", 100, Number(1, 60_000)),
    RelayCount => ("repl_relay_sync_txns", "WB_REPL_RELAY_SYNC_TXNS", 32, Number(1, 1_000_000)),
    RelayMs => ("repl_relay_sync_interval_ms", "WB_REPL_RELAY_SYNC_INTERVAL_MS", 100, Number(1, 60_000)),
    Rows => ("parallel_threshold_rows", "WB_PARALLEL_THRESHOLD_ROWS", 100000, Number(0,u64::MAX)),
    Pages => ("parallel_min_pages", "WB_PARALLEL_MIN_PAGES", 64, Number(0,u64::MAX)),
    Join => ("hash_join_parallelism", "WB_HASH_JOIN_PARALLELISM", 0, Auto),
    Vector => ("vectorized", "WB_VECTORIZED", 2, Mode),
    Cache => ("plan_cache", "WB_PLAN_CACHE", 1, Switch),
}

impl Key {
    fn spec(self) -> &'static Spec {
        &SPECS[self as usize]
    }
    fn startup(self) -> u64 {
        let spec = self.spec();
        let Ok(raw) = crate::util::env::var(spec.env) else {
            return spec.default;
        };
        match spec.kind {
            Switch => u64::from(crate::util::env::parse_bool(&raw).unwrap_or(true)),
            Mode => match raw.to_ascii_lowercase().as_str() {
                "off" | "false" | "0" => 0,
                "on" | "true" | "1" => 1,
                _ => 2,
            },
            _ => raw.parse().unwrap_or(spec.default),
        }
    }
    fn value(self, n: u64) -> SysVarValue {
        match self.spec().kind {
            Switch => SysVarValue::Bool(n != 0),
            Mode => SysVarValue::String(MODES[n as usize].into()),
            Auto => SysVarValue::String(if n == 0 { "AUTO".into() } else { n.to_string() }),
            Number(..) => SysVarValue::UInt(n),
        }
    }
    fn decode(self, v: &SysVarValue) -> u64 {
        match self.spec().kind {
            Switch => u64::from(v.as_bool().expect("validated switch")),
            Mode => MODES
                .iter()
                .position(|s| Some(*s) == v.as_str())
                .expect("validated mode") as u64,
            Auto if v.as_str() == Some("AUTO") => 0,
            _ => v.as_u64().expect("validated unsigned setting"),
        }
    }
    pub(crate) fn get(self, initial: u64) -> u64 {
        read().get(self, initial)
    }
    pub(crate) fn bytes(self, initial: usize) -> usize {
        read().bytes(self, initial)
    }
}
fn find(name: &str) -> Option<&'static Spec> {
    SPECS
        .iter()
        .find(|s| s.name == name || s.aliases.contains(&name))
}
pub(crate) fn is_setting(name: &str) -> bool {
    find(name).is_some()
}
pub(crate) fn is_auto(name: &str) -> bool {
    matches!(name, "wb_hash_join_parallelism" | "wb_backup_copy_threads")
}
pub(crate) fn coerce_auto(name: &str, raw: SysVarValue) -> Result<SysVarValue, QueryError> {
    if raw
        .as_str()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("AUTO"))
    {
        return Ok(SysVarValue::String("AUTO".into()));
    }
    let value = DataType::UInt { min: 1, max: 64 }.coerce(name, raw)?;
    Ok(SysVarValue::String(value.as_u64().unwrap().to_string()))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    overrides: [Option<u64>; SPECS.len()],
    pub version: u64,
    pub plan_version: u64,
    pub ai_version: u64,
    pub batch_version: u64,
    pub relay_version: u64,
    pub progress_version: u64,
}
static POLICY: RwLock<Policy> = RwLock::new(Policy {
    overrides: [None; SPECS.len()],
    version: 0,
    plan_version: 0,
    ai_version: 0,
    batch_version: 0,
    relay_version: 0,
    progress_version: 0,
});
pub(crate) fn read() -> parking_lot::RwLockReadGuard<'static, Policy> {
    POLICY.read()
}
impl Policy {
    pub fn get(&self, key: Key, initial: u64) -> u64 {
        self.overrides[key as usize].unwrap_or(initial)
    }
    pub fn bytes(&self, key: Key, initial: usize) -> usize {
        self.overrides[key as usize].map_or(initial, |mb| (mb as usize).saturating_mul(1 << 20))
    }
    pub fn configured(&self, key: Key) -> u64 {
        self.overrides[key as usize].unwrap_or_else(|| key.startup())
    }
}

pub(crate) fn apply(changes: &[(&str, &SysVarValue)], db: Option<&crate::storage::Database>) {
    use Key::*;
    let mut updates = [None; SPECS.len()];
    for &(name, v) in changes {
        let key = find(name).expect("validated setting").key;
        updates[key as usize] = Some((key.decode(v), key.startup()));
    }
    let mut p = POLICY.write();
    let version = p.version.wrapping_add(1);
    for (s, update) in SPECS.iter().zip(updates) {
        let Some((n, initial)) = update else { continue };
        let previous = p.get(s.key, initial);
        p.overrides[s.key as usize] = Some(n);
        if n == previous {
            continue;
        }
        p.version = version;
        match s.key {
            Feedback => {
                if let Some(db) = db {
                    db.capture.commit_pressure.set_target(n);
                }
            }
            Rows | Pages | Join | Vector | Cache => p.plan_version = version,
            AiInflight | AiQueue => p.ai_version = version,
            BatchBytes | BatchCount => p.batch_version = version,
            RelayCount | RelayMs => p.relay_version = version,
            ProgressCount | ProgressMs => p.progress_version = version,
            _ => {}
        }
    }
    if p.plan_version == version {
        crate::engine::cbo::consts::invalidate_plans();
    }
    let notify_ai = p.ai_version == version;
    let notify_http = updates[HttpInflight as usize].is_some();
    let notify_sync = p.relay_version == version || p.progress_version == version;
    drop(p);
    if notify_sync {
        crate::replication::timing::notify_change();
    }
    if notify_http {
        crate::engine::http::notify_change();
    }
    if updates[Files as usize].is_some() || updates[Copies as usize].is_some() {
        crate::backup::resources::wake_copy_waiters();
    }
    if notify_ai {
        crate::engine::ai::admission::notify_change();
    }
}

// The generation and the five plan-affecting overrides travel together.
// An old lookup or publication cannot be mistaken for a new plan.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Planning {
    pub version: u64,
    pub degree: Option<u64>,
    pub disable: Option<bool>,
    pub rows: Option<u64>,
    pub pages: Option<u64>,
    pub join: Option<u64>,
    pub vector: Option<u64>,
    pub cache: Option<bool>,
}
thread_local! {static PLANNING:Cell<Option<Planning>>=const{Cell::new(None)};}
pub(crate) fn planning() -> Planning {
    PLANNING.with(|cell| cell.get()).unwrap_or_else(|| {
        let p = read();
        let get = |key: Key| p.overrides[key as usize];
        let systems = super::systems::current();
        Planning {
            degree: systems.raw(super::systems::Key::Degree),
            disable: systems.raw(super::systems::Key::Disable).map(|n| n != 0),
            version: p.plan_version.wrapping_add(systems.plan_version),
            rows: get(Key::Rows),
            pages: get(Key::Pages),
            join: get(Key::Join),
            vector: get(Key::Vector),
            cache: get(Key::Cache).map(|n| n != 0),
        }
    })
}
pub(crate) struct ScopeGuard(Option<Planning>, std::marker::PhantomData<std::rc::Rc<()>>);
impl Drop for ScopeGuard {
    fn drop(&mut self) {
        PLANNING.with(|cell| cell.set(self.0));
    }
}
impl Planning {
    pub fn enter(self) -> ScopeGuard {
        ScopeGuard(
            PLANNING.with(|cell| cell.replace(Some(self))),
            std::marker::PhantomData,
        )
    }
    pub fn parallelism(self, initial: u32) -> u32 {
        if self.disable == Some(true) {
            return 1;
        }
        match self.join {
            None => initial,
            Some(0) => crate::planner::default_parallel_degree().min(8),
            Some(n) => n as u32,
        }
    }
}
pub(crate) fn pin() -> ScopeGuard {
    planning().enter()
}

pub(super) fn register(reg: &mut Registry) {
    for spec in SPECS {
        let key = spec.key;
        let ty = match spec.kind {
            Number(min, max) => DataType::UInt { min, max },
            Mode => DataType::Enum { values: MODES },
            Auto => DataType::String { max_len: None },
            Switch => DataType::Bool,
        };
        let mut var = SysVar::settable(
            SysVarDef::new(spec.name, Scope::Global, ty).with_aliases(spec.aliases),
            move |ctx| {
                key.value(
                    ctx.tuning
                        .map_or_else(|| read().configured(key), |p| p.configured(key)),
                )
            },
            move |ctx, v| {
                apply(&[(spec.name, &v)], ctx.db);
                Ok(())
            },
        )
        .with_default(key.value(spec.default));
        if matches!(key, Key::RestMemory | Key::AiMemory | Key::HttpMemory) {
            var = var.with_validation(move |_, v| {
                if v.as_u64().unwrap() > (usize::MAX >> 20) as u64 {
                    return Err(super::super::wrong_value_for_var(
                        spec.name,
                        &v.to_display_string(),
                    ));
                }
                Ok(())
            });
        }
        reg.register(var);
    }
}

// Preserve outstanding leases across resizing. Only producers take this
// short lock. Returns use Tokio's normal owned-permit drop path.
pub(crate) fn coordinator(
    key: Key,
    initial: usize,
    pool: usize,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    use std::sync::{Arc, OnceLock};
    type Slots = OnceLock<parking_lot::Mutex<Arc<tokio::sync::Semaphore>>>;
    static HTTP: Slots = OnceLock::new();
    static AI: Slots = OnceLock::new();
    let slots = match key {
        Key::AiQueue => &AI,
        Key::HttpQueue => &HTTP,
        _ => unreachable!(),
    };
    let max = 4096 + pool;
    let policy = read();
    let limit = policy.get(key, initial as u64) as usize + pool;
    let gate = slots
        .get_or_init(|| parking_lot::Mutex::new(Arc::new(tokio::sync::Semaphore::new(max))))
        .lock();
    if max - gate.available_permits() >= limit {
        return None;
    }
    Arc::clone(&gate).try_acquire_owned().ok()
}

#[cfg(test)]
pub(crate) fn set_test(key: Key, n: u64) {
    use crate::engine::sysvar::{write_var, SetScope};
    write_var(
        key.spec().name,
        SetScope::Global,
        &mut crate::engine::SessionContext::system_default(),
        None,
        key.value(n),
    )
    .unwrap();
}
#[cfg(test)]
mod tests {
    use super::*;
    use Key::*;
    #[test]
    fn phase4_planning_generation_is_pinned_and_only_changes_for_plan_inputs() {
        set_test(Cache, 1);
        let version = planning().version;
        {
            let _scope = pin();
            set_test(Cache, 0);
            set_test(Join, 7);
            set_test(Rows, 0);
            assert_eq!(planning().version, version);
            assert_eq!(planning().cache, Some(true));
            let old = planning();
            std::thread::spawn(move || {
                let _worker = old.enter();
                assert_eq!(planning().version, version);
            })
            .join()
            .unwrap();
        }
        let next = planning();
        assert!(next.version > version);
        assert_eq!(next.rows, Some(0));
        assert_eq!(next.parallelism(2), 7);
        assert_eq!(next.cache, Some(false));
        set_test(Join, 7);
        set_test(HttpQueue, 1);
        assert_eq!(planning().version, next.version);
        assert_eq!(crate::engine::cbo::cbo_epoch() % 2, 0);
    }
    #[test]
    fn phase4_coordinator_limits_keep_live_leases() {
        for (key, workers) in [(HttpQueue, 32), (AiQueue, 8)] {
            set_test(key, 2);
            let mut permits: Vec<_> = (0..workers + 2)
                .map(|_| coordinator(key, 128, workers).unwrap())
                .collect();
            set_test(key, 1);
            assert!(coordinator(key, 128, workers).is_none());
            permits.pop();
            assert!(coordinator(key, 128, workers).is_none());
            set_test(key, 2);
            assert!(coordinator(key, 128, workers).is_some());
        }
    }
}

pub(crate) fn live_plan_version() -> u64 {
    read()
        .plan_version
        .wrapping_add(super::systems::current().plan_version)
}
