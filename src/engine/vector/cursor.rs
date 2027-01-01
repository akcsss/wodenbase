//! Resumable ANN state. No heap visibility or SQL semantics live in this layer.
use super::{graph::VectorGraph, hnsw_core::Scored, selection::RowSelection};
use crate::engine::vector::workspace::VectorQueryCharge;
use crate::util::fast_hash::{ah_hash_set, AhHashSet};
use crate::{storage::RowId, types::QueryError, vector::VectorValue};
use std::{cmp::Reverse, collections::BinaryHeap, sync::Arc};

// Larger exhaustive passes use the executor's bounded exact Top-K.
pub(super) const EXHAUSTIVE_HNSW_CURSOR_LIMIT: usize = 4096;

pub(crate) struct CursorWork {
    pub(crate) ivf_tombstones: u64,
    pub(crate) visited: u64,
    pub(crate) distances: u64,
    pub(crate) predicate_skips: u64,
    pub(crate) empty_groups: u64,
    pub(crate) expanded_members: u64,
    pub(crate) pending_peak: u64,
    pub(crate) effective_ef: u64,
    pub(crate) connectors: u64,
}
/// Mapped FLOAT32 node addresses are immutable for the lifetime of a cursor.
struct MappedFrontier {
    nodes: BinaryHeap<Reverse<Scored<(u64, u64)>>>,
    deferred: usize,
    defer_rows: bool,
    stride: usize,
    visited: Vec<u64>,
}

impl MappedFrontier {
    const NO_ROW: u64 = u64::MAX;

    #[inline]
    fn unpack_row(packed: u64) -> RowId {
        RowId::new((packed >> 16) as u32, packed as u16)
    }

    #[inline]
    fn visit(&mut self, id: u64) -> Option<bool> {
        let slot = (id & u32::MAX as u64) as usize;
        if slot >= self.stride {
            return None;
        }
        let index = ((id >> 32) as usize)
            .checked_mul(self.stride)?
            .checked_add(slot)?;
        let word = self.visited.get_mut(index / 64)?;
        let mask = 1 << (index % 64);
        let fresh = *word & mask == 0;
        *word |= mask;
        Some(fresh)
    }
}

pub(crate) struct HnswCursorState {
    pub(crate) frontier: BinaryHeap<Reverse<Scored<u64>>>,
    pub(crate) visited: AhHashSet<u64>,
    pub(crate) pending: BinaryHeap<Reverse<Scored<RowId>>>,
    // One (next physical row, group) per duplicate coordinate, under the cursor epoch.
    pub(super) groups: BinaryHeap<Reverse<Scored<(RowId, usize)>>>,
    pub(super) staged: usize,
    mapped: Option<MappedFrontier>,
    pub(crate) expanded: usize,
    pub(crate) charge: VectorQueryCharge,
    allocation_credit: usize,
}
impl HnswCursorState {
    fn new() -> Result<Self, QueryError> {
        Ok(Self {
            frontier: BinaryHeap::new(),
            visited: ah_hash_set(),
            pending: BinaryHeap::new(),
            groups: BinaryHeap::new(),
            staged: 0,
            mapped: None,
            expanded: 0,
            charge: VectorQueryCharge::try_new_recoverable(0)?,
            allocation_credit: 0,
        })
    }
    /// Book bounded scratch slabs before mutation, amortizing the shared
    /// query/process ledger across discoveries. Tight budgets can still admit
    /// the minimum required allocation instead of paying for unused credit.
    pub(super) fn charge_allocation(&mut self, bytes: usize) -> Result<(), QueryError> {
        if self.allocation_credit < bytes {
            let required = bytes - self.allocation_credit;
            let reservation = required.max(16 * 1024);
            match self.charge.try_grow_recoverable(reservation) {
                Ok(()) => self.allocation_credit += reservation,
                Err(err)
                    if reservation > required && err.is(crate::error::catalog::ER_OUTOFMEMORY) =>
                {
                    self.charge.try_grow_recoverable(required)?;
                    self.allocation_credit += required;
                }
                Err(err) => return Err(err),
            }
        }
        self.allocation_credit -= bytes;
        Ok(())
    }
    pub(crate) fn push_pending(&mut self, row: RowId, distance: f64) -> Result<(), QueryError> {
        if self.pending.len() == self.pending.capacity() {
            let extra = self.pending.capacity().max(1);
            self.charge_allocation(extra.saturating_mul(48))?;
            self.pending.try_reserve_exact(extra).map_err(|_| {
                crate::storage::error(
                    crate::error::catalog::ER_OUTOFMEMORY,
                    "vector pending heap allocation failed",
                )
            })?;
        }
        self.pending.push(Reverse(Scored {
            id: row,
            dist: distance,
        }));
        Ok(())
    }
    pub(crate) fn discover(
        &mut self,
        id: u64,
        distance: f64,
        rows: impl IntoIterator<Item = RowId>,
        sid: u64,
        selection: Option<&RowSelection>,
    ) -> Result<(), QueryError> {
        self.charge_allocation(160)?;
        self.visited.insert(id);
        self.frontier.push(Reverse(Scored { id, dist: distance }));
        for row in rows {
            if selection.is_none_or(|s| s.contains(sid, row)) {
                self.push_pending(row, distance)?;
            }
        }
        Ok(())
    }
    pub(crate) fn start_mapped(
        &mut self,
        geometry: Option<(usize, usize)>,
    ) -> Result<(), QueryError> {
        let mut mapped = MappedFrontier {
            nodes: BinaryHeap::new(),
            deferred: 0,
            defer_rows: true,
            stride: 0,
            visited: Vec::new(),
        };
        if let Some((stride, slots)) = geometry {
            let words = slots.div_ceil(64);
            let bytes = words.saturating_mul(std::mem::size_of::<u64>());
            // Large or sparse files retain the query-local hash set. Keep the
            // bitmap optional so a tight budget still admits small searches.
            if bytes <= 256 * 1024 {
                match self.charge.try_grow_recoverable(bytes) {
                    Ok(()) => {
                        if mapped.visited.try_reserve_exact(words).is_ok() {
                            mapped.visited.resize(words, 0);
                            mapped.stride = stride;
                        } else {
                            self.charge.shrink(bytes);
                        }
                    }
                    Err(err) if err.is(crate::error::catalog::ER_OUTOFMEMORY) => {}
                    Err(err) => return Err(err),
                }
            }
        }
        self.mapped = Some(mapped);
        Ok(())
    }

    /// Mark a node before fetching its code. An uninitialized slot stays
    /// uninitialized until this mapping is revoked and the cursor invalidated.
    #[inline]
    pub(crate) fn visit_mapped(&mut self, id: u64) -> bool {
        self.mapped
            .as_mut()
            .expect("mapped cursor")
            .visit(id)
            .unwrap_or_else(|| self.visited.insert(id))
    }

    pub(crate) fn discover_mapped(
        &mut self,
        id: u64,
        distance: f64,
        row: Option<RowId>,
    ) -> Result<(), QueryError> {
        self.charge_allocation(160)?;
        let mapped = self.mapped.as_mut().expect("mapped cursor");
        let mut packed = MappedFrontier::NO_ROW;
        if let Some(row) = row {
            if mapped.defer_rows {
                packed = (u64::from(row.page_id) << 16) | u64::from(row.slot_id);
                mapped.deferred += 1;
            } else {
                self.push_pending(row, distance)?;
            }
        }
        self.mapped.as_mut().unwrap().nodes.push(Reverse(Scored {
            id: (id, packed),
            dist: distance,
        }));
        Ok(())
    }

    pub(crate) fn pop_mapped(&mut self) -> Result<Option<u64>, QueryError> {
        let mapped = self.mapped.as_mut().expect("mapped cursor");
        let Some(Reverse(next)) = mapped.nodes.pop() else {
            return Ok(None);
        };
        let (id, packed) = next.id;
        if mapped.defer_rows && packed != MappedFrontier::NO_ROW {
            mapped.deferred -= 1;
            self.push_pending(MappedFrontier::unpack_row(packed), next.dist)?;
        }
        Ok(Some(id))
    }

    /// Only eligible rows still waiting for expansion can support navigation.
    pub(super) fn mapped_frontier_matches(&self) -> usize {
        self.mapped.as_ref().map_or(0, |mapped| mapped.deferred)
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len() + self.groups.len() + self.mapped_frontier_matches()
    }

    pub(crate) fn frontier_distance(&self) -> Option<f64> {
        if let Some(mapped) = &self.mapped {
            return mapped.nodes.peek().map(|score| score.0.dist);
        }
        self.frontier.peek().map(|score| score.0.dist)
    }

    fn flush_deferred_rows(&mut self) -> Result<(), QueryError> {
        let count = self.mapped.as_ref().map_or(0, |mapped| mapped.deferred);
        if count == 0 {
            return Ok(());
        }
        self.charge_allocation(count.saturating_mul(48))?;
        let mapped = self.mapped.as_mut().expect("mapped cursor");
        self.pending
            .extend(mapped.nodes.iter().filter_map(|Reverse(node)| {
                let packed = node.id.1;
                (packed != MappedFrontier::NO_ROW).then(|| {
                    Reverse(Scored {
                        id: MappedFrontier::unpack_row(packed),
                        dist: node.dist,
                    })
                })
            }));
        mapped.deferred = 0;
        mapped.defer_rows = false;
        Ok(())
    }

    pub(crate) fn take(&mut self, limit: usize) -> Vec<(RowId, f64)> {
        let mut out = Vec::with_capacity(limit.min(self.pending.len()));
        for _ in 0..limit {
            let Some(Reverse(score)) = self.pending.pop() else {
                break;
            };
            out.push((score.id, score.dist));
        }
        out
    }

    /// Count candidates strictly closer than the frontier. Ties can still
    /// change the emitted batch. Stop counting as soon as it is covered.
    fn covers_frontier(&self, limit: usize) -> bool {
        let Some(next_distance) = self.frontier_distance() else {
            return true;
        };
        // Deferred rows have their scores in the frontier and therefore
        // cannot be strictly closer than its minimum. Only promoted rows
        // can prove that this batch is ready.
        self.pending.len() >= limit && self.ready_before(next_distance, limit) == limit
    }

    fn ready_before(&self, next_distance: f64, limit: usize) -> usize {
        if next_distance.is_nan() {
            return self.pending.len().min(limit);
        }
        self.pending
            .iter()
            .filter(|score| score.0.dist < next_distance)
            .take(limit)
            .count()
    }
}

/// Reprice only automatic, preselected HNSW searches. A decision here
/// requests a full visible-heap ranking, never a shorter ANN result.
pub(crate) struct FilteredNavigation {
    pub(crate) population: usize,
    pub(crate) selected: usize,
    pub(crate) exact_rows: usize,
    pub(crate) accepted: usize,
    pub(crate) target: usize,
}

impl FilteredNavigation {
    fn prefer_exact(&self, visits: u64, distances: u64, ready: usize) -> bool {
        // Require a real sample, and at least four expected matches under
        // the partition-wide selectivity estimate before judging locality.
        let expected = visits as f64 * self.selected as f64 / self.population.max(1) as f64;
        let matches = self.accepted.saturating_add(ready);
        if visits < 64 || expected < 4.0 || (matches as f64 + 1.0) * 2.0 >= expected {
            return false;
        }
        // Use actual graph distance work per local match, smoothing an
        // empty prefix by one hit. Compare only future work with scoring
        // the entire selection, including previously searched partitions.
        let missing = self.target.saturating_sub(matches);
        distances as f64 * missing as f64 > self.exact_rows as f64 * (matches as f64 + 1.0)
    }
}

pub(crate) struct VectorSearchCursor {
    pub(crate) graph: Arc<VectorGraph>,
    pub(crate) query: VectorValue,
    pub(crate) decoded: Vec<f32>,
    pub(crate) prepared: Option<super::quantization::QuantQuery>,
    pub(crate) native_prepared: Option<super::distance::PreparedNativeDistance>,
    pub(crate) paged_navigation: Option<super::hnsw_paged::PagedCursorNavigation>,
    #[cfg(test)]
    pub(crate) raw_navigation: bool,
    pub(crate) hnsw: HnswCursorState,
    pub(crate) probes: Vec<Scored<usize>>,
    pub(crate) ordered_probes: usize,
    // The sorted suffix holds the closest pending rows, nearest last.
    ivf_rows: Vec<Reverse<Scored<RowId>>>,
    ivf_ready: usize,
    ivf_window: usize,
    pub(crate) probe_position: usize,
    pub(crate) probe_offset: usize,
    pub(crate) resume_work: bool,
    pub(crate) max_navigation: usize,
    pub(crate) navigation_slice: usize,
    pub(crate) filter_cost: Option<FilteredNavigation>,
    pub(crate) local_filter_fallback: bool,
    pub(crate) admitted_ef: usize,
    pub(crate) navigation_incomplete: bool,
    pub(crate) scan_position: usize,
    pub(crate) scan_ids: Vec<u64>,
    pub(crate) epoch: u64,
    pub(crate) initialized: bool,
    pub(crate) sid: u64,
    pub(crate) selection: Option<Arc<RowSelection>>,
    pub(crate) allow_predicate_navigation: bool,
    pub(crate) work: CursorWork,
}
impl VectorSearchCursor {
    pub(crate) fn new(
        graph: Arc<VectorGraph>,
        query: &VectorValue,
        sid: u64,
        selection: Option<Arc<RowSelection>>,
    ) -> Result<Self, QueryError> {
        graph.ensure_valid()?;
        let dim = graph.dim();
        if dim != 0 && dim != query.dimension as usize {
            return Err(
                crate::error::catalog::WB_ER_VECTOR_DIMENSION_MISMATCH.error(format!(
                    "query vector has {} dimensions but index has {}",
                    query.dimension, dim
                )),
            );
        }
        let mut hnsw = HnswCursorState::new()?;
        hnsw.charge
            .try_grow_recoverable(query.payload.len().saturating_mul(5) + 256)?;
        let decoded = if matches!(
            graph.as_ref(),
            VectorGraph::Memory(_) | VectorGraph::Paged(_)
        ) {
            super::to_f32(query)
        } else {
            Vec::new()
        };
        Ok(Self {
            graph,
            query: query.clone(),
            decoded,
            prepared: None,
            native_prepared: None,
            paged_navigation: None,
            #[cfg(test)]
            raw_navigation: false,
            hnsw,
            probes: Vec::new(),
            ordered_probes: 0,
            ivf_rows: Vec::new(),
            ivf_ready: 0,
            ivf_window: 64,
            probe_position: 0,
            probe_offset: 0,
            resume_work: false,
            max_navigation: usize::MAX,
            navigation_slice: 1024,
            filter_cost: None,
            local_filter_fallback: false,
            admitted_ef: 0,
            navigation_incomplete: false,
            scan_position: 0,
            scan_ids: Vec::new(),
            epoch: 0,
            initialized: false,
            sid,
            selection,
            allow_predicate_navigation: false,
            work: CursorWork {
                ivf_tombstones: 0,
                visited: 0,
                distances: 0,
                predicate_skips: 0,
                empty_groups: 0,
                expanded_members: 0,
                pending_peak: 0,
                effective_ef: 0,
                connectors: 0,
            },
        })
    }
    #[cfg(test)]
    pub(crate) fn next_batch(
        &mut self,
        effort: usize,
        limit: usize,
        bounded_refinement: bool,
    ) -> Result<Option<Vec<(RowId, f64)>>, QueryError> {
        self.next_batch_guarded(effort, limit, bounded_refinement, |_| Ok(Some(())))
    }

    /// Revalidate and pin the backing pages for each bounded navigation slice.
    /// None requests heap completion if the cursor cannot certify its prefix.
    pub(crate) fn next_batch_guarded<G>(
        &mut self,
        effort: usize,
        limit: usize,
        bounded_refinement: bool,
        mut acquire: impl FnMut(&Arc<VectorGraph>) -> Result<Option<G>, QueryError>,
    ) -> Result<Option<Vec<(RowId, f64)>>, QueryError> {
        let graph = Arc::clone(&self.graph);
        graph.ensure_valid()?;
        let mut navigation_effort = effort.max(self.hnsw.expanded).min(self.max_navigation);
        self.navigation_incomplete = false;
        let valid = loop {
            crate::engine::cancel::check_cancelled()?;
            self.resume_work = false;
            self.admitted_ef = self.admitted_ef.max(navigation_effort);
            let Some(lease) = acquire(&graph)? else {
                return Ok(None);
            };
            // The FLOAT32 cursor orders a decoded probe with FLOAT32
            // reductions. At exhaustive width a prefix of that ordering
            // cannot replace the typed SQL Top-K, even on a tiny graph.
            if graph.has_mixed_float32_probe(&self.query) && navigation_effort >= graph.node_count()
            {
                return Ok(None);
            }
            let valid = match graph.as_ref() {
                VectorGraph::NativeHnsw(g) => g.advance_cursor(self, navigation_effort, limit)?,
                VectorGraph::NativeIvf(g) => g.advance_cursor(self, effort)?,
                VectorGraph::Memory(g) => g.advance_cursor(self, navigation_effort)?,
                VectorGraph::Paged(g) => g.advance_cursor(self, navigation_effort)?,
            };
            drop(lease);
            if !valid {
                break valid;
            }
            if self.navigation_incomplete {
                break true;
            }
            if !self.resume_work {
                if matches!(graph.as_ref(), VectorGraph::NativeIvf(_))
                    || self.hnsw.covers_frontier(limit)
                {
                    break true;
                }
                if navigation_effort >= self.max_navigation {
                    self.navigation_incomplete = true;
                    break true;
                }
                if self.filter_cost.as_ref().is_some_and(|cost| {
                    // A discovered member behind the frontier is not a
                    // sample from the explored neighborhood.
                    let ready = self
                        .hnsw
                        .frontier_distance()
                        .map_or(0, |next| self.hnsw.ready_before(next, limit));
                    cost.prefer_exact(self.work.visited, self.work.distances, ready)
                }) {
                    self.local_filter_fallback = true;
                    return Ok(None);
                }
                navigation_effort = if bounded_refinement {
                    // Recheck convergence after each short slice when the
                    // candidate pool is close to completion.
                    self.hnsw.expanded.saturating_add(64)
                } else {
                    navigation_effort
                        .saturating_mul(2)
                        .max(self.hnsw.expanded.saturating_add(1))
                }
                .min(self.max_navigation);
            }
            // Backend guards have been released before the next work slice.
            std::thread::yield_now();
        };
        graph.ensure_valid()?;
        if valid && self.navigation_incomplete {
            // A capped single-pass caller may still consume its candidates.
            self.hnsw.flush_deferred_rows()?;
        }
        if !valid {
            return Ok(None);
        }
        if !self.ivf_rows.is_empty() {
            return Ok(Some(self.take_ivf(limit)));
        }
        Ok(Some(self.hnsw.take(limit)))
    }

    fn take_ivf(&mut self, limit: usize) -> Vec<(RowId, f64)> {
        let take = limit.min(self.ivf_rows.len());
        if self.ivf_ready < take {
            // Iterative filters generally consume a small prefix. Partition
            // in place and grow geometrically if more batches are requested.
            // Reverse<Scored> keeps both distance and row-ID tie breaking.
            self.ivf_ready = self.ivf_window.max(take).min(self.ivf_rows.len());
            let start = self.ivf_rows.len() - self.ivf_ready;
            if start != 0 {
                self.ivf_rows.select_nth_unstable(start);
            }
            self.ivf_rows[start..].sort_unstable();
            self.ivf_window = self.ivf_ready.saturating_mul(2);
        }
        self.ivf_ready -= take;
        self.ivf_rows
            .drain(self.ivf_rows.len() - take..)
            .rev()
            .map(|Reverse(s)| (s.id, s.dist))
            .collect()
    }

    /// A search may widen later, but it cannot consume more rows than the
    /// statement's entire candidate budget. Keep the best such prefix and
    /// discard only a provably unconsumable tail. Charge actual capacity.
    pub(super) fn offer_ivf(&mut self, row: RowId, dist: f64) -> Result<(), QueryError> {
        let cap = self.max_navigation.max(1);
        let ceiling = cap.saturating_mul(2);
        // Widening introduces candidates that can outrank the entire suffix.
        self.ivf_ready = 0;
        let len = self.ivf_rows.len();
        if len == ceiling {
            self.ivf_rows
                .select_nth_unstable_by(cap, |a, b| a.0.cmp(&b.0));
            self.ivf_rows.truncate(cap);
        } else if len == self.ivf_rows.capacity() {
            let grow = len.max(8).min(ceiling - len);
            self.hnsw
                .charge
                .try_grow_recoverable(grow.saturating_mul(std::mem::size_of::<Scored<RowId>>()))?;
            self.ivf_rows.try_reserve_exact(grow).map_err(|_| {
                crate::error::catalog::ER_OUTOFMEMORY
                    .error("IVF cursor candidate allocation failed")
            })?;
        }
        self.ivf_rows.push(Reverse(Scored { id: row, dist }));
        Ok(())
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.hnsw.pending_len() + self.ivf_rows.len()
    }
    pub(crate) fn exhausted(&self) -> bool {
        self.hnsw.frontier_distance().is_none()
            && self.pending_len() == 0
            && (self.probes.is_empty() || self.probe_position >= self.probes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::vector::{
        hnsw::HnswIndex, ivf::IvfParams, native_hnsw::NativeHnsw, native_ivf::NativeIvf, Metric,
    };

    #[test]
    fn release_audit_tombstoned_graph_still_checks_query_dimension() {
        let graph = HnswIndex::new(Metric::L2, 4, 32);
        let row = RowId::new(1, 0);
        graph.insert(row, vec![1.0, 2.0]).unwrap();
        assert_eq!(graph.mark_deleted_by_row_id(row), 1);
        let graph = Arc::new(VectorGraph::Memory(graph));
        let query = crate::engine::vector::codec::from_f32(&[1.0]);
        let err = VectorSearchCursor::new(graph, &query, 1, None)
            .err()
            .unwrap();
        assert!(err.is(crate::error::catalog::WB_ER_VECTOR_DIMENSION_MISMATCH));
    }

    #[test]
    fn release_audit_large_exhaustive_cursor_requests_heap_completion() {
        let graph = HnswIndex::new(Metric::L2, 4, 32);
        let count = EXHAUSTIVE_HNSW_CURSOR_LIMIT + 1;
        for id in 0..count as u32 {
            graph
                .append_node(RowId::new(id, 0), vec![id as f32])
                .unwrap();
        }
        let graph = Arc::new(VectorGraph::Memory(graph));
        let query = crate::engine::vector::codec::from_f32(&[1.0]);
        let mut cursor = VectorSearchCursor::new(graph, &query, 1, None).unwrap();
        assert!(cursor.next_batch(count, 4, false).unwrap().is_none());
        assert_eq!(cursor.work.visited, 0);
    }

    #[test]
    fn filtered_navigation_uses_local_yield_and_remaining_work() {
        let mut cost = FilteredNavigation {
            population: 100_000,
            selected: 10_000,
            exact_rows: 10_000,
            accepted: 0,
            target: 30,
        };
        assert!(!cost.prefer_exact(16, 500, 0), "too few observations");
        assert!(!cost.prefer_exact(256, 4096, 24), "productive region");
        assert!(cost.prefer_exact(256, 4096, 1), "sparse local prefix");
        cost.exact_rows = 1_000_000;
        assert!(
            !cost.prefer_exact(256, 4096, 1),
            "completion includes other partitions"
        );
        cost.exact_rows = 10_000;
        cost.accepted = 28;
        assert!(!cost.prefer_exact(1024, 10000, 1), "one candidate left");
    }

    #[test]
    fn filtered_frontier_waits_for_ties_and_incomplete_batches() {
        let mut state = HnswCursorState::new().unwrap();
        for (id, distance) in [2.0, 3.0, 0.5, 1.0, 2.0].into_iter().enumerate() {
            state
                .push_pending(RowId::new(id as u32, 0), distance)
                .unwrap();
        }
        state.frontier.push(Reverse(Scored { id: 9, dist: 2.0 }));
        assert!(state.covers_frontier(2));
        assert!(!state.covers_frontier(3));
        assert!(!state.covers_frontier(6));
        state.frontier.clear();
        assert!(state.covers_frontier(6));
    }

    #[test]
    fn mapped_frontier_promotes_rows_and_flushes_capped_candidates_once() {
        let mut state = HnswCursorState::new().unwrap();
        state.start_mapped(Some((2, 4))).unwrap();
        let first = 1 << 32;
        let rows = [
            (first, 3.0, Some(RowId::new(12, 0))),
            (first + 1, 1.0, Some(RowId::new(10, 0))),
            (first + 2, 2.0, Some(RowId::new(11, 0))),
            (first + 3, 0.5, None),
        ];
        for (id, distance, row) in rows {
            assert!(state.visit_mapped(id));
            assert!(!state.visit_mapped(id));
            state.discover_mapped(id, distance, row).unwrap();
        }
        assert_eq!(state.pending_len(), 3);
        assert_eq!(state.pop_mapped().unwrap(), Some(first + 3));
        assert_eq!(state.pop_mapped().unwrap(), Some(first + 1));
        assert!(state.covers_frontier(1));
        assert!(!state.covers_frontier(2));
        assert_eq!(state.take(1), vec![(RowId::new(10, 0), 1.0)]);
        state.flush_deferred_rows().unwrap();
        assert_eq!(state.pop_mapped().unwrap(), Some(first + 2));
        assert_eq!(
            state.take(4),
            vec![(RowId::new(11, 0), 2.0), (RowId::new(12, 0), 3.0)]
        );
        assert_eq!(state.pending_len(), 0);
    }

    #[test]
    fn filtered_vector_cursor_reservations_preserve_tight_budgets_and_release() {
        use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
        let budget = Arc::new(MemBudget::new(450));
        with_query_budget(budget.clone(), || {
            let mut state = HnswCursorState::new().unwrap();
            for id in 0..2 {
                state
                    .discover(id, id as f64, [RowId::new(id as u32, 0)], 1, None)
                    .unwrap();
            }
            // Optional unused credit must not reject an otherwise admissible
            // discovery. A genuine limit miss must precede state mutation.
            let err = state
                .discover(2, 2.0, [RowId::new(2, 0)], 1, None)
                .unwrap_err();
            assert!(err.is(crate::error::catalog::ER_OUTOFMEMORY));
            assert_eq!(state.visited.len(), 2);
            assert_eq!(state.frontier.len(), 2);
            assert_eq!(
                state.take(3),
                vec![(RowId::new(0, 0), 0.0), (RowId::new(1, 0), 1.0)]
            );
            assert!(budget.used() > 0);
            assert!(budget.peak_used() <= 450);
        });
        assert_eq!(budget.used(), 0);

        let budget = Arc::new(MemBudget::new(256 * 1024));
        with_query_budget(budget.clone(), || {
            let mut state = HnswCursorState::new().unwrap();
            for id in (0..1000).rev() {
                state
                    .discover(id, id as f64, [RowId::new(id as u32, 0)], 1, None)
                    .unwrap();
            }
            let first = state.take(400);
            let second = state.take(1000);
            assert_eq!(first.len(), 400);
            assert_eq!(second.len(), 600);
            assert!(first
                .into_iter()
                .chain(second)
                .enumerate()
                .all(|(i, row)| { row == (RowId::new(i as u32, 0), i as f64) }));
            assert!(budget.used() > 0);
            assert!(budget.peak_used() <= 256 * 1024);
        });
        assert_eq!(budget.used(), 0);
    }
    #[test]
    fn vector_round2_duplicate_cursor_is_bounded_and_epoch_checked() {
        use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
        use crate::vector::VectorDataType;
        let graph = Arc::new(VectorGraph::NativeHnsw(
            NativeHnsw::new(VectorDataType::Int8, 2, Metric::L2, 8, 64, None).unwrap(),
        ));
        let value = super::super::codec::parse_typed_text("[1,0]", VectorDataType::Int8).unwrap();
        for i in 0..4096 {
            graph.insert(RowId::new(i, 0), value.clone()).unwrap();
        }
        graph.mark_deleted_by_row_id(RowId::new(0, 0)).unwrap();
        let mut selection = RowSelection::new().unwrap();
        let ids = (0..4096)
            .step_by(2)
            .map(|i| RowId::new(i, 0))
            .collect::<Vec<_>>();
        selection.append(7, &ids).unwrap();
        selection.seal().unwrap();
        let budget = Arc::new(MemBudget::new(32 * 1024));
        with_query_budget(budget.clone(), || {
            let mut cursor =
                VectorSearchCursor::new(graph.clone(), &value, 7, Some(Arc::new(selection)))
                    .unwrap();
            for batch in 0..2 {
                let rows = cursor.next_batch(8, 8, false).unwrap().unwrap();
                assert_eq!(rows.len(), 8);
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.0, RowId::new((batch * 8 + i as u32 + 1) * 2, 0));
                }
            }
            assert_eq!(cursor.work.distances, 1);
            assert!(cursor.work.expanded_members <= 34);
            assert!(cursor.work.pending_peak <= 9);
            assert!(!cursor.exhausted());
            graph.mark_deleted_by_row_id(RowId::new(34, 0)).unwrap();
            assert!(cursor.next_batch(8, 8, false).unwrap().is_none());
        });
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn vector_round3_sparse_duplicate_scan_releases_guard_between_slices() {
        use crate::vector::VectorDataType;
        let graph = Arc::new(VectorGraph::NativeHnsw(
            NativeHnsw::new(VectorDataType::Int8, 2, Metric::L2, 8, 64, None).unwrap(),
        ));
        let v = super::super::codec::parse_typed_text("[1,0]", VectorDataType::Int8).unwrap();
        for i in (0..4096).rev() {
            graph.insert(RowId::new(i, 0), v.clone()).unwrap();
        }
        let mut selection = RowSelection::new().unwrap();
        let last = RowId::new(4095, 0);
        selection.append(7, &[last]).unwrap();
        selection.seal().unwrap();
        let mut cursor =
            VectorSearchCursor::new(graph.clone(), &v, 7, Some(Arc::new(selection))).unwrap();
        let mut slices = 0;
        let rows = cursor
            .next_batch_guarded(8, 1, false, |_| {
                slices += 1;
                Ok(Some(()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(rows, [(last, 0.0)]);
        assert!(slices >= 4);
        assert_eq!(cursor.work.expanded_members, 4096);
        assert_eq!(cursor.work.distances, 1);
    }

    #[test]
    fn filtered_vector_cursor_resumes_without_repeating_work_and_detects_mutations() {
        const ROWS: u32 = 1152;
        for kind in 0..4 {
            let (_paged_dir, paged_file) = crate::storage::source_audit_vector_file();
            let graph = Arc::new(match kind {
                0 => VectorGraph::Memory(HnswIndex::new(Metric::L2, 8, 64)),
                1 => VectorGraph::NativeHnsw(
                    NativeHnsw::new(
                        crate::vector::VectorDataType::Float16,
                        2,
                        Metric::L2,
                        8,
                        64,
                        None,
                    )
                    .unwrap(),
                ),
                2 => VectorGraph::NativeIvf(
                    NativeIvf::new(
                        crate::vector::VectorDataType::Float32,
                        2,
                        Metric::L2,
                        IvfParams {
                            nlist: 4,
                            ..Default::default()
                        },
                        None,
                    )
                    .unwrap(),
                ),
                _ => VectorGraph::Paged(super::super::hnsw_paged::PagedHnsw::new(paged_file)),
            });
            for i in 0..ROWS {
                let v = super::super::codec::from_f32(&[i as f32, 1.0]);
                let v = if kind == 1 {
                    super::super::codec::coerce_value(
                        crate::types::Value::Vector(v),
                        crate::vector::VectorDataType::Float16,
                        Some(2),
                    )
                    .unwrap()
                } else {
                    v
                };
                graph.insert(RowId::new(i, 0), v).unwrap();
            }
            if let VectorGraph::NativeIvf(g) = graph.as_ref() {
                g.train().unwrap();
            }
            let bad_query = super::super::codec::from_f32(&[1.0]);
            let failure = VectorSearchCursor::new(graph.clone(), &bad_query, 7, None)
                .err()
                .expect("dimension mismatch");
            assert!(failure.is(crate::error::catalog::WB_ER_VECTOR_DIMENSION_MISMATCH));
            let query = super::super::codec::from_f32(&[35.125, 1.0]);
            let mut selection = RowSelection::new().unwrap();
            let ids: Vec<_> = (0..ROWS)
                .filter(|i| i % 3 == 0)
                .map(|i| RowId::new(i, 0))
                .collect();
            selection.append(7, &ids).unwrap();
            selection.seal().unwrap();
            let selection = Arc::new(selection);
            let mut cursor =
                VectorSearchCursor::new(graph.clone(), &query, 7, Some(selection.clone())).unwrap();
            let effort = if kind == 2 { 4 } else { ROWS as usize };
            let first = cursor.next_batch(effort, 3, false).unwrap().unwrap();
            let distances = cursor.work.distances;
            let visits = cursor.work.visited;
            let second = cursor.next_batch(effort, 3, false).unwrap().unwrap();
            assert_eq!(cursor.work.distances, distances);
            assert_eq!(cursor.work.visited, visits);
            assert_eq!(first.len(), 3);
            assert_eq!(second.len(), 3);
            for (id, _) in first.iter().chain(&second) {
                assert!(selection.contains(7, *id));
            }
            assert!(first
                .iter()
                .all(|(id, _)| second.iter().all(|(other, _)| id != other)));
            let mut narrow =
                VectorSearchCursor::new(graph.clone(), &query, 7, Some(selection.clone())).unwrap();
            let nearest = narrow.next_batch(1, 32, true).unwrap().unwrap();
            let mut reranked = nearest.clone();
            for (id, distance) in &mut reranked {
                *distance = super::super::distance::ordering_distance(
                    &[35.125, 1.0],
                    &[id.page_id as f32, 1.0],
                    Metric::L2,
                );
            }
            reranked.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
            assert_eq!(
                reranked
                    .iter()
                    .take(3)
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>(),
                vec![RowId::new(36, 0), RowId::new(33, 0), RowId::new(39, 0)]
            );
            if kind != 2 {
                assert!(
                    narrow
                        .hnsw
                        .frontier_distance()
                        .is_none_or(|next| next > nearest.last().unwrap().1),
                    "a count of discovered matches is not a converged candidate pool"
                );
            }
            graph.mark_deleted_by_row_id(RowId::new(0, 0)).unwrap();
            assert!(cursor.next_batch(effort, 3, false).unwrap().is_none());
        }
    }
}

#[cfg(test)]
#[test]
fn ivf_rechecks_the_reader_lease_between_slices_and_bounds_postings() {
    use super::{codec, native_ivf::NativeIvf, IvfParams, Metric};
    use crate::vector::VectorDataType;
    let graph = NativeIvf::new(
        VectorDataType::Float32,
        2,
        Metric::L2,
        IvfParams::default(),
        None,
    )
    .unwrap();
    for id in 0..2500 {
        graph
            .insert(RowId::new(id, 0), codec::from_f32(&[id as f32, 0.]))
            .unwrap();
    }
    let graph = Arc::new(VectorGraph::NativeIvf(graph));
    let q = codec::from_f32(&[2499., 0.]);
    let mut cursor = VectorSearchCursor::new(graph.clone(), &q, 1, None).unwrap();
    cursor.max_navigation = 3;
    let mut slices = 0;
    let out = cursor
        .next_batch_guarded(1, 3, false, |_| {
            slices += 1;
            Ok((slices < 2).then_some(()))
        })
        .unwrap();
    assert!(out.is_none());
    assert_eq!(cursor.work.visited, 1024);
    assert!(cursor.pending_len() <= 6);
    let mut cursor = VectorSearchCursor::new(graph, &q, 1, None).unwrap();
    cursor.max_navigation = 3;
    let out = cursor.next_batch(1, 3, false).unwrap().unwrap();
    assert_eq!(
        out.iter().map(|r| r.0.page_id).collect::<Vec<_>>(),
        vec![2499, 2498, 2497]
    );
    assert_eq!(cursor.work.visited, 2500);
    assert!(cursor.pending_len() <= 3);
}

#[cfg(test)]
#[test]
fn ivf_widening_merges_pending_ties_and_drains_in_distance_order() {
    use super::{codec, native_ivf::NativeIvf, IvfParams, Metric};
    use crate::vector::VectorDataType;

    let ivf = NativeIvf::new(
        VectorDataType::Float32,
        2,
        Metric::L2,
        IvfParams::default(),
        None,
    )
    .unwrap();
    let values: Vec<_> = (0..1025)
        .rev()
        .map(|i| {
            let x = (i % 37) as f32 - 18.;
            (RowId::new(i, 0), codec::from_f32(&[x, 0.]))
        })
        .collect();
    ivf.initialize_from_sample(values.clone(), 8).unwrap();
    ivf.insert_batch(values).unwrap();
    ivf.delete(RowId::new(18, 0)).unwrap();
    let graph = Arc::new(VectorGraph::NativeIvf(ivf));
    let mut cursor = VectorSearchCursor::new(graph, &codec::from_f32(&[0., 0.]), 0, None).unwrap();
    let first = cursor.next_batch(1, 5, false).unwrap().unwrap();
    assert_eq!(first.len(), 5);
    assert!(cursor.pending_len() > 0);
    let mut expected: Vec<_> = (0..1025)
        .map(|i| (RowId::new(i, 0), ((i % 37) as f64 - 18.).powi(2)))
        .filter(|(id, _)| id.page_id != 18 && first.iter().all(|v| v.0 != *id))
        .collect();
    expected.sort_unstable_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut actual = Vec::new();
    for limit in [1, 63, 65, 3, 243, 1025] {
        actual.extend(cursor.next_batch(8, limit, false).unwrap().unwrap());
    }
    assert_eq!(actual, expected);
    assert!(cursor.exhausted());
    assert_eq!(cursor.work.visited, 1025);
}
