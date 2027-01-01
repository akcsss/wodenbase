//! Query-local candidate admission and bounded reranking validation rounds.
//! Stability is an ANN work heuristic, never a proof of exact recall.

use std::sync::atomic::{AtomicUsize, Ordering};

// Count each query once, including the time spent finding candidates.
// Never wait for a permit while holding an index or heap lease.
static ACTIVE_SEARCHES: AtomicUsize = AtomicUsize::new(0);

pub(super) struct SearchShare;

impl SearchShare {
    pub(super) fn enter() -> Self {
        ACTIVE_SEARCHES.fetch_add(1, Ordering::Relaxed);
        Self
    }

    fn active(&self) -> usize {
        ACTIVE_SEARCHES.load(Ordering::Relaxed).max(1)
    }

    pub(super) fn degree(&self, requested: usize) -> usize {
        if requested <= 1 {
            return 1;
        }
        static CPUS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let cpus = *CPUS.get_or_init(|| {
            crate::util::thread_spawn::available_parallelism().map_or(1, usize::from)
        });
        let capacity =
            crate::planner::cpu_bound_parallel_degree(cpus.min(u32::MAX as usize) as u32) as usize;
        requested.min((capacity / self.active()).max(1))
    }

    pub(super) fn slice(&self) -> usize {
        // Give competing queries a chance to run between bounded graph
        // leases. The cursor still finishes the same ef before deciding.
        (1024 / self.active()).max(128)
    }
}

impl Drop for SearchShare {
    fn drop(&mut self) {
        ACTIVE_SEARCHES.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct CandidateBudget {
    k: usize,
    fixed: Option<usize>,
    available: Option<usize>,
    accepted: usize,
    examined: usize,
    guard: usize,
    guard_cap: usize,
    round_rows: usize,
    round_changes: usize,
    stable_rounds: usize,
    checks: u64,
}

impl CandidateBudget {
    pub(super) fn new(k: usize, multiplier: usize, fixed: bool, available: Option<usize>) -> Self {
        let k = available.map_or(k, |n| k.min(n));
        let target = k.saturating_mul(multiplier).max(32).max(k);
        Self {
            k,
            fixed: fixed.then_some(available.map_or(target, |n| target.min(n))),
            available,
            accepted: 0,
            examined: 0,
            guard: k.max(8),
            guard_cap: target.max(k.max(8)),
            round_rows: 0,
            round_changes: 0,
            stable_rounds: 0,
            checks: 0,
        }
    }

    pub(super) fn done(&self) -> bool {
        self.k == 0
            || self.available.is_some_and(|n| self.accepted >= n)
            || self.fixed.map_or(
                self.accepted >= self.k && self.stable_rounds >= 2,
                |target| self.accepted >= target,
            )
    }

    pub(super) fn nearing_completion(&self) -> bool {
        self.accepted >= self.k && (self.fixed.is_some() || self.stable_rounds > 0)
    }

    pub(super) fn checks(&self) -> u64 {
        self.checks
    }

    /// Optimistic demand assuming that no further winner is replaced.
    pub(super) fn navigation_target(&self) -> usize {
        if let Some(fixed) = self.fixed {
            return fixed;
        }
        let rounds = 2usize.saturating_sub(self.stable_rounds);
        let need = self.k.saturating_sub(self.accepted).saturating_add(
            self.guard
                .saturating_mul(rounds)
                .saturating_sub(self.round_rows),
        );
        self.available
            .unwrap_or(usize::MAX)
            .min(self.accepted.saturating_add(need))
    }

    pub(super) fn accepted(&self) -> usize {
        self.accepted
    }

    pub(super) fn remaining_qualified(&self) -> usize {
        if let Some(target) = self.fixed {
            return target.saturating_sub(self.accepted);
        }
        if self.accepted < self.k {
            self.k.saturating_sub(self.accepted)
        } else {
            self.guard.saturating_sub(self.round_rows).max(1)
        }
    }

    pub(super) fn next_batch(&self, remaining: usize, single_pass: bool) -> usize {
        if single_pass {
            return self.fixed.unwrap_or(self.k).max(1).min(remaining);
        }
        // A visible preselection already filters every candidate, so start
        // with full survival there. Still account for observed losses such
        // as duplicate physical identities across graph nodes.
        let prior = if self.available.is_some() { 1.0 } else { 2.0 };
        let rate = (self.accepted as f64 + 1.0) / (self.examined as f64 + prior);
        let requested = (self.remaining_qualified() as f64 / rate).ceil() as usize;
        requested.clamp(self.k.clamp(1, 32), 256).min(remaining)
    }

    pub(super) fn observe(&mut self, examined: usize, accepted: usize, changes: usize) {
        let was_full = self.accepted >= self.k;
        self.examined = self.examined.saturating_add(examined);
        self.accepted = self.accepted.saturating_add(accepted);
        if self.fixed.is_some() || !was_full {
            return;
        }
        self.round_rows = self.round_rows.saturating_add(accepted);
        self.round_changes = self.round_changes.saturating_add(changes);
        if self.round_rows >= self.guard {
            self.checks += 1;
            if self.round_changes == 0 {
                self.stable_rounds += 1;
            } else {
                self.stable_rounds = 0;
                self.guard = self.guard.saturating_mul(2).min(self.guard_cap);
            }
            self.round_rows = 0;
            self.round_changes = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_vector_navigation_target_tracks_validation_progress() {
        let mut b = CandidateBudget::new(10, 4, false, Some(100));
        assert_eq!(b.navigation_target(), 30);
        b.observe(10, 10, 0);
        b.observe(10, 10, 0);
        assert_eq!(b.navigation_target(), 30);
        b.observe(10, 10, 1);
        assert_eq!(b.navigation_target(), 70);
        assert_eq!(
            CandidateBudget::new(10, 4, true, Some(38)).navigation_target(),
            38
        );
    }

    #[test]
    fn filtered_vector_contention_limits_slices_and_workers_without_waiting() {
        let share = SearchShare::enter();
        let idle = share.slice();
        let peers: Vec<_> = (0..16).map(|_| SearchShare::enter()).collect();
        assert!(share.slice() < idle);
        assert_eq!(share.degree(1), 1);
        assert!(share.degree(4) <= 4);
        drop(peers);
        assert_eq!(share.slice(), idle);
    }

    #[test]
    fn enough_rows_and_a_fixed_multiplier_do_not_hide_late_winners() {
        let mut budget = CandidateBudget::new(100, 4, false, None);
        budget.observe(200, 100, 0);
        assert!(!budget.done(), "K alone cannot complete validation");
        assert!(!budget.nearing_completion());
        budget.observe(200, 100, 3);
        budget.observe(400, 200, 1);
        assert!(
            !budget.done(),
            "the old400-row cutoff still has new winners"
        );
        budget.observe(800, 400, 0);
        assert!(!budget.done(), "one stable round is insufficient");
        assert!(budget.nearing_completion());
        budget.observe(800, 400, 0);
        assert!(budget.done());
    }

    #[test]
    fn candidate_batches_follow_local_survival_and_stay_bounded() {
        let mut dense = CandidateBudget::new(100, 4, false, None);
        let mut sparse = CandidateBudget::new(100, 4, false, None);
        dense.observe(100, 90, 0);
        sparse.observe(100, 1, 0);
        assert!(dense.next_batch(1000, false) < sparse.next_batch(1000, false));
        assert_eq!(sparse.next_batch(1000, false), 256);
        assert_eq!(sparse.next_batch(7, false), 7);
        sparse.observe(256, 0, 0);
        assert!(!sparse.done());
    }

    #[test]
    fn explicit_pool_and_complete_visible_selection_keep_their_contracts() {
        let mut explicit = CandidateBudget::new(100, 4, true, None);
        assert_eq!(explicit.next_batch(1000, true), 400);
        explicit.observe(1000, 399, 100);
        assert!(!explicit.done());
        explicit.observe(10, 1, 1);
        assert!(explicit.done());
        let mut selected = CandidateBudget::new(100, 4, false, Some(12));
        assert_eq!(selected.next_batch(1000, false), 12);
        selected.observe(12, 12, 12);
        assert!(selected.done(), "every visible selected row was scored");
        assert!(CandidateBudget::new(100, 4, false, Some(0)).done());
    }
}
