//! Non-waiting service admission. Keep usage independent of the current
//! ceiling: downsizing never revokes permits or creates a second pool.
use crate::engine::sysvar::builtin::admission::{self, Limit, Policy};
use parking_lot::Mutex;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Weak,
    },
};

#[derive(Debug)]
pub struct Gate {
    kind: Limit,
    initial: usize,
    used: AtomicUsize,
    rejected: AtomicU64,
    per_key: usize,
    keys: Mutex<HashMap<String, usize>>,
    key_rejected: AtomicU64,
    progress: AtomicBool,
}

// Diagnostics must not retain a server after shutdown. No registry lookup
// is needed to acquire or return a permit.
static GATES: Mutex<Vec<Weak<Gate>>> = Mutex::new(Vec::new());

pub struct Permit(Arc<Gate>, bool);
impl Permit {
    pub(crate) fn progress(&self) -> bool {
        self.1
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
        if self.1 {
            self.0.progress.store(false, Ordering::Release);
        }
    }
}

pub struct SessionPermit {
    gate: Arc<Gate>,
    key: String,
}
impl Drop for SessionPermit {
    fn drop(&mut self) {
        let mut keys = self.gate.keys.lock();
        let used = keys.get_mut(&self.key).expect("live session quota");
        *used -= 1;
        if *used == 0 {
            keys.remove(&self.key);
        }
        self.gate.used.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SessionFull {
    Key,
    Global,
}

fn effective(kind: Limit, n: usize) -> usize {
    if kind == Limit::Connections {
        crate::mysql::connection_manager::configure_open_files_limit().effective_max_connections(n)
    } else {
        n
    }
}

fn key_limit(total: usize, configured: usize) -> usize {
    if configured == 0 {
        (total / 4).clamp(1, 64)
    } else {
        configured
    }
}

impl Gate {
    pub(crate) fn new(kind: Limit, initial: usize) -> Arc<Self> {
        Self::create(kind, initial, 0)
    }
    pub(crate) fn sessions(initial: usize, per_key: usize) -> Arc<Self> {
        Self::create(Limit::Sessions, initial, per_key)
    }
    fn create(kind: Limit, initial: usize, per_key: usize) -> Arc<Self> {
        let gate = Arc::new(Self {
            kind,
            initial,
            per_key,
            used: AtomicUsize::new(0),
            rejected: AtomicU64::new(0),
            keys: Mutex::new(HashMap::new()),
            key_rejected: AtomicU64::new(0),
            progress: AtomicBool::new(false),
        });
        let mut gates = GATES.lock();
        gates.retain(|g| g.strong_count() != 0);
        gates.push(Arc::downgrade(&gate));
        gate
    }
    pub(crate) fn limit(&self) -> usize {
        effective(self.kind, admission::read().get(self.kind, self.initial))
    }
    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::Acquire)
    }
    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        self.limit().saturating_sub(self.used())
    }

    pub(crate) fn try_acquire(self: &Arc<Self>) -> Result<Permit, ()> {
        self.acquire(false)
    }
    pub(crate) fn acquire(self: &Arc<Self>, progress: bool) -> Result<Permit, ()> {
        debug_assert_ne!(self.kind, Limit::Sessions);
        // Keep the read guard through reservation so a completed shrink
        // cannot be followed by a successful stale reservation.
        let policy = admission::read();
        let limit = effective(self.kind, policy.get(self.kind, self.initial));
        if self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                (used < limit).then_some(used + 1)
            })
            .is_ok()
        {
            return Ok(Permit(self.clone(), false));
        }
        // One bounded completion slot survives online downsizing. It is
        // never available to another statement or session initialization.
        if progress && !self.progress.swap(true, Ordering::AcqRel) {
            self.used.fetch_add(1, Ordering::AcqRel);
            return Ok(Permit(self.clone(), true));
        }
        self.rejected.fetch_add(1, Ordering::Relaxed);
        Err(())
    }

    pub(crate) fn try_session(self: &Arc<Self>, key: &str) -> Result<SessionPermit, SessionFull> {
        debug_assert_eq!(self.kind, Limit::Sessions);
        let policy = admission::read();
        let total = policy.get(Limit::Sessions, self.initial);
        let per_key = key_limit(total, policy.get(Limit::PerKey, self.per_key));
        let mut keys = self.keys.lock();
        if keys.get(key).copied().unwrap_or(0) >= per_key {
            self.key_rejected.fetch_add(1, Ordering::Relaxed);
            return Err(SessionFull::Key);
        }
        if self.used() >= total {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return Err(SessionFull::Global);
        }
        *keys.entry(key.to_owned()).or_default() += 1;
        self.used.fetch_add(1, Ordering::AcqRel);
        Ok(SessionPermit {
            gate: self.clone(),
            key: key.to_owned(),
        })
    }
}

fn record(
    rows: &mut Vec<(String, String)>,
    kind: Limit,
    requested: usize,
    limit: usize,
    used: usize,
    rejected: u64,
) {
    let name = kind.name();
    let value = if kind == Limit::PerKey && requested == 0 {
        "AUTO".into()
    } else {
        requested.to_string()
    };
    rows.push((format!("{name}_requested"), value));
    for (key, value) in [
        ("effective", limit as u64),
        ("used", used as u64),
        ("excess", used.saturating_sub(limit) as u64),
        ("rejected", rejected),
    ] {
        rows.push((format!("{name}_{key}"), value.to_string()));
    }
}

// The server has one listener group per kind. For embedded harnesses report
// the latest live group, without pooling permits between independent servers.
pub(crate) fn metrics() -> Vec<(String, String)> {
    let mut rows = Vec::with_capacity(36);
    use Limit::*;
    let gates: Vec<_> = GATES
        .lock()
        .iter()
        .rev()
        .filter_map(Weak::upgrade)
        .collect();
    let policy: Policy = *admission::read();
    rows.push((
        "admission_policy_version".into(),
        policy.version.to_string(),
    ));
    for kind in [Connections, Sessions, Execution, Mcp, Replicas, Backups] {
        let gate = gates.iter().find(|g| g.kind == kind);
        let requested =
            gate.map_or_else(|| policy.requested(kind), |g| policy.get(kind, g.initial));
        let limit = effective(kind, requested);
        let keys = gate.filter(|_| kind == Sessions).map(|g| g.keys.lock());
        record(
            &mut rows,
            kind,
            requested,
            limit,
            gate.map_or(0, |g| g.used()),
            gate.map_or(0, |g| g.rejected.load(Ordering::Relaxed)),
        );
        if kind == Sessions {
            let per_key = gate.map_or_else(
                || policy.requested(PerKey),
                |g| policy.get(PerKey, g.per_key),
            );
            let peak = keys
                .as_ref()
                .and_then(|m| m.values().max().copied())
                .unwrap_or(0);
            record(
                &mut rows,
                PerKey,
                per_key,
                key_limit(limit, per_key),
                peak,
                gate.map_or(0, |g| g.key_rejected.load(Ordering::Relaxed)),
            );
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::sysvar::{write_var, SetScope, SysVarValue};

    fn set(limit: Limit, n: usize) {
        write_var(
            limit.name(),
            SetScope::Global,
            &mut crate::engine::SessionContext::system_default(),
            None,
            SysVarValue::UInt(n as u64),
        )
        .unwrap();
    }

    #[test]
    fn dynamic_admission_shrink_retains_permits_and_bounds_concurrent_growth() {
        let gate = Gate::new(Limit::Execution, 4);
        let mut active: Vec<_> = (0..4).map(|_| gate.try_acquire().unwrap()).collect();
        set(Limit::Execution, 2);
        assert_eq!(gate.used(), 4);
        assert_eq!(gate.available_permits(), 0);
        assert!(gate.try_acquire().is_err());
        active.truncate(2);
        assert!(gate.try_acquire().is_err());
        active.pop();
        active.push(gate.try_acquire().unwrap());
        set(Limit::Execution, 5);
        let ready = std::sync::Barrier::new(12);
        let extra: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..12)
                .map(|_| {
                    let g = gate.clone();
                    let ready = &ready;
                    scope.spawn(move || {
                        ready.wait();
                        g.try_acquire()
                    })
                })
                .collect();
            threads
                .into_iter()
                .filter_map(|t| t.join().unwrap().ok())
                .collect()
        });
        assert_eq!(extra.len(), 3);
        assert_eq!(gate.used(), 5);
        assert_eq!(gate.rejected.load(Ordering::Relaxed), 11);
        drop((extra, active));
        assert_eq!(gate.used(), 0);
        set(Limit::Execution, 64);
    }

    #[test]
    fn transaction_completion_has_one_slot_during_online_shrink() {
        let gate = Gate::new(Limit::Execution, 3);
        let active: Vec<_> = (0..3).map(|_| gate.try_acquire().unwrap()).collect();
        set(Limit::Execution, 1);
        let end = gate.acquire(true).unwrap();
        assert!(end.progress());
        assert_eq!(gate.used(), 4);
        assert!(gate.acquire(true).is_err());
        assert!(gate.try_acquire().is_err());
        drop(end);
        let retry = gate.acquire(true).unwrap();
        drop(active);
        assert_eq!(gate.used(), 1);
        drop(retry);
        assert!(!gate.try_acquire().unwrap().progress());
        set(Limit::Execution, 64);
    }

    #[test]
    fn dynamic_session_quota_is_atomic_and_releases_only_on_last_owner() {
        let pool = Gate::sessions(12, 0);
        let a = pool.try_session("a").unwrap();
        let b = pool.try_session("a").unwrap();
        let c = pool.try_session("b").unwrap();
        set(Limit::Sessions, 2);
        assert_eq!(pool.try_session("a").err(), Some(SessionFull::Key));
        assert_eq!(pool.try_session("c").err(), Some(SessionFull::Global));
        assert_eq!(pool.keys.lock().len(), 2);
        drop(b);
        assert_eq!(pool.try_session("c").err(), Some(SessionFull::Global));
        drop(c);
        assert!(pool.try_session("c").is_ok());
        assert_eq!(pool.try_session("a").err(), Some(SessionFull::Key));
        set(Limit::PerKey, 2);
        let retained = Arc::new(pool.try_session("a").unwrap());
        let background = retained.clone();
        drop(retained);
        assert_eq!(pool.used(), 2);
        drop((a, background));
        assert!(pool.keys.lock().is_empty());
        assert_eq!(pool.used(), 0);
        set(Limit::Sessions, 256);
        write_var(
            Limit::PerKey.name(),
            SetScope::Global,
            &mut crate::engine::SessionContext::system_default(),
            None,
            SysVarValue::String("AUTO".into()),
        )
        .unwrap();
        assert_eq!(key_limit(1024, 0), 64);
    }
}
