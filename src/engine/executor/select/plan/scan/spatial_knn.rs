//! The R-tree orders *lower bounds*, never final SQL keys. Certify a
//! prefix with exact distances. Keep boundary ties for unresolved SQL keys.
mod point_batch;
use super::*;
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::engine::executor::memory_footprint::AllocatedBytes;
use crate::engine::executor::select::analyze_stats;
use crate::storage::SpatialCandidates;
use std::collections::BinaryHeap;

const BATCH_ROWS: usize = 64;

// Equal SQL keys follow the original scan order, even if a later partition
// seeded the search. Row IDs are unique only within their physical table.
type Rank = ((Option<u64>, i64), (usize, RowId), usize);

// Bound once per execution, including all physical partitions of a table.
pub(in crate::engine::executor::select) struct KnnProbe {
    geom: wodenbase_geo::Geom,
    envelope: crate::engine::geo::SearchWindow,
    metric: planner::SpatialMetric,
    may_have_empty: bool,
}

impl KnnProbe {
    pub(in crate::engine::executor::select) fn bind(
        table: &PlanTable,
        index: &IndexSchema,
        center: &Expr,
        metric: planner::SpatialMetric,
    ) -> Option<Self> {
        let schema = &table.schema;
        let meta = &schema.columns[schema.column_index(index.columns.first()?).ok()?];
        let crate::storage::DataTypeKind::Geometry { srid, subtype } = meta.data_type else {
            return None;
        };
        let geographic = metric.geographic().is_some();
        if geographic != (srid == Some(4326)) {
            return None;
        }
        let may_have_empty = subtype != crate::storage::schema::GeometrySubtype::Point;
        let geom = planner::spatial_distance::probe(schema, index, center, geographic)?;
        let envelope = if geographic {
            crate::engine::geo::SearchWindow::geographic(&geom, 0., may_have_empty)?
        } else {
            crate::engine::geo::SearchWindow::planar_knn(
                geom.mbr()?,
                metric == planner::SpatialMetric::Maximum,
                matches!(geom, wodenbase_geo::Geom::Point(_)),
            )
        };
        Some(Self {
            geom,
            envelope,
            metric,
            may_have_empty,
        })
    }

    // Seed the shared cutoff with one promising partition. Stop reading
    // hints at zero, including overlapping trees and possible empty shapes.
    pub(super) fn first_partition(
        &self,
        db: &Database,
        index: &IndexSchema,
        ids: &[u64],
    ) -> Result<usize, QueryError> {
        Ok(self.seed(db, index, ids)?.0)
    }

    fn seed(
        &self,
        db: &Database,
        index: &IndexSchema,
        ids: &[u64],
    ) -> Result<(usize, Option<crate::engine::geo::Mbr>), QueryError> {
        let mut first = (0, None);
        let mut best = f64::INFINITY;
        for (pos, &id) in ids.iter().enumerate() {
            crate::engine::cancel::check_cancelled()?;
            let (bound, cover) =
                db.spatial_knn_root_sample(id, &index.name, self.envelope, self.may_have_empty)?;
            if bound < best {
                first = (pos, cover);
                best = bound;
                if bound == 0. {
                    break;
                }
            }
        }
        Ok(first)
    }
}

// Multiple index entries (including retired keys) can address one row.
// Keep one word per occupied group of 64 slots, never a dense array
// indexed by an untrusted or sparse page number. The logical count is
// used for the partition prefix and the residual selectivity estimate.
struct SeenRows {
    words: crate::util::fast_hash::AhHashMap<u64, u64>,
    rows: usize,
}

impl SeenRows {
    fn new() -> Self {
        Self {
            words: crate::util::fast_hash::ah_hash_map(),
            rows: 0,
        }
    }

    fn len(&self) -> usize {
        self.rows
    }

    #[inline]
    fn insert(&mut self, id: RowId, charge: &mut ScopedCharge) -> Result<bool, QueryError> {
        let key = (u64::from(id.page_id) << 10) | u64::from(id.slot_id >> 6);
        let mask = 1u64 << (id.slot_id & 63);
        if self.words.len() == self.words.capacity() {
            // Look up an already occupied word without growing the table.
            if let Some(bits) = self.words.get_mut(&key) {
                let fresh = *bits & mask == 0;
                *bits |= mask;
                self.rows += usize::from(fresh);
                return Ok(fresh);
            }
            let extra = self.words.capacity().max(8);
            // Include hash table slack and the old array during growth.
            charge.add_non_spillable(extra * 64)?;
            self.words.try_reserve(extra).map_err(|_| {
                crate::error::catalog::ER_OUTOFMEMORY
                    .error("spatial KNN visibility set allocation failed")
            })?;
        }
        let bits = self.words.entry(key).or_default();
        let fresh = *bits & mask == 0;
        *bits |= mask;
        self.rows += usize::from(fresh);
        Ok(fresh)
    }
}

// Keep no cursor or topology guard between partitions. Reopen only the
// frontiers still competitive after every tree contributed a prefix.
struct Deferred {
    ordinal: usize,
    lower: f64,
    seen: SeenRows,
    charge: ScopedCharge,
    remaining: usize,
    epoch: u64,
}

enum Segment<'a> {
    Full,
    Prefix(usize, &'a mut Vec<Deferred>),
    Finish(Deferred),
}

// A uniform estimate only sets the amount of speculative work. The
// distance certificate, never the estimate, decides whether to stop.
fn partition_prefix(
    db: &Database,
    table: &TableSchema,
    index: &IndexSchema,
    probe: &KnnProbe,
    filter: Option<&Expr>,
    ids: &[u64],
    seed: (usize, Option<crate::engine::geo::Mbr>),
    k: usize,
) -> Result<Option<usize>, QueryError> {
    let Some(predicate) = filter else {
        return Ok(None);
    };
    if seed.0 != 0
        || !(3..=32).contains(&ids.len())
        || probe.metric.geographic().is_some()
        || probe.may_have_empty
        || !matches!(probe.geom, wodenbase_geo::Geom::Point(_))
    {
        return Ok(None);
    }
    let total = table.stats.row_count as f64;
    let matches = planner::estimate_filter_rows(table, predicate, total);
    let Some(limit) = planner::spatial_distance::partition_prefix_len(k, total, matches, ids.len())
    else {
        return Ok(None);
    };
    // Overlapping covers need not have similar densities. A dense seed
    // can establish a much tighter cutoff than equally sized prefixes.
    // Estimate area per row, using equal populations without local stats.
    // Degenerate or overflowing covers cannot support this estimate.
    let spacing = |id: u64, m: crate::engine::geo::Mbr| {
        let rows = table
            .stats
            .partition_stats
            .get(&id)
            .map_or(total / ids.len() as f64, |s| s.row_count as f64);
        m.area() / rows.max(1.)
    };
    let Some(first) = seed.1 else { return Ok(None) };
    let mut min = spacing(ids[0], first);
    let mut max = min;
    if !min.is_normal() {
        return Ok(None);
    }
    for i in [ids.len() - 1, ids.len() / 2] {
        let (0., Some(cover)) =
            db.spatial_knn_root_sample(ids[i], &index.name, probe.envelope, false)?
        else {
            return Ok(None);
        };
        let area = spacing(ids[i], cover);
        if !area.is_normal() {
            return Ok(None);
        }
        min = min.min(area);
        max = max.max(area);
        // More than a twofold difference in a typical search radius.
        if max > 4. * min {
            return Ok(None);
        }
    }
    Ok(Some(limit))
}

// The ORDER BY geometry remains in the scan projection even when only
// the tie key is returned. Store common point-sized payloads in the
// already charged cell. Preserve the original bytes, including the SRID.
pub(in crate::engine::executor::select) enum RankedCell {
    InlineGeometry([u8; 25]),
    Owned(Value),
}

impl RankedCell {
    fn geometry(bytes: &[u8]) -> Self {
        match bytes.try_into() {
            Ok(point) => Self::InlineGeometry(point),
            Err(_) => Self::Owned(Value::Geometry(bytes.to_vec())),
        }
    }

    fn allocated_bytes(&self) -> usize {
        match self {
            Self::InlineGeometry(_) => 0,
            Self::Owned(v) => v.allocated_bytes(),
        }
    }

    fn into_value(self) -> Value {
        match self {
            Self::InlineGeometry(bytes) => Value::Geometry(bytes.to_vec()),
            Self::Owned(v) => v,
        }
    }

    pub fn append_to(&self, column: &mut crate::engine::executor::vec::batch::ColumnAccumulator) {
        use crate::engine::executor::vec::batch::BatchAccumSink;
        use crate::storage::RowDecodeSink;
        match self {
            Self::InlineGeometry(bytes) => {
                BatchAccumSink::new(std::slice::from_mut(column)).put_geometry(0, bytes)
            }
            Self::Owned(v) => column.push(v),
        }
    }
}

struct Search {
    best: BinaryHeap<Rank>,
    ties: SpatialCandidates,
    payloads: Vec<RankedCell>,
    charge: ScopedCharge,
    examined: u64,
    fetched: u64,
}

impl Search {
    fn new(k: usize, width: usize) -> Result<Self, QueryError> {
        let mut charge = ScopedCharge::new(0);
        let cells = k.saturating_mul(width);
        charge.add_non_spillable(cells.saturating_mul(std::mem::size_of::<RankedCell>()))?;
        let mut payloads = Vec::new();
        payloads.try_reserve_exact(cells).map_err(|_| {
            crate::error::catalog::ER_OUTOFMEMORY.error("spatial KNN payload allocation failed")
        })?;
        charge.add_non_spillable(k.saturating_mul(std::mem::size_of::<Rank>()))?;
        let mut best = BinaryHeap::new();
        best.try_reserve_exact(k).map_err(|_| {
            crate::error::catalog::ER_OUTOFMEMORY.error("spatial KNN rank allocation failed")
        })?;
        Ok(Self {
            best,
            ties: SpatialCandidates::empty()?,
            payloads,
            charge,
            examined: 0,
            fetched: 0,
        })
    }
}

pub(in crate::engine::executor::select) struct RankedRows<'a> {
    pub table: &'a PlanTable,
    pub columns: Vec<usize>,
    ranks: std::vec::IntoIter<Rank>,
    payloads: Vec<RankedCell>,
    _charge: ScopedCharge,
}

impl RankedRows<'_> {
    // Native batches consume borrowed values directly, without allocating a
    // Vec<Value> for each winner. The scalar iterator moves the same slots.
    pub fn as_slices(&self) -> impl ExactSizeIterator<Item = &[RankedCell]> {
        let width = self.columns.len();
        self.ranks
            .as_slice()
            .iter()
            .map(move |&(_, _, slot)| &self.payloads[slot * width..(slot + 1) * width])
    }
}

impl Iterator for RankedRows<'_> {
    type Item = Vec<Value>;
    fn next(&mut self) -> Option<Self::Item> {
        let (_, _, slot) = self.ranks.next()?;
        let width = self.columns.len();
        Some(
            self.payloads[slot * width..(slot + 1) * width]
                .iter_mut()
                .map(|v| std::mem::replace(v, RankedCell::Owned(Value::Null)).into_value())
                .collect(),
        )
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.ranks.size_hint()
    }
}
impl ExactSizeIterator for RankedRows<'_> {}

// Only bypass TopK when every ORDER BY component is represented exactly.
// Partial keys still use nearest_candidates and the generic SQL comparator.
pub(in crate::engine::executor::select) fn ranked_rows<'a>(
    db: &Arc<Database>,
    txn: TxnView,
    input: &'a PhysicalPlan,
    order: &[OrderBy],
    k: usize,
) -> Result<Option<RankedRows<'a>>, QueryError> {
    let PhysicalPlan::SpatialScan {
        table,
        index,
        filter,
        projected_columns,
        query_probe:
            planner::SpatialProbe::Nearest {
                metric,
                center,
                k: planned,
                offset,
                binding,
                tie_key,
            },
        ..
    } = input
    else {
        return Ok(None);
    };
    if binding.resolve_k_offset(*planned, *offset).0 != k
        || order.len() != 1 + usize::from(tie_key.is_some())
        || !order[0].asc
    {
        return Ok(None);
    }
    let Some((name, operand, order_metric)) = planner::spatial_distance::arguments(&order[0].expr)
    else {
        return Ok(None);
    };
    if order_metric != *metric
        || !name.eq_ignore_ascii_case(&index.columns[0])
        || !crate::engine::expr_program::expr_semantically_eq(operand, center)
    {
        return Ok(None);
    }
    if let Some((pos, asc)) = *tie_key {
        if asc != order[1].asc
            || txn.snapshot_scn < table.schema.columns[pos].not_null_from_scn
            || planner::expr_column_name(&order[1].expr)
                .and_then(|n| table.schema.column_index(n).ok())
                != Some(pos)
        {
            return Ok(None);
        }
    }
    let columns = projected_columns
        .as_deref()
        .cloned()
        .unwrap_or_else(|| logical_visible_column_indices(&table.schema));
    if columns.iter().any(|&i| {
        table
            .schema
            .columns
            .get(i)
            .is_none_or(|c| c.generated_expr.is_some())
    }) {
        return Ok(None);
    }
    let started = analyze_stats::is_recording().then(std::time::Instant::now);
    let io = started.map(|_| db.buffer_stats_counts());
    let Some(probe) = KnnProbe::bind(table, index, center, *metric) else {
        return Ok(None);
    };
    // Only this path has the complete SQL order and can move projected
    // values along with the global winners. Never publish partial results.
    let result = if table.schema.is_partitioned() {
        let ids = run_plan_scan_with_partition_pruning(table, filter, || {
            Ok(db.scan_storage_ids(&table.schema))
        })?;
        if ids.is_empty() || txn.dirty_read || txn.historical || k == 0 {
            return Ok(None);
        }
        let seed = if ids.len() > 1 {
            probe.seed(db, index, &ids)?
        } else {
            (0, None)
        };
        let prefix = partition_prefix(
            db,
            &table.schema,
            index,
            &probe,
            filter.as_ref(),
            &ids,
            seed,
            k,
        )?;
        let seed = seed.0;
        let mut pending = Vec::new();
        let mut memory = ScopedCharge::new(0);
        if prefix.is_some() {
            memory.add_non_spillable(ids.len() * std::mem::size_of::<Deferred>())?;
            pending.try_reserve_exact(ids.len()).map_err(|_| {
                crate::error::catalog::ER_OUTOFMEMORY.error("spatial KNN prefix allocation failed")
            })?;
        }
        let mut physical = table.clone();
        let mut visit = |ordinal: usize, state, segment: Segment<'_>| {
            crate::engine::cancel::check_cancelled()?;
            Arc::make_mut(&mut physical.schema).id = ids[ordinal];
            search(
                db,
                txn,
                &physical,
                index,
                &probe,
                k,
                *tie_key,
                Some(&columns),
                filter.as_ref(),
                f64::INFINITY,
                ordinal,
                state,
                segment,
            )
        };
        let mut state = None;
        for ordinal in std::iter::once(seed).chain((0..ids.len()).filter(|&n| n != seed)) {
            let segment = match prefix {
                Some(n) => Segment::Prefix(n, &mut pending),
                None => Segment::Full,
            };
            state = visit(ordinal, state, segment)?;
            if state.is_none() {
                return Ok(None);
            }
        }
        pending.sort_unstable_by(|a, b| a.lower.total_cmp(&b.lower));
        for rest in pending {
            let best = &state.as_ref().unwrap().best;
            if best.len() == k {
                let ((key, _), _, _) = *best.peek().unwrap();
                if rest.lower > key.map(f64::from_bits).unwrap_or(0.) {
                    break;
                }
            }
            state = visit(rest.ordinal, state, Segment::Finish(rest))?;
            if state.is_none() {
                return Ok(None);
            }
        }
        state
    } else {
        search(
            db,
            txn,
            table,
            index,
            &probe,
            k,
            *tie_key,
            Some(&columns),
            filter.as_ref(),
            f64::INFINITY,
            0,
            None,
            Segment::Full,
        )?
    };
    let Some(result) = result else {
        return Ok(None);
    };
    if let (Some(started), Some(io)) = (started, io) {
        analyze_stats::record_with_io_snapshot(
            db,
            input,
            started.elapsed().as_nanos(),
            result.best.len() as u64,
            io,
        );
        analyze_stats::add_range_scan_work_for_plan(input, result.examined, result.fetched, 0);
    }
    let mut ranks = result.best.into_vec();
    ranks.sort_unstable();
    Ok(Some(RankedRows {
        table,
        columns,
        ranks: ranks.into_iter(),
        payloads: result.payloads,
        _charge: result.charge,
    }))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::engine::executor::select) fn nearest_candidates(
    db: &Arc<Database>,
    txn: TxnView,
    table: &PlanTable,
    index: &IndexSchema,
    probe: &KnnProbe,
    k: usize,
    tie_key: Option<(usize, bool)>,
    filter: Option<&Expr>,
    shared: Option<&mut BinaryHeap<Option<u64>>>,
) -> Result<Option<SpatialCandidates>, QueryError> {
    // Only certified, visible and qualified rows in completed partitions
    // can bound the next walk. The upper bound is distance-only: a tie can
    // still outrank any winner on an unresolved suffix or on the row ID.
    let cutoff = shared
        .as_deref()
        .filter(|scores| scores.len() == k && k != 0)
        .and_then(|scores| scores.peek())
        .map_or(f64::INFINITY, |d| d.map(f64::from_bits).unwrap_or(0.));
    let Some(mut result) = search(
        db,
        txn,
        table,
        index,
        probe,
        k,
        tie_key,
        None,
        filter,
        cutoff,
        0,
        None,
        Segment::Full,
    )?
    else {
        return Ok(None);
    };
    if let Some(scores) = shared {
        for &((distance, _), _, _) in &result.best {
            if scores.len() < k {
                scores.push(distance);
            } else if let Some(mut worst) = scores.peek_mut() {
                if distance < *worst {
                    *worst = distance;
                }
            }
        }
    }
    result
        .ties
        .extend_checked(result.best.into_iter().map(|(_, (_, id), _)| id))?;
    Ok(Some(result.ties))
}

#[allow(clippy::too_many_arguments)]
fn search(
    db: &Arc<Database>,
    txn: TxnView,
    table: &PlanTable,
    index: &IndexSchema,
    probe: &KnnProbe,
    k: usize,
    tie_key: Option<(usize, bool)>,
    output: Option<&[usize]>,
    filter: Option<&Expr>,
    upper_bound: f64,
    ordinal: usize,
    previous: Option<Search>,
    segment: Segment<'_>,
) -> Result<Option<Search>, QueryError> {
    use crate::engine::executor::vec::batch::{BatchAccumSink, ColumnAccumulator, ColumnVector};
    use crate::engine::geo::sql::{geom_value, planar_distance};
    use crate::types::ColumnType;
    let schema = &table.schema;
    let column = schema.column_index(&index.columns[0])?;
    let meta = &schema.columns[column];
    if filter.is_some_and(|f| !planner::spatial_distance::safe_inner_filter(schema, f))
        || txn.dirty_read
        || txn.historical
        || txn.snapshot_scn < meta.not_null_from_scn
        || k == 0
        || k > planner::topk_max_heap_from_env()
        || k.saturating_mul(8) >= schema.stats.row_count as usize
    {
        return Ok(None);
    }
    // Retired keys need not appear in the physical tree. Never publish
    // speculative winners across a retirement, including rollback ABA.
    let epoch = db.index_repair_scope_version(schema.id, &index.name);
    // An occupied bucket can belong to an unrelated index. Try a single
    // batch first. For larger edits, bound registry work by table size
    // and cap it at a quarter of the minimum search work budget. Count
    // registrations, including repeated changes to the same row.
    const MIN_WORK: usize = 16_384;
    let (mut seen, mut charge, mut remaining, mut prefix) = match segment {
        Segment::Finish(saved) => {
            if epoch != saved.epoch {
                return Ok(None);
            }
            (saved.seen, saved.charge, saved.remaining, None)
        }
        other => {
            // A repaired ID can precede any distance. Process all such
            // partitions in one walk, using the normal retirement checks.
            let limit = match other {
                Segment::Prefix(n, pending) if epoch & 1 == 0 => Some((n, pending)),
                _ => None,
            };
            (
                SeenRows::new(),
                ScopedCharge::new(0),
                k.saturating_mul(64).max(MIN_WORK),
                limit,
            )
        }
    };
    let mut retired = if epoch & 1 == 0 {
        None
    } else {
        let limit = (schema.stats.row_count as usize / 16).clamp(BATCH_ROWS, MIN_WORK / 4);
        let mut budget = BATCH_ROWS;
        let mut reserved = 0;
        let rows = loop {
            // Include hash table slack and transient growth. Reserve
            // before touching the registry or acquiring a topology lease.
            charge.add_non_spillable((budget - reserved) * 64)?;
            reserved = budget;
            let rows = db.spatial_knn_retirements(schema.id, &index.name, budget);
            if db.index_repair_scope_version(schema.id, &index.name) != epoch {
                return Ok(None);
            }
            if let Some(rows) = rows {
                break rows;
            }
            if budget == limit {
                return Ok(None);
            }
            budget = limit;
        };
        Some(rows.into_iter())
    };
    let tie_key = tie_key.filter(|&(i, _)| txn.snapshot_scn >= schema.columns[i].not_null_from_scn);
    let mut columns = vec![column];
    if let Some((i, _)) = tie_key {
        columns.push(i);
    }
    let keys_only = columns.len();
    // Only fetch the extra integer fields needed to test eligibility.
    fn include_filter_columns(
        e: &Expr,
        schema: &crate::storage::TableSchema,
        cols: &mut Vec<usize>,
    ) {
        if let Expr::Binary { left, right, .. } = e {
            include_filter_columns(left, schema, cols);
            include_filter_columns(right, schema, cols);
        } else if let Some(i) =
            planner::expr_column_name(e).and_then(|n| schema.column_index(n).ok())
        {
            if !cols.contains(&i) {
                cols.push(i);
            }
        }
    }
    let mut row = Vec::new();
    let mut filter_columns = Vec::new();
    if let Some(expr) = filter {
        include_filter_columns(expr, schema, &mut filter_columns);
        for &pos in &filter_columns {
            if !columns.contains(&pos) {
                columns.push(pos);
            }
        }
        row.resize(schema.columns.len(), Value::Null);
    }
    let filter_end = columns.len();
    let predicate =
        filter.map(|f| crate::engine::expr_program::CompiledTableExpr::compile_once(f, schema));
    let crate::storage::DataTypeKind::Geometry {
        srid: Some(srid), ..
    } = meta.data_type
    else {
        return Ok(None);
    };
    let point = |bytes: &[u8]| crate::engine::geo::indexed_point(bytes, srid);
    // Read any other projected fields in the same MVCC read. Preserve the
    // scan's column order independently of the order used for scoring.
    let positions: Vec<_> = output
        .unwrap_or_default()
        .iter()
        .map(|&i| {
            columns.iter().position(|&c| c == i).unwrap_or_else(|| {
                columns.push(i);
                columns.len() - 1
            })
        })
        .collect();
    // Only retained ranks and payloads survive between partitions.
    // Per-tree scratch charges are released at the end of each walk.
    let Search {
        mut best,
        mut ties,
        mut payloads,
        charge: mut retained,
        mut examined,
        mut fetched,
    } = match previous {
        Some(search) => search,
        None => Search::new(k, positions.len())?,
    };
    let heap = db.cached_heap_handle(schema.id)?;
    db.check_primary_read_view(schema, txn)?;
    // The cursor pins topology, not buffer pages. Prevent memory pressure
    // from reentering storage while that shared lease is outstanding.
    let _admission = crate::engine::executor::mem_budget::StorageLatchAdmissionScope::enter();
    let mut walk =
        db.spatial_knn_cursor(schema, index, probe.envelope, probe.may_have_empty, txn)?;
    let geographic = probe.metric.geographic().is_some();
    // Share segment bounds across heap batches of this walk. Keep the
    // charge local: a suspended partition retains no borrowed line groups.
    let mut line_charge = ScopedCharge::new(0);
    let line = if probe.metric == planner::SpatialMetric::Minimum {
        wodenbase_geo::algo::LineProbe::prepare(
            &probe.geom,
            |n| line_charge.add_non_spillable(n),
            crate::engine::cancel::check_cancelled,
        )?
    } else {
        None
    };
    let mut geographic_probe = probe
        .metric
        .geographic()
        .map(|metric| crate::engine::geo::sql::GeographyProbe::new(&probe.geom, metric));
    let mut cutoff = if best.len() == k {
        let ((key, _), _, _) = *best.peek().unwrap();
        upper_bound.min(key.map(f64::from_bits).unwrap_or(0.))
    } else {
        upper_bound
    };
    // With expensive spheroid scoring, refresh the first loose cutoff
    // before fetching a full batch. Grow back to full width on dense ties.
    let mut refill = if geographic { k.clamp(4, 64) } else { 64 };
    // Restrict speculative payload reads to fixed-size point and integer
    // columns. Wide values still use predicate-first storage reads.
    let fixed = !probe.may_have_empty
        && (predicate.is_some() || columns.len() > keys_only || k > BATCH_ROWS)
        && columns[1..].iter().all(|&i| {
            let c = &schema.columns[i];
            c.data_type.is_integer() && c.generated_expr.is_none()
        });
    let mut scratch = None;
    let mut stopped = None;
    let mut exhausted = false;
    while !exhausted {
        crate::engine::cancel::check_cancelled()?;
        let mut batch = [RowId {
            page_id: 0,
            slot_id: 0,
        }; BATCH_ROWS];
        // Obtain an initial upper bound promptly; amortize subsequent
        // MVCC lookups for overlapping envelopes in small page-sorted groups.
        let target = if let Some((limit, _)) = &prefix {
            if seen.len() >= *limit {
                if let Some((_, lower)) = walk.next_with_bound(cutoff)? {
                    examined += 1;
                    stopped = Some(lower);
                }
                break;
            }
            (limit - seen.len()).min(batch.len())
        } else if best.len() < k {
            // Do not devolve into single-row heap reads as a selective
            // residual approaches K. Estimate only from this walk.
            let missing = k - best.len();
            // Fixed-width batches can sample earlier without speculative LOB reads.
            let sample = if fixed { 8 } else { BATCH_ROWS };
            let scale = if filter.is_some() && seen.len() >= sample {
                (seen.len() / best.len().max(1)).clamp(1, 8)
            } else {
                1
            };
            missing.saturating_mul(scale).min(batch.len())
        } else {
            let n = refill;
            refill = (refill * 2).min(batch.len());
            n
        };
        let mut len = 0;
        while len < target {
            // Never prune a retired ID by its physical position. The
            // visible version can be anywhere, even after a move.
            let id = if let Some(id) = retired.as_mut().and_then(Iterator::next) {
                id
            } else if let Some((id, _)) = walk.next_with_bound(cutoff)? {
                id
            } else {
                exhausted = true;
                break;
            };
            if remaining == 0 {
                return Ok(None);
            }
            remaining -= 1;
            examined += 1;
            if seen.insert(id, &mut charge)? {
                batch[len] = id;
                len += 1;
            }
        }
        if len == 0 {
            break;
        }
        let batch = &mut batch[..len];
        batch.sort_unstable();
        fetched += len as u64;
        let mut score = |id: RowId,
                         geom: &wodenbase_geo::Geom,
                         secondary: i64|
         -> Result<Option<usize>, QueryError> {
            let secondary = if matches!(tie_key, Some((_, false))) {
                !secondary
            } else {
                secondary
            };
            // No non-empty geometry can have negative distance. A worse
            // secondary key cannot improve an already-zero boundary.
            if best.len() == k {
                let ((d, key), _, _) = *best.peek().unwrap();
                if (d.is_none() || (d == Some(0) && !geom.is_empty())) && secondary > key {
                    return Ok(None);
                }
            }
            let distance = if let Some(prepared) = &mut geographic_probe {
                prepared.distance(geom)?
            } else if probe.metric == planner::SpatialMetric::Maximum {
                // Every vertex pair is at least as far apart as the two
                // envelopes. Only the exact maximum can rank a visible row.
                crate::engine::geo::sql::maximum_distance(geom, &probe.geom)?
            } else {
                match (&line, geom) {
                    (Some(line), wodenbase_geo::Geom::Point(p)) => {
                        Some(line.distance(*p, crate::engine::cancel::check_cancelled)?)
                    }
                    _ => planar_distance(geom, &probe.geom)?,
                }
            };
            if distance.is_some_and(|d| d > upper_bound) {
                return Ok(None);
            }
            // NULL sorts before zero. Distances are non-negative, so
            // their IEEE bit patterns preserve the exact numeric order.
            let key = (distance.map(f64::to_bits), secondary);
            let slot = if best.len() < k {
                let slot = best.len();
                best.push((key, (ordinal, id), slot));
                slot
            } else {
                let (worst, evicted, slot) = *best.peek().unwrap();
                if key > worst {
                    return Ok(None);
                }
                if key == worst {
                    if output.is_none() {
                        ties.extend_checked([id])?;
                        return Ok(None);
                    }
                    // Match stable sorting of the row-ID ordered scan.
                    if (ordinal, id) >= evicted {
                        return Ok(None);
                    }
                }
                *best.peek_mut().unwrap() = (key, (ordinal, id), slot);
                if output.is_none() {
                    if best.peek().unwrap().0 == worst {
                        ties.extend_checked([evicted.1])?;
                    } else {
                        ties.clear();
                    }
                }
                slot
            };
            Ok(output.map(|_| slot))
        };
        // Only associate a lane with its input ID when all rows were
        // decoded. Deleted slots or undo versions require explicit IDs.
        if fixed {
            let block = match &mut scratch {
                Some(block) => block,
                None => scratch.insert(point_batch::PointBatch::new(schema, &columns)?),
            };
            block.clear();
            let decoded = db.read_row_columns_many_into_sink(
                &heap,
                schema,
                batch,
                txn,
                &columns,
                &mut BatchAccumSink::new(&mut block.lanes),
            )?;
            // Missing slots also invalidate positional lane-to-RowId mapping.
            // Do not run the filter or update a rank until the batch is complete.
            if decoded == Some(len) {
                let Some((offsets, data)) = block.points() else {
                    return Ok(None);
                };
                for (i, &id) in batch.iter().enumerate() {
                    if let Some(expr) = &predicate {
                        for pos in 1..filter_end {
                            row[columns[pos]] = block.integer(pos, i);
                        }
                        if !expr.eval_bool(schema, &row)? {
                            continue;
                        }
                    }
                    let secondary = if tie_key.is_some() {
                        let Value::Int(n) = block.integer(1, i) else {
                            return Ok(None);
                        };
                        n
                    } else {
                        0
                    };
                    let bytes = &data[offsets[i] as usize..offsets[i + 1] as usize];
                    let geom = match point(bytes) {
                        Some(p) => p,
                        None => crate::engine::geo::read_geometry(bytes)?.geom,
                    };
                    if let Some(slot) = score(id, &geom, secondary)? {
                        retain_row(&mut payloads, slot, &positions, &mut retained, |pos| {
                            if pos == 0 {
                                RankedCell::geometry(bytes)
                            } else {
                                RankedCell::Owned(block.integer(pos, i))
                            }
                        })?;
                    }
                }
                if best.len() == k {
                    let ((key, _), _, _) = best.peek().unwrap();
                    cutoff = upper_bound.min(key.map(f64::from_bits).unwrap_or(0.));
                }
                continue;
            }
        }
        let mut acc = None;
        let decoded = if filter.is_none() && columns.len() == keys_only {
            let sink = acc.insert([
                ColumnAccumulator::for_type(ColumnType::Geometry, len),
                ColumnAccumulator::for_type(ColumnType::LongLong, len),
            ]);
            db.read_row_columns_many_into_sink(
                &heap,
                schema,
                batch,
                txn,
                &columns,
                &mut BatchAccumSink::new(&mut sink[..columns.len()]),
            )?
        } else {
            None
        };
        if decoded == Some(len) {
            let [geometries, keys] = acc.unwrap();
            let ColumnVector::Geometry {
                data,
                offsets,
                nulls: None,
            } = geometries.finish()
            else {
                return Ok(None);
            };
            let ColumnVector::I64 {
                data: keys,
                nulls: None,
            } = keys.finish()
            else {
                return Ok(None);
            };
            charge.add_non_spillable(data.capacity())?;
            for (i, &id) in batch.iter().enumerate() {
                let bytes = &data[offsets[i] as usize..offsets[i + 1] as usize];
                let geom = match point(bytes) {
                    Some(p) => p,
                    None => crate::engine::geo::read_geometry(bytes)?.geom,
                };
                let secondary = if tie_key.is_some() { keys[i] } else { 0 };
                if let Some(slot) = score(id, &geom, secondary)? {
                    retain_row(&mut payloads, slot, &positions, &mut retained, |pos| {
                        if pos == 0 {
                            RankedCell::geometry(bytes)
                        } else {
                            RankedCell::Owned(Value::Int(secondary))
                        }
                    })?;
                }
            }
            charge.release_bytes(data.capacity());
        } else {
            drop(acc);
            // Decode narrow integer predicates first. The storage path
            // reuses the pinned row for accepted payloads and handles
            // invisible, forwarded and older versions through MVCC.
            let early = predicate
                .as_ref()
                .filter(|_| !filter_columns.is_empty() && len >= 16);
            let rows = if let Some(expr) = early {
                db.read_row_columns_many_predicate_first_with_handle(
                    &heap,
                    schema,
                    batch,
                    txn,
                    &filter_columns,
                    &columns,
                    |values| {
                        for (&pos, v) in filter_columns.iter().zip(values) {
                            row[pos] = v.clone();
                        }
                        expr.eval_bool(schema, &row)
                    },
                )?
            } else {
                db.read_row_columns_many_with_handle(&heap, schema, batch, txn, &columns)?
            };
            for (id, mut values) in rows {
                if let Some(expr) = predicate.as_ref().filter(|_| early.is_none()) {
                    for (&pos, v) in columns[..filter_end].iter().zip(&values).skip(1) {
                        row[pos] = v.clone();
                    }
                    if !expr.eval_bool(schema, &row)? {
                        continue;
                    }
                }
                let secondary = match tie_key.map(|_| &values[1]) {
                    None => 0,
                    Some(Value::Int(n)) => *n,
                    _ => return Ok(None),
                };
                let geom = match &values[0] {
                    Value::Geometry(bytes) => point(bytes),
                    _ => None,
                };
                let geom = match geom {
                    Some(p) => p,
                    None => geom_value(&values[0], "ST_DISTANCE")?.geom,
                };
                if let Some(slot) = score(id, &geom, secondary)? {
                    retain_row(&mut payloads, slot, &positions, &mut retained, |pos| {
                        RankedCell::Owned(std::mem::replace(&mut values[pos], Value::Null))
                    })?;
                }
            }
        }
        if best.len() == k {
            let ((key, _), _, _) = best.peek().unwrap();
            cutoff = upper_bound.min(key.map(f64::from_bits).unwrap_or(0.));
        }
    }
    drop(walk);
    if db.index_repair_scope_version(schema.id, &index.name) != epoch {
        return Ok(None);
    }
    if let (Some(lower), Some((_, pending))) = (stopped, prefix.take()) {
        pending.push(Deferred {
            ordinal,
            lower,
            seen,
            charge,
            remaining,
            epoch,
        });
    }
    Ok(Some(Search {
        best,
        ties,
        payloads,
        charge: retained,
        examined,
        fetched,
    }))
}

// Fixed cells are reserved once. Only the capacity owned by variable-length
// values changes when the heap replaces an earlier winner.
fn retain_row(
    payloads: &mut Vec<RankedCell>,
    slot: usize,
    positions: &[usize],
    charge: &mut ScopedCharge,
    mut get: impl FnMut(usize) -> RankedCell,
) -> Result<(), QueryError> {
    let start = slot * positions.len();
    let mut old = 0usize;
    let mut new = 0usize;
    for (i, &pos) in positions.iter().enumerate() {
        let value = get(pos);
        new = new.saturating_add(value.allocated_bytes());
        if let Some(previous) = payloads.get_mut(start + i) {
            old = old.saturating_add(previous.allocated_bytes());
            *previous = value;
        } else {
            payloads.push(value);
        }
    }
    charge.resize_component(old, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};

    #[test]
    fn spatial_knn_seen_rows_handles_sparse_pages_and_all_slot_bits() {
        let mut seen = SeenRows::new();
        let mut charge = ScopedCharge::new(0);
        let mut reference = std::collections::HashSet::new();
        for pass in [0u16, 1, 1, 0] {
            for page in [0, 1, 1 << 22, u32::MAX, 1] {
                for slot in (0..=u16::MAX).skip(usize::from(pass)).step_by(2) {
                    let id = RowId::new(page, slot);
                    assert_eq!(seen.insert(id, &mut charge).unwrap(), reference.insert(id));
                    assert_eq!(seen.len(), reference.len());
                }
            }
        }
    }

    #[test]
    fn spatial_knn_seen_rows_bounds_dense_memory_and_releases_on_failure() {
        let budget = Arc::new(MemBudget::new(8192));
        with_query_budget(budget.clone(), || {
            let mut seen = SeenRows::new();
            let mut charge = ScopedCharge::new(0);
            for slot in 0..4096 {
                assert!(seen.insert(RowId::new(10, slot), &mut charge).unwrap());
            }
            assert!(budget.used() > 0);
            let mut rejected = false;
            for page in 100..1000 {
                if seen.insert(RowId::new(page, 0), &mut charge).is_err() {
                    rejected = true;
                    break;
                }
            }
            assert!(rejected);
        });
        assert_eq!(budget.used(), 0);
    }
}
