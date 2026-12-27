//! Best-first R-tree walk. An entry at depth zero is a heap address.
//! Positive levels encode a page's expected level plus one.
use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

type Entry = Reverse<(u64, u16, u64)>;
type LeafKey = (u64, u64);

// Expose short ordered runs on demand. Limit both the sort between
// cancellation checks and the workspace for partial selection.
const PREFIX: usize = 32;
const MAX_RUN: usize = 2048;
const MAX_PENDING: usize = 64 * CAPACITY;

pub(crate) struct SpatialKnnCursor {
    cursor: SpatialCursor,
    // Covered by the cursor's fixed page workspace. Never hold a frame
    // latch while scoring, growing a queue or checking query memory.
    slots: Vec<u8>,
    zero_rows: Vec<u64>,
    next_zero: usize,
    may_have_empty: bool,
    frontier: BinaryHeap<Entry>,
    // The first ready entries are sorted largest first. Every remaining
    // entry is at least split, including keys added by later page reads.
    pending: Vec<LeafKey>,
    ready: usize,
    split: LeafKey,
    prefix: usize,
    local: crate::engine::executor::mem_budget::ScopedCharge,
}

impl SpatialIndexFile {
    // An empty geometry can be encoded as a degenerate origin box.
    pub(in crate::storage::core) fn root_cover(&self) -> Result<(Option<Mbr>, bool), QueryError> {
        self.healthy()?;
        let _guard = self.structure.read_recursive();
        let meta = self.meta()?;
        let mut possible_empty = false;
        let mut cover: Option<Mbr> = None;
        let level = self.with_spatial_page(meta.root, Some(meta.root), |bytes| {
            Node::visit_validated(bytes, |item| {
                let m = item.mbr;
                possible_empty |= if meta.height == 1 {
                    m.minx == 0. && m.maxx == 0. && m.miny == 0. && m.maxy == 0.
                } else {
                    m.minx <= 0. && m.maxx >= 0. && m.miny <= 0. && m.maxy >= 0.
                };
                cover = Some(cover.map_or(item.mbr, |m| m.union(&item.mbr)));
            })
        })?;
        if level != meta.height - 1 {
            return Err(corrupt("invalid spatial root level"));
        }
        Ok((cover, possible_empty))
    }

    // A short-lived hint only. Never retain a topology lease while
    // inspecting another tree, or use this sample to exclude a partition.
    pub(in crate::storage::core) fn knn_root_sample(
        &self,
        query: SearchWindow,
        may_have_empty: bool,
    ) -> Result<(f64, Option<Mbr>), QueryError> {
        let (cover, _) = self.root_cover()?;
        // The union is an ancestor even for a one-page tree.
        let distance = cover.map_or(f64::INFINITY, |m| {
            lower_bound(&query, m, 1, may_have_empty, f64::INFINITY)
        });
        Ok((distance, cover))
    }
}

impl SpatialKnnCursor {
    pub(in crate::storage::core) fn new(mut cursor: SpatialCursor, may_have_empty: bool) -> Self {
        let (root, level) = cursor.stack.pop().expect("fresh spatial cursor");
        Self {
            cursor,
            slots: Vec::new(),
            zero_rows: Vec::new(),
            next_zero: 0,
            may_have_empty,
            frontier: BinaryHeap::from([Reverse((0, level + 1, root))]),
            pending: Vec::new(),
            ready: 0,
            split: (0, 0),
            prefix: PREFIX,
            local: SpatialCandidates::repair_budget(),
        }
    }

    #[cold]
    fn grow_pending(&mut self) -> Result<(), QueryError> {
        let extra = self.pending.capacity().max(CAPACITY);
        let bytes = extra * std::mem::size_of::<LeafKey>();
        self.local.add_non_spillable(bytes)?;
        self.cursor._charge.try_grow(bytes)?;
        self.pending.try_reserve_exact(extra).map_err(|_| {
            crate::error::catalog::ER_OUTOFMEMORY.error("spatial KNN leaf allocation failed")
        })
    }

    #[inline]
    fn enqueue(&mut self, key: u64, level: u16, pointer: u64) -> Result<(), QueryError> {
        if self.frontier.len() == self.frontier.capacity() {
            let extra = self.frontier.capacity().max(CAPACITY);
            let bytes = extra * std::mem::size_of::<Entry>();
            self.local.add_non_spillable(bytes)?;
            self.cursor._charge.try_grow(bytes)?;
            self.frontier.try_reserve_exact(extra).map_err(|_| {
                crate::error::catalog::ER_OUTOFMEMORY
                    .error("spatial KNN frontier allocation failed")
            })?;
        }
        self.frontier.push(Reverse((key, level, pointer)));
        Ok(())
    }

    // Select just the next run. Its last key is no larger than the
    // smallest unselected key. Row IDs break ties even across runs.
    fn refill(&mut self) -> Result<(), QueryError> {
        crate::engine::cancel::check_cancelled()?;
        debug_assert_eq!(self.ready, 0);
        self.ready = self.prefix.min(self.pending.len());
        self.prefix = (self.prefix * 4).min(MAX_RUN);
        if self.ready < self.pending.len() {
            self.split = *self.pending.select_nth_unstable(self.ready).1;
        }
        self.pending[..self.ready].sort_unstable_by(|a, b| b.cmp(a));
        if self.ready == self.pending.len() {
            self.split = self.pending[0];
        }
        Ok(())
    }

    #[inline]
    fn next_entry(&mut self, cutoff: f64) -> Result<Option<Entry>, QueryError> {
        if self.pending.is_empty() {
            return Ok(self.frontier.pop());
        }
        let head = self.frontier.peek().copied();
        if self.ready == 0 {
            // An unexpanded page can beat the whole suffix. Do not order
            // the suffix at all once the exact SQL cutoff excludes it.
            if head.is_some_and(|Reverse((b, _, _))| b == 0 || b < self.split.0)
                || cutoff < f64::from_bits(self.split.0)
            {
                return Ok(self.frontier.pop());
            }
            self.refill()?;
        }
        let (bound, pointer) = self.pending[self.ready - 1];
        let row = Reverse((bound, 0, pointer));
        if head.is_some_and(|page| page > row) {
            return Ok(self.frontier.pop());
        }
        // Only the unsorted suffix moves. No second run buffer is needed.
        self.ready -= 1;
        self.pending.swap_remove(self.ready);
        Ok(Some(row))
    }

    fn load_slots(&mut self, id: u64, expected: u16) -> Result<(), QueryError> {
        let c = &self.cursor;
        if id == 0 || id >= c.next_page {
            return Err(corrupt("invalid cursor child id"));
        }
        let slots = &mut self.slots;
        slots.clear();
        if slots.capacity() == 0 {
            slots.try_reserve_exact(CAPACITY * 40).map_err(|_| {
                crate::error::catalog::ER_OUTOFMEMORY.error("spatial KNN page allocation failed")
            })?;
        }
        c.with_page(id, |bytes| {
            let (level, entries) = Node::slots(bytes)?;
            if level != expected {
                return Err(corrupt("invalid cursor child level"));
            }
            slots.extend_from_slice(entries);
            Ok(())
        })
    }

    /// The caller may only lower the cutoff, and only using visible,
    /// distinct rows with exact distances. Never drop a boundary tie.
    #[cfg(test)]
    pub(crate) fn next(&mut self, cutoff: f64) -> Result<Option<RowId>, QueryError> {
        Ok(self.next_with_bound(cutoff)?.map(|(id, _)| id))
    }

    // When a walk is paused, the first unconsumed entry certifies a lower
    // bound on the entire remaining frontier, including unexpanded pages.
    pub(crate) fn next_with_bound(
        &mut self,
        cutoff: f64,
    ) -> Result<Option<(RowId, f64)>, QueryError> {
        if let Some(&row) = self.zero_rows.get(self.next_zero) {
            self.next_zero += 1;
            return Ok(Some((unpack(row), 0.)));
        }
        self.zero_rows.clear();
        self.next_zero = 0;
        while let Some(Reverse((lower, depth, pointer))) = self.next_entry(cutoff)? {
            if f64::from_bits(lower) > cutoff {
                return Ok(None);
            }
            if depth == 0 {
                return Ok(Some((unpack(pointer), f64::from_bits(lower))));
            }
            crate::engine::cancel::check_cancelled()?;
            let level = depth - 1;
            self.load_slots(pointer, level).map_err(|err| {
                if err.is(crate::error::catalog::ER_INDEX_CORRUPT) {
                    self.cursor._handle.fence_persistent_corruption(err)
                } else {
                    err
                }
            })?;
            for offset in (0..self.slots.len()).step_by(40) {
                let item = Item::read(&self.slots[offset..offset + 40]);
                let bound = lower_bound(
                    &self.cursor.query,
                    item.mbr,
                    level,
                    self.may_have_empty,
                    cutoff,
                );
                if level == 0 && bound == 0. {
                    if self.zero_rows.capacity() == 0 {
                        self.zero_rows.try_reserve_exact(CAPACITY).map_err(|_| {
                            crate::error::catalog::ER_OUTOFMEMORY
                                .error("spatial KNN ties allocation failed")
                        })?;
                    }
                    self.zero_rows.push(item.pointer);
                    continue;
                }
                if bound > cutoff {
                    continue;
                }
                let key = bound.to_bits();
                // A new key before the boundary can precede any unconsumed
                // member of the run. Merge it through the page heap instead.
                if level == 0
                    && (key, item.pointer) >= self.split
                    && self.pending.len() < MAX_PENDING
                {
                    if self.pending.len() == self.pending.capacity() {
                        self.grow_pending()?;
                    }
                    self.pending.push((key, item.pointer));
                } else {
                    self.enqueue(key, level, item.pointer)?;
                }
            }
            if let Some(&row) = self.zero_rows.first() {
                self.next_zero = 1;
                return Ok(Some((unpack(row), 0.)));
            }
        }
        Ok(None)
    }
}

#[inline(always)]
fn lower_bound(
    window: &SearchWindow,
    m: Mbr,
    level: u16,
    may_have_empty: bool,
    cutoff: f64,
) -> f64 {
    // Empty geometries have a zero envelope at the origin and sort as
    // NULL first. Also visit every ancestor that could contain such a leaf.
    if may_have_empty
        && m.minx <= 0.
        && m.maxx >= 0.
        && m.miny <= 0.
        && m.maxy >= 0.
        && (level != 0 || (m.minx == m.maxx && m.miny == m.maxy))
    {
        return 0.;
    }
    if level == 0 && !may_have_empty {
        if let Some(d) = window.point_lower_bound(m, cutoff) {
            return d;
        }
    }
    if let Some(d) = window.geographic_lower_bound(m, cutoff) {
        return d;
    }
    let p = window.bounds;
    let squared = window.planar_squared_bound(m);
    if squared == 0. {
        return 0.;
    }
    let d = if squared.is_normal() {
        squared.sqrt()
    } else {
        let dx = (m.minx - p.maxx).max(p.minx - m.maxx).max(0.);
        let dy = (m.miny - p.maxy).max(p.miny - m.maxy).max(0.);
        dx.hypot(dy)
    };
    // Round outwards, allowing for coordinate cancellation in the exact
    // point/segment projection. Never prune on an overflowing estimate.
    if !d.is_finite() {
        return 0.;
    }
    let pad = p
        .minx
        .abs()
        .max(p.miny.abs())
        .max(p.maxx.abs())
        .max(p.maxy.abs())
        .max(m.minx.abs())
        .max(m.miny.abs())
        .max(m.maxx.abs())
        .max(m.maxy.abs())
        .max(d)
        .max(f64::MIN_POSITIVE)
        * (64. * f64::EPSILON);
    (d - pad).next_down().max(0.)
}
