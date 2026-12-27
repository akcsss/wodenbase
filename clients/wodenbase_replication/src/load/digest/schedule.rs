//! A lease spans one CHECKSUM statement (or one client readback). Never
//! subdivide a table across snapshots. Redistribute its entire reservation
//! as soon as the statement finishes, including when it needs a retry.
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Condvar, Mutex,
};

#[derive(Clone, Copy)]
pub(super) struct Job {
    pub table: usize,
    pub rows: u64,
    pub native: bool,
}

struct Pending {
    jobs: VecDeque<Job>,
    rows: u128,
    free: usize,
    stopped: bool,
}

struct Load {
    rows: u128,
    workers: usize,
    cap: usize,
}

impl Pending {
    // Include tables at least as large as one worker's average load as
    // individual competitors. Pool the smaller tables into one divisible
    // backlog, so a long list of tiny tables doesn't consume one guaranteed
    // slot per table. At most 'free' competitors can be above the mean.
    fn degree(&self) -> usize {
        let first = self.jobs[0];
        let threshold = self.rows.div_ceil(self.free as u128).max(250_000);
        if self.free == 1 || !first.native || u128::from(first.rows) < threshold {
            return 1;
        }
        let mut rest = self.rows;
        let mut loads = Vec::new();
        for job in self
            .jobs
            .iter()
            .take_while(|j| u128::from(j.rows) >= threshold)
        {
            rest -= u128::from(job.rows);
            loads.push(Load {
                rows: u128::from(job.rows),
                workers: 1,
                cap: if job.native { self.free } else { 1 },
            });
        }
        let small = self.jobs.len() - loads.len();
        if small > 0 {
            loads.push(Load {
                rows: rest,
                workers: 1,
                cap: small,
            });
        }
        // Give each additional slot to the heaviest remaining load per
        // worker. Cross multiplication avoids rounding away a second
        // worker on a large table. Only commit the first job's allocation.
        for _ in loads.len()..self.free {
            let mut best: Option<&mut Load> = None;
            for load in &mut loads {
                if load.workers < load.cap
                    && best.as_ref().is_none_or(|other| {
                        load.rows * other.workers as u128 > other.rows * load.workers as u128
                    })
                {
                    best = Some(load);
                }
            }
            let Some(load) = best else { break };
            load.workers += 1;
        }
        loads[0].workers
    }
}

pub(super) struct Queue {
    pending: Mutex<Pending>,
    changed: Condvar,
}

impl Queue {
    pub fn new(jobs: impl Iterator<Item = Job>, budget: usize) -> Self {
        let mut jobs: Vec<_> = jobs.collect();
        jobs.sort_by_key(|j| (Reverse(j.rows), j.table));
        Self {
            pending: Mutex::new(Pending {
                rows: jobs.iter().map(|j| u128::from(j.rows)).sum(),
                jobs: jobs.into(),
                free: budget,
                stopped: false,
            }),
            changed: Condvar::new(),
        }
    }

    pub fn claim(&self, legacy: &AtomicBool) -> Option<Lease<'_>> {
        let mut pending = self.pending.lock().unwrap();
        while !pending.stopped && !pending.jobs.is_empty() && pending.free == 0 {
            pending = self.changed.wait(pending).unwrap();
        }
        if pending.stopped || pending.jobs.is_empty() {
            return None;
        }
        let degree = if legacy.load(Ordering::Relaxed) {
            1
        } else {
            pending.degree()
        };
        let job = pending.jobs.pop_front()?;
        pending.rows -= u128::from(job.rows);
        pending.free -= degree;
        Some(Lease {
            queue: self,
            job,
            degree,
            finished: false,
        })
    }
}

pub(super) struct Lease<'a> {
    queue: &'a Queue,
    pub job: Job,
    pub degree: usize,
    finished: bool,
}

impl Lease<'_> {
    pub fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut pending = self.queue.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.free += self.degree;
        // An error or panic must wake any peers waiting on this job.
        pending.stopped |= !self.finished;
        self.queue.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn queue(sizes: &[u64], budget: usize) -> Queue {
        Queue::new(
            sizes.iter().enumerate().map(|(table, &rows)| Job {
                table,
                rows,
                native: true,
            }),
            budget,
        )
    }

    #[test]
    fn secondary_large_table_keeps_parallel_scan_with_many_small_tables() {
        let legacy = AtomicBool::new(false);
        let mut sizes = vec![14_000_000, 55_000_000, 7_000_000];
        sizes.extend([40_000; 100]);
        let q = queue(&sizes, 8);
        let a = q.claim(&legacy).unwrap();
        let b = q.claim(&legacy).unwrap();
        let c = q.claim(&legacy).unwrap();
        assert_eq!((a.job.table, a.degree), (1, 5));
        assert_eq!((b.job.table, b.degree), (0, 2));
        assert_eq!(c.degree, 1);
        a.finish();
        b.finish();
        c.finish();
    }

    #[test]
    fn free_slots_follow_completion_order() {
        let legacy = AtomicBool::new(false);
        for (finish_first, next) in [(true, 2), (false, 1)] {
            let q = queue(&[12_000_000, 2_000_000, 2_000_000, 1_000_000], 4);
            let a = q.claim(&legacy).unwrap();
            let b = q.claim(&legacy).unwrap();
            assert_eq!((a.degree, b.degree), (3, 1));
            if finish_first {
                a.finish()
            } else {
                b.finish()
            }
            let c = q.claim(&legacy).unwrap();
            assert_eq!(c.degree, next);
            c.finish();
        }
    }

    #[test]
    fn fallback_reads_only_reserve_one_slot() {
        let legacy = AtomicBool::new(false);
        let q = Queue::new(
            [
                Job {
                    table: 1,
                    rows: 12_000_000,
                    native: false,
                },
                Job {
                    table: 2,
                    rows: 3_000_000,
                    native: true,
                },
            ]
            .into_iter(),
            8,
        );
        let first = q.claim(&legacy).unwrap();
        assert_eq!(first.degree, 1);
        legacy.store(true, Ordering::Relaxed);
        assert_eq!(q.claim(&legacy).unwrap().degree, 1);
        first.finish();
    }

    #[test]
    fn bounded_assignments_cover_each_table_once() {
        let legacy = AtomicBool::new(false);
        for budget in [1, 2, 3, 4, 8, 16, 64, 256] {
            let sizes = [0, 80_000, 900_000, u64::MAX, u64::MAX, 1, 300_000, 0];
            let q = queue(&sizes, budget);
            let mut active = VecDeque::new();
            let mut used = 0;
            let mut seen = Vec::new();
            while seen.len() < sizes.len() {
                while used < budget && seen.len() < sizes.len() {
                    let lease = q.claim(&legacy).unwrap();
                    assert!(lease.degree >= 1);
                    used += lease.degree;
                    assert!(used <= budget);
                    seen.push(lease.job.table);
                    active.push_back(lease);
                }
                let job = active.pop_front().unwrap();
                used -= job.degree;
                job.finish();
            }
            for job in active {
                job.finish()
            }
            seen.sort_unstable();
            assert_eq!(seen, (0..sizes.len()).collect::<Vec<_>>());
            assert_eq!(q.pending.lock().unwrap().free, budget);
            assert!(q.claim(&legacy).is_none());
        }
    }

    #[test]
    fn aborted_scan_wakes_and_stops_waiters() {
        let legacy = AtomicBool::new(false);
        let q = queue(&[100, 100], 1);
        let first = q.claim(&legacy).unwrap();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| q.claim(&legacy).is_none());
            drop(first);
            assert!(waiter.join().unwrap());
        });
    }
}
