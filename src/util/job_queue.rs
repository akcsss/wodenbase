//! A stable FIFO across capacity changes. Downsizing removes idle workers
//! first. Busy workers finish their current job before retiring.
use crate::engine::sysvar::builtin::systems::{Key, Policy};
use parking_lot::{Condvar, Mutex};
use std::{
    collections::VecDeque,
    sync::{Arc, Weak},
    thread::JoinHandle,
};

struct State<T> {
    jobs: VecDeque<T>,
    target: usize,
    capacity: usize,
    live: usize,
    closed: bool,
    handles: Vec<JoinHandle<()>>,
}
struct Work<T> {
    state: Mutex<State<T>>,
    ready: Condvar,
}
struct Controller<T> {
    work: Arc<Work<T>>,
    kind: Key,
    initial: usize,
    queue: usize,
    run: Arc<dyn Fn(T) + Send + Sync>,
}
type Activation = Box<dyn FnOnce()>;
trait Resize: Send + Sync {
    fn prepare(&self, p: &Policy) -> std::io::Result<Activation>;
    fn counts(&self) -> (Key, usize, usize);
}
type Pools = Vec<Weak<dyn Resize>>;
static ACTIVE: Mutex<Pools> = Mutex::new(Vec::new());
pub(crate) struct Prepared {
    // Serialize registration through policy publication. A lazily created
    // pool must observe either the new policy or this resize.
    _guard: parking_lot::MutexGuard<'static, Pools>,
    changes: Vec<Activation>,
}
impl Prepared {
    pub(crate) fn activate(&mut self) {
        for change in self.changes.drain(..) {
            change();
        }
    }
}
pub(crate) fn prepare(p: &Policy) -> std::io::Result<Prepared> {
    let mut entries = ACTIVE.lock();
    entries.retain(|w| w.strong_count() > 0);
    let changes = entries
        .iter()
        .filter_map(Weak::upgrade)
        .map(|e| e.prepare(p))
        .collect::<std::io::Result<_>>()?;
    Ok(Prepared {
        _guard: entries,
        changes,
    })
}
pub(crate) fn metrics() -> Vec<(String, String)> {
    let mut counts = [0; 4];
    for entry in ACTIVE.lock().iter().filter_map(Weak::upgrade) {
        let (key, live, waiting) = entry.counts();
        let i = if key == Key::Event { 0 } else { 2 };
        counts[i] += live;
        counts[i + 1] += waiting;
    }
    [
        "event_workers_live",
        "event_jobs_queued",
        "backup_workers_live",
        "backup_jobs_queued",
    ]
    .into_iter()
    .zip(counts)
    .map(|(k, v)| (k.into(), v.to_string()))
    .collect()
}
impl<T> Work<T> {
    fn receive(&self) -> Option<T> {
        let mut state = self.state.lock();
        loop {
            if !state.closed && state.live > state.target {
                state.live -= 1;
                return None;
            }
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            if state.closed {
                state.live -= 1;
                return None;
            }
            self.ready.wait(&mut state);
        }
    }
    fn close(&self) -> Vec<JoinHandle<()>> {
        let mut state = self.state.lock();
        state.closed = true;
        self.ready.notify_all();
        std::mem::take(&mut state.handles)
    }
}
impl<T: Send + 'static> Resize for Controller<T> {
    fn counts(&self) -> (Key, usize, usize) {
        let s = self.work.state.lock();
        (self.kind, s.live, s.jobs.len())
    }
    fn prepare(&self, p: &Policy) -> std::io::Result<Activation> {
        let count = p.get(self.kind, self.initial as u64) as usize;
        let count = if count == 0 { self.initial } else { count };
        let event = self.kind == Key::Event;
        let mut state = self.work.state.lock();
        if state.closed {
            return Ok(Box::new(|| {}));
        }
        state.handles.retain(|h| !h.is_finished());
        let mut staged = Vec::new();
        // Already busy retirees may leave during preparation. Size against
        // the old target and only activate workers still needed at commit.
        for index in state.target.min(state.live)..count {
            let (start, ready) = std::sync::mpsc::channel::<()>();
            let work = self.work.clone();
            let run = self.run.clone();
            let env = crate::util::env::override_snapshot();
            let name = if event { "event" } else { "backup" };
            let worker = crate::util::thread_spawn::Builder::new()
                .name(format!("wodenbase-{name}-worker-{index}"))
                .spawn(move || {
                    if ready.recv().is_err() {
                        return;
                    }
                    crate::util::env::with_override_snapshot(env, || {
                        while let Some(job) = work.receive() {
                            run(job);
                        }
                    })
                })?;
            staged.push((start, worker));
        }
        let work = self.work.clone();
        let capacity = if event {
            count * 2
        } else {
            p.get(Key::BackupQueue, self.queue as u64) as usize
        };
        Ok(Box::new(move || {
            let mut state = work.state.lock();
            if state.closed {
                return;
            }
            for (start, worker) in staged {
                if state.live >= count {
                    break;
                }
                if start.send(()).is_ok() {
                    state.handles.push(worker);
                    state.live += 1;
                }
            }
            state.target = count;
            state.capacity = capacity;
            work.ready.notify_all();
        }))
    }
}
pub(crate) struct Queue<T>(Arc<Controller<T>>);
impl<T: Send + 'static> Queue<T> {
    pub fn new(
        kind: Key,
        initial: usize,
        capacity: usize,
        run: impl Fn(T) + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let queue = Self(Arc::new(Controller {
            work: Arc::new(Work {
                ready: Condvar::new(),
                state: Mutex::new(State {
                    target: 0,
                    capacity,
                    live: 0,
                    closed: false,
                    handles: Vec::new(),
                    jobs: VecDeque::new(),
                }),
            }),
            kind,
            initial,
            queue: capacity,
            run: Arc::new(run),
        }));
        let mut entries = ACTIVE.lock();
        queue
            .0
            .prepare(&crate::engine::sysvar::builtin::systems::current())?();
        entries.retain(|w| w.strong_count() > 0);
        let handle: Arc<dyn Resize> = queue.0.clone();
        entries.push(Arc::downgrade(&handle));
        Ok(queue)
    }
    pub fn try_send(&self, job: T) -> Result<(), T> {
        let mut state = self.0.work.state.lock();
        if state.closed || state.jobs.len() >= state.capacity {
            return Err(job);
        }
        state.jobs.push_back(job);
        self.0.work.ready.notify_one();
        Ok(())
    }
    pub fn close(&self) -> Vec<JoinHandle<()>> {
        self.0.work.close()
    }
}
impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        self.0.work.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Barrier};
    use std::time::Duration;

    #[test]
    fn phase5_shrink_drains_accepted_work_before_shutdown() {
        let (done, results) = mpsc::channel();
        let fence = Arc::new(Barrier::new(3));
        let gate = fence.clone();
        let (started, ready) = mpsc::channel();
        let queue = Queue::new(Key::BackupWorkers, 2, 4, move |value| {
            if value < 2 {
                started.send(()).unwrap();
                gate.wait();
            }
            done.send(value).unwrap()
        })
        .unwrap();
        queue.try_send(0).unwrap();
        queue.try_send(1).unwrap();
        for _ in 0..2 {
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        for i in 2..6 {
            queue.try_send(i).unwrap();
        }
        assert_eq!(queue.try_send(6), Err(6));
        let mut policy = Policy::default();
        policy
            .assign(
                Key::BackupWorkers,
                &crate::engine::sysvar::SysVarValue::UInt(1),
            )
            .unwrap();
        policy
            .assign(
                Key::BackupQueue,
                &crate::engine::sysvar::SysVarValue::UInt(1),
            )
            .unwrap();
        queue.0.prepare(&policy).unwrap()();
        assert_eq!(queue.try_send(7), Err(7));
        fence.wait();
        let mut values: Vec<_> = (0..6)
            .map(|_| results.recv_timeout(Duration::from_secs(5)).unwrap())
            .collect();
        assert_eq!(
            values
                .iter()
                .copied()
                .filter(|n| *n >= 2)
                .collect::<Vec<_>>(),
            vec![2, 3, 4, 5]
        );
        values.sort_unstable();
        assert_eq!(values, (0..6).collect::<Vec<_>>());
        for worker in queue.close() {
            worker.join().unwrap();
        }
        assert_eq!(queue.0.counts().1, 0);
    }
}
