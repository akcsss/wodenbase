//! Batch limits are pinned while a wave owns transactions. A sync threshold
//! change seals the preceding group at its last complete transaction. The
//! receiver may be blocked in a binlog read longer than the new deadline.
use super::*;
use crate::engine::sysvar::builtin::tuning::{self, Key};
use std::sync::Weak;

#[derive(Clone, Copy, Default, Debug)]
pub(super) struct BatchLimits {
    pub count: u64,
    pub bytes: u64,
    pub width: usize,
    version: u64,
}
impl BatchLimits {
    pub fn capture(runtime: &ChannelRuntime, available: usize) -> Self {
        let policy = tuning::read();
        let count = policy.get(Key::BatchCount, runtime.flush_policy.apply_batch_txns);
        let limits = Self {
            count,
            bytes: policy.get(Key::BatchBytes, runtime.flush_policy.apply_batch_bytes),
            width: available.min(count as usize).max(1),
            version: policy.batch_version,
        };
        drop(policy);
        runtime.timing.batch.lock().active = Some(limits);
        limits
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Threshold {
    pub count: u64,
    pub interval: Duration,
    pub version: u64,
}
impl ReplicationFlushPolicy {
    pub(super) fn relay(&self) -> Threshold {
        let p = tuning::read();
        Threshold {
            count: p.get(Key::RelayCount, self.relay_sync_txns),
            interval: Duration::from_millis(
                p.get(Key::RelayMs, self.relay_sync_interval.as_millis() as u64),
            ),
            version: p.relay_version,
        }
    }
    pub(super) fn progress(&self) -> Threshold {
        let p = tuning::read();
        Threshold {
            count: p.get(Key::ProgressCount, self.progress_sync_txns),
            interval: Duration::from_millis(p.get(
                Key::ProgressMs,
                self.progress_sync_interval.as_millis() as u64,
            )),
            version: p.progress_version,
        }
    }
}

impl RelaySyncState {
    pub(super) fn remaining(&self, target: Threshold) -> Option<Duration> {
        if self.pending_boundaries == 0 {
            return None;
        }
        let active = self.policy.unwrap_or(target);
        Some(
            if target.version != active.version || self.pending_boundaries >= active.count {
                Duration::ZERO
            } else {
                active.interval.saturating_sub(self.last_sync.elapsed())
            },
        )
    }
}
impl ProgressPersistState {
    pub(super) fn remaining(&self, target: Threshold) -> Option<Duration> {
        if self.pending_updates == 0 {
            return None;
        }
        let active = self.policy.unwrap_or(target);
        Some(
            if target.version != active.version || self.pending_updates >= active.count {
                Duration::ZERO
            } else {
                active.interval.saturating_sub(self.last_sync.elapsed())
            },
        )
    }
}

// One parked deadline worker shared by a channel's IO and SQL threads. No
// strong cycle through ChannelRuntime. STOP joins it via the last owner.
// Keep the wake handle separate: a notification must never join the worker
// while holding a relay writer or progress mutex.
#[derive(Default)]
struct BatchStats {
    active: Option<BatchLimits>,
    completed: Option<(BatchLimits, u64, u64, &'static str)>,
}

#[derive(Default)]
pub(super) struct Timing {
    batch: parking_lot::Mutex<BatchStats>,
    owner: parking_lot::Mutex<Weak<Driver>>,
    wake: parking_lot::Mutex<Weak<thread::Thread>>,
    pub(super) failed: AtomicBool,
}
static WAKE: parking_lot::Mutex<Vec<Weak<thread::Thread>>> = parking_lot::Mutex::new(Vec::new());
pub(crate) fn notify_change() {
    WAKE.lock().retain(|w| {
        if let Some(t) = w.upgrade() {
            t.unpark();
            true
        } else {
            false
        }
    });
}
pub(super) struct Driver {
    stop: Arc<AtomicBool>,
    wake: Arc<thread::Thread>,
    handle: Option<JoinHandle<()>>,
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.unpark();
        if let Some(task) = self.handle.take() {
            let _ = task.join();
        }
    }
}
impl Timing {
    pub(super) fn completed(&self, count: u64, bytes: u64, publication: bool) {
        let mut stats = self.batch.lock();
        if let Some(limits) = stats.active.take() {
            let reason = if publication {
                "binlog"
            } else if bytes >= limits.bytes {
                "bytes"
            } else if count >= limits.count {
                "count"
            } else if limits.width > 1 && count >= limits.width as u64 {
                "width"
            } else {
                "boundary"
            };
            stats.completed = Some((limits, count, bytes, reason));
        }
    }
    pub(super) fn notify(&self) {
        if let Some(t) = self.wake.lock().upgrade() {
            t.unpark()
        }
    }
    pub(super) fn start(&self, runner: &ChannelRunner) -> Result<Arc<Driver>, QueryError> {
        let mut owner = self.owner.lock();
        if let Some(driver) = owner.upgrade() {
            return Ok(driver);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let mut runner = runner.clone();
        runner.process_handle = None;
        let handle = thread::Builder::new()
            .name("relay-deadlines".into())
            .spawn(move || {
                while !stopped.load(Ordering::Acquire) {
                    match runner.sync_deadline() {
                        Ok(None) => thread::park(),
                        Ok(Some(delay)) => thread::park_timeout(delay),
                        Err(e) => {
                            runner.runtime.timing.failed.store(true, Ordering::Release);
                            runner.set_io_error(&e);
                            thread::park_timeout(Duration::from_millis(100));
                        }
                    }
                }
            })
            .map_err(|e| io_error("start relay deadline worker", e))?;
        let wake = Arc::new(handle.thread().clone());
        *self.wake.lock() = Arc::downgrade(&wake);
        let mut timers = WAKE.lock();
        timers.retain(|t| t.strong_count() != 0);
        timers.push(Arc::downgrade(&wake));
        let driver = Arc::new(Driver {
            stop,
            wake,
            handle: Some(handle),
        });
        *owner = Arc::downgrade(&driver);
        driver.wake.unpark();
        Ok(driver)
    }
}
impl ChannelRunner {
    fn sync_deadline(&self) -> Result<Option<Duration>, QueryError> {
        let rt = &self.runtime;
        let relay = || -> Result<_, QueryError> {
            Ok(rt
                .relay_sync
                .lock()
                .map_err(|_| relay_lock_error())?
                .remaining(rt.flush_policy.relay()))
        };
        if relay()? == Some(Duration::ZERO) && self.sync_pending_relay(false)? {
            rt.timing.failed.store(false, Ordering::Release);
            self.persist_runtime_maybe(true);
        }
        self.persist_runtime_maybe(false);
        let next = relay()?;
        let progress = rt.progress_persist.lock().map_err(|_| relay_lock_error())?;
        let metadata = if progress.failed {
            Some(Duration::from_millis(100))
        } else {
            progress.remaining(rt.flush_policy.progress())
        };
        Ok(next.into_iter().chain(metadata).min())
    }
}

pub(crate) fn metrics() -> Vec<(String, String)> {
    let policy = *tuning::read();
    let mut rows = vec![
        ("tuning_version".into(), policy.version.to_string()),
        (
            "planning_policy_version".into(),
            policy.plan_version.to_string(),
        ),
        (
            "repl_batch_target_version".into(),
            policy.batch_version.to_string(),
        ),
        (
            "repl_progress_target_version".into(),
            policy.progress_version.to_string(),
        ),
        (
            "repl_relay_target_version".into(),
            policy.relay_version.to_string(),
        ),
    ];
    let Some(manager) = global_manager() else {
        return rows;
    };
    let channels: Vec<_> = match manager.channels.lock() {
        Ok(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        Err(_) => return rows,
    };
    for (channel, rt) in channels {
        let prefix = format!("repl_channel[{}]", channel);
        let completed = rt.timing.batch.lock().completed;
        if let Some((_, _, _, reason)) = completed {
            rows.push((format!("{prefix}_last_batch_flush"), reason.into()));
        }
        let mut add = |key: &str, v: u64| rows.push((format!("{prefix}_{key}"), v.to_string()));
        if let Some((batch, count, bytes, _)) = completed {
            add("last_batch_transactions", count);
            add("last_batch_bytes", bytes);
            add("last_batch_version", batch.version);
            add("last_batch_width_limit", batch.width as u64);
            add("last_batch_txns_limit", batch.count);
            add("last_batch_bytes_limit", batch.bytes);
        }
        add("apply_workers_target", rt.workers() as u64);
        add("segment_bytes_target", rt.segment_bytes());
        if let Ok(s) = rt.relay_sync.lock() {
            let active = s.policy.unwrap_or_else(|| rt.flush_policy.relay());
            add("relay_version", active.version);
            add("relay_pending", s.pending_boundaries);
            add("relay_interval_ms", active.interval.as_millis() as u64);
            add("relay_txns", active.count);
            add(
                "relay_sync_failed",
                rt.timing.failed.load(Ordering::Acquire) as u64,
            );
        }
        if let Ok(s) = rt.progress_persist.lock() {
            let active = s.policy.unwrap_or_else(|| rt.flush_policy.progress());
            add("progress_version", active.version);
            add("progress_pending", s.pending_updates);
            add("progress_interval_ms", active.interval.as_millis() as u64);
            add("progress_txns", active.count);
            add("progress_sync_failed", s.failed as u64);
        };
    }
    rows
}
