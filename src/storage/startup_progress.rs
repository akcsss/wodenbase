//! A single per-open reporter keeps logging even if a recovery worker spends
//! an entire interval waiting for I/O. Never take database locks from it.
use crate::util::{logging::log_message, thread_spawn as thread};
use parking_lot::Mutex;
use std::{
    fmt::Write,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(10);

struct Phase {
    name: &'static str,
    unit: &'static str,
    total: Option<usize>,
    detail: &'static str,
    since: Instant,
}

struct State {
    started: Instant,
    phase: Mutex<Phase>,
    done: AtomicUsize,
    detail: AtomicU64,
}

impl State {
    fn snapshot(&self) -> String {
        let phase = self.phase.lock();
        let mut line = format!(
            "wodenbase startup progress: phase={} elapsed_s={} phase_s={}",
            phase.name,
            self.started.elapsed().as_secs(),
            phase.since.elapsed().as_secs()
        );
        if !phase.unit.is_empty() {
            let done = self.done.load(Relaxed);
            let _ = write!(line, " {}={done}", phase.unit);
            if let Some(total) = phase.total {
                let _ = write!(line, "/{total}");
                if total != 0 {
                    let _ = write!(line, " ({}%)", (done as u128 * 100) / total as u128);
                }
            }
        }
        if !phase.detail.is_empty() {
            let _ = write!(line, " {}={}", phase.detail, self.detail.load(Relaxed));
        }
        line
    }
}

pub(crate) struct StartupProgress {
    state: Arc<State>,
    reporter: Option<(mpsc::Sender<()>, thread::JoinHandle<()>)>,
}

impl StartupProgress {
    pub(crate) fn new(enabled: bool) -> Self {
        let started = Instant::now();
        let state = Arc::new(State {
            started,
            phase: Mutex::new(Phase {
                name: "storage_open",
                unit: "",
                total: None,
                detail: "",
                since: started,
            }),
            done: AtomicUsize::new(0),
            detail: AtomicU64::new(0),
        });
        let mut progress = Self {
            state,
            reporter: None,
        };
        if enabled {
            progress.start(INTERVAL, |line| log_message(line));
        }
        progress
    }

    fn start(&mut self, interval: Duration, report: impl Fn(String) + Send + 'static) {
        let state = Arc::clone(&self.state);
        let (stop, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("wb-startup-log".into())
            .spawn(move || {
                while let Err(mpsc::RecvTimeoutError::Timeout) = rx.recv_timeout(interval) {
                    report(state.snapshot());
                }
            });
        // A diagnostic thread is never a prerequisite for recovery.
        match handle {
            Ok(handle) => self.reporter = Some((stop, handle)),
            Err(e) => log_message(format_args!("wodenbase startup progress unavailable: {e}")),
        }
    }

    pub(crate) fn stage(&self, name: &'static str) {
        self.phase(name, "", None, "");
    }

    // Only the coordinator changes phases, after joining the previous workers.
    pub(crate) fn phase(
        &self,
        name: &'static str,
        unit: &'static str,
        total: Option<usize>,
        detail: &'static str,
    ) {
        let mut phase = self.state.phase.lock();
        self.state.done.store(0, Relaxed);
        self.state.detail.store(0, Relaxed);
        *phase = Phase {
            name,
            unit,
            total,
            detail,
            since: Instant::now(),
        };
    }

    pub(crate) fn advance(&self, count: usize) {
        self.state.done.fetch_add(count, Relaxed);
    }

    pub(crate) fn detail(&self, value: u64) {
        self.state.detail.store(value, Relaxed);
    }

    pub(crate) fn add_pages(&self, count: usize) {
        self.state.detail.fetch_add(count as u64, Relaxed);
    }
}

impl Drop for StartupProgress {
    fn drop(&mut self) {
        if let Some((stop, handle)) = self.reporter.take() {
            drop(stop);
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_completed_work_across_workers_and_resets_on_transition() {
        let progress = StartupProgress::new(false);
        progress.phase("heap_validation", "files", Some(8), "pages_checked");
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    progress.add_pages(64);
                    progress.advance(1);
                });
            }
        });
        let line = progress.state.snapshot();
        assert!(line.contains("files=4/8 (50%) pages_checked=256"), "{line}");
        progress.phase("undo", "records_visited", None, "current_lsn");
        progress.detail(800);
        let line = progress.state.snapshot();
        assert!(line.contains("records_visited=0 current_lsn=800"));
        assert!(!line.contains('%'));
        progress.phase("index_rebuild", "tables", Some(0), "table_id");
        assert!(progress.state.snapshot().contains("tables=0/0 table_id=0"));
    }

    #[test]
    fn reports_while_work_is_blocked_and_stops_on_drop() {
        let (tx, rx) = mpsc::channel();
        let mut progress = StartupProgress::new(false);
        progress.phase("index_rebuild", "tables", Some(5), "table_id");
        progress.advance(1);
        progress.detail(17);
        progress.start(Duration::from_millis(10), move |line| {
            tx.send(line).unwrap()
        });
        for _ in 0..2 {
            let line = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                line.contains("phase=index_rebuild")
                    && line.contains("tables=1/5 (20%) table_id=17")
            );
        }
        drop(progress);
        // No join handle, open channel or reporter survives a failed open.
        assert!(rx
            .into_iter()
            .all(|line| line.contains("phase=index_rebuild")));
    }
}
