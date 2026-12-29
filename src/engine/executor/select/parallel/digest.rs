//! WB_DIGEST_V1: add XXH3-128 of each unframed utf8mb4 text row modulo
//! 2^128. Addition preserves duplicate multiplicity across unordered loads.
//! Scan the same protected MVCC view in every range. No rows cross threads.
use super::{effective_degree_for_pages, join_worker, page_partition, PARALLEL_WORKERS_SPAWNED};
use crate::engine::executor::mem_budget::{
    try_reserve_vec_hard, ScopedCharge, StorageLatchAdmissionScope,
};
use crate::engine::executor::select::execution_context::ExecutionContext;
use crate::mysql::protocol;
use crate::parser::DigestRanges;
use crate::storage::{error, ColumnState, DataTypeKind, Database, TableSchema, TxnView};
use crate::types::{Column, QueryError, Value};
use std::sync::{atomic::Ordering, Arc};

// Bound the lifetimes of heap locks and deferred undo lookups. A small
// heap runs inline even when the session permits many workers.
const BATCH_PAGES: u64 = 64;

#[derive(Default, Clone)]
pub(in crate::engine::executor) struct Part {
    pub rows: u64,
    pub hash: u128,
}

pub(in crate::engine::executor) struct Digest {
    pub parts: Vec<Part>,
    pub workers: u32,
    _memory: ScopedCharge,
}

impl Digest {
    fn new(ranges: Option<DigestRanges>) -> Result<Self, QueryError> {
        let mut memory = ScopedCharge::tracked();
        let mut parts = Vec::new();
        let count = ranges.map_or(1, |r| r.count);
        try_reserve_vec_hard(&mut parts, count, &mut memory, "row digest buckets")?;
        parts.resize(count, Part::default());
        Ok(Self {
            parts,
            workers: 1,
            _memory: memory,
        })
    }
    fn merge(&mut self, part: Self) -> Result<(), QueryError> {
        for (dst, src) in self.parts.iter_mut().zip(part.parts) {
            dst.rows = dst.rows.checked_add(src.rows).ok_or_else(|| {
                error(
                    crate::error::catalog::ER_UNKNOWN_ERROR,
                    "digest row count overflow",
                )
            })?;
            dst.hash = dst.hash.wrapping_add(src.hash);
        }
        Ok(())
    }
}

fn bucket(r: DigestRanges, row: &[Value]) -> Result<usize, QueryError> {
    let value = match row.get(r.column - 1) {
        Some(Value::Int(v)) => i128::from(*v),
        Some(Value::UInt(v)) => i128::from(*v),
        _ => {
            return Err(error(
                crate::error::catalog::ER_NOT_SUPPORTED_YET,
                "WB_DIGEST_V1 requires a non-null integer range column",
            ))
        }
    };
    Ok(((value - r.start).max(0) / i128::from(r.width)).min(r.count as i128 - 1) as usize)
}

struct Scan<'a> {
    db: &'a Arc<Database>,
    table: &'a TableSchema,
    txn: TxnView,
    indices: Vec<usize>,
    columns: Vec<Column>,
    ranges: Option<DigestRanges>,
}

impl Scan<'_> {
    fn range(&self, storage: u64, mut lo: u64, hi: u64) -> Result<Digest, QueryError> {
        let mut part = Digest::new(self.ranges)?;
        let mut visited = 0u64;
        let charset = crate::charset::resolve_result_charset(Some("utf8mb4"));
        let mut memory = ScopedCharge::tracked();
        let mut packet = Vec::new();
        while lo < hi {
            crate::engine::cancel::check_cancelled()?;
            let end = lo.saturating_add(BATCH_PAGES).min(hi);
            let _latch = StorageLatchAdmissionScope::enter();
            self.db.scan_rows_columns_storage_streaming_range(
                self.table,
                storage,
                self.txn,
                &self.indices,
                lo,
                end,
                |row| {
                    if visited & 1023 == 0 {
                        crate::engine::cancel::check_cancelled()?;
                    }
                    packet.clear();
                    let needed = protocol::estimate_text_row_packet_bytes(row);
                    if needed > packet.capacity() {
                        try_reserve_vec_hard(&mut packet, needed, &mut memory, "WB_DIGEST_V1 row")?;
                    }
                    protocol::text_row_packet_into_with_columns_info(
                        row,
                        &mut packet,
                        charset,
                        Some(&self.columns),
                    );
                    let slot = match self.ranges {
                        Some(ranges) => bucket(ranges, row)?,
                        None => 0,
                    };
                    let bin = &mut part.parts[slot];
                    bin.rows += 1;
                    bin.hash = bin.hash.wrapping_add(xxhash_rust::xxh3::xxh3_128(&packet));
                    visited += 1;
                    Ok(())
                },
            )?;
            lo = end;
        }
        Ok(part)
    }

    fn heap(&self, storage: u64, pages: u64, digest: &mut Digest) -> Result<(), QueryError> {
        let degree = effective_degree_for_pages(
            crate::planner::cpu_bound_parallel_degree(crate::planner::default_parallel_degree()),
            pages.div_ceil(BATCH_PAGES),
        );
        if degree == 1 {
            return digest.merge(self.range(storage, 0, pages)?);
        }

        let context = ExecutionContext::capture(self.txn);
        let (degree, _admission) = context.admit_scan(degree as usize)?;
        let degree = degree as u32;
        digest.workers = digest.workers.max(degree);
        if degree == 1 {
            return digest.merge(self.range(storage, 0, pages)?);
        }
        let ranges = page_partition(pages, degree);
        crate::util::thread_spawn::scope(|scope| {
            let mut handles = Vec::with_capacity(ranges.len());
            let mut result = Ok(());
            for (lo, hi) in ranges {
                let worker = context.clone();
                match crate::util::thread_spawn::Builder::new().spawn_scoped(scope, move || {
                    worker.run_native(self.db, || self.range(storage, lo, hi))
                }) {
                    Ok(handle) => handles.push(handle),
                    Err(e) => {
                        result = Err(error(
                            crate::error::catalog::ER_UNKNOWN_ERROR,
                            format!("cannot start digest worker: {e}"),
                        ));
                        break;
                    }
                }
            }
            PARALLEL_WORKERS_SPAWNED.fetch_add(handles.len() as u64, Ordering::Relaxed);
            // Always join every worker, even after a sibling failed.
            for handle in handles {
                let part = join_worker(handle, "parallel digest worker panicked");
                result = result.and_then(|()| digest.merge(part?));
            }
            result
        })
    }
}

pub(in crate::engine::executor) fn compute(
    db: &Arc<Database>,
    txn: TxnView,
    table: &TableSchema,
    ranges: Option<DigestRanges>,
) -> Result<Digest, QueryError> {
    // Never bypass a policy or synthesize a value absent from the heap.
    // Callers needing a special projection can use their normal SELECT.
    if table.system
        || crate::engine::rls::statement_security_enabled(db, table)?
        || table.iter_visible_columns().any(|(_, c)| {
            c.state != ColumnState::Public
                || c.generated_expr.is_some()
                || matches!(
                    c.data_type,
                    DataTypeKind::Json
                        | DataTypeKind::Vector { .. }
                        | DataTypeKind::Geometry { .. }
                )
        })
    {
        return Err(error(
            crate::error::catalog::ER_NOT_SUPPORTED_YET,
            "WB_DIGEST_V1 requires a plain table without row policies or computed projections",
        ));
    }
    if let Some(r) = ranges {
        if !(1..=4096).contains(&r.count)
            || r.width == 0
            || r.column == 0
            || !(i64::MIN as i128..=u64::MAX as i128).contains(&r.start)
            || !table
                .iter_visible_columns()
                .nth(r.column - 1)
                .is_some_and(|(_, c)| {
                    matches!(
                        c.data_type,
                        DataTypeKind::TinyInt
                            | DataTypeKind::SmallInt
                            | DataTypeKind::MediumInt
                            | DataTypeKind::Int
                            | DataTypeKind::BigInt
                    )
                })
        {
            return Err(error(
                crate::error::catalog::ER_NOT_SUPPORTED_YET,
                "WB_DIGEST_V1 requires valid integer ranges",
            ));
        }
    }
    db.check_primary_read_view(table, txn)?;
    let (indices, columns) = table
        .iter_visible_columns()
        .map(|(idx, c)| {
            (
                idx,
                Column {
                    name: c.name.clone(),
                    column_type: table.result_type(idx),
                    source: table.wire_column_source(idx),
                },
            )
        })
        .unzip();
    let scan = Scan {
        db,
        txn,
        table,
        indices,
        columns,
        ranges,
    };
    let mut digest = Digest::new(ranges)?;
    // Page numbers are local to each partition. Process the heaps in turn
    // so partition count cannot multiply the session's worker budget.
    for storage in db.scan_storage_ids(table) {
        scan.heap(
            storage,
            db.heap_page_count_for_storage(storage)?,
            &mut digest,
        )?;
    }
    crate::engine::cancel::check_cancelled()?;
    Ok(digest)
}
