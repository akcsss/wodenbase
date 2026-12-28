//! Project an unfiltered inner product without expanding the input columns
//! into a hash join on a synthetic key. Both inputs use the planned scans.
use super::super::vec_bridge as bridge;
use super::*;
use crate::engine::expr_program::RowSource;
use crate::parser::JoinType;

struct Pair<'a>(&'a [Value], &'a [Value]);

impl RowSource for Pair<'_> {
    fn value_ref(&self, index: usize) -> Option<&Value> {
        if index < self.0.len() {
            self.0.get(index)
        } else {
            self.1.get(index - self.0.len())
        }
    }

    fn len(&self) -> usize {
        self.0.len() + self.1.len()
    }
}

pub(super) fn candidate(plan: &PhysicalPlan) -> bool {
    matches!(
        bridge::peel_projection(plan),
        PhysicalPlan::NestedLoopJoin {
            join_type: JoinType::Cross | JoinType::Inner,
            ..
        }
    )
}

struct Build<'a> {
    left: &'a PhysicalPlan,
    width: usize,
    projection: super::super::json_lateral::Projection,
    rows: Vec<Vec<Value>>,
    charge: ScanMemory,
}

fn prepare<'a>(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    plan: &'a PhysicalPlan,
    fields_only: bool,
) -> Result<Option<Build<'a>>, QueryError> {
    let PhysicalPlan::NestedLoopJoin {
        left,
        right,
        condition,
        ..
    } = bridge::peel_projection(plan)
    else {
        return Ok(None);
    };
    // The optional build may be discarded on an admission miss. Only
    // probe a plain, repeatable scan with no expression or runtime filter.
    if !candidate(plan)
        || txn.dirty_read
        || !bridge::vectorize_enabled_for_plan(plan)
        || super::super::analyze_stats::is_recording()
        || stmt.distinct
        || !stmt.group_by.is_empty()
        || !stmt.order_by.is_empty()
        || stmt.having.is_some()
        || stmt.limit.is_some()
        || stmt.offset.is_some()
        || stmt.sql_calc_found_rows
        || !stmt.query_hints.is_empty()
        || stmt.rls_security_context.is_some()
        || stmt.rls_expression_settings.is_some()
        || !matches!(
            left.as_ref(),
            PhysicalPlan::SeqScan { .. }
                | PhysicalPlan::ZoneMapScan { .. }
                | PhysicalPlan::IndexRangeScan { .. }
                | PhysicalPlan::IndexFastScan { .. }
        )
        || condition.as_ref().is_some_and(|expr| {
            !matches!(
            crate::engine::expr_program::ExprCompiler::capture_execution_constant(expr),
            Some(Value::Int(n)) if n != 0)
        })
    {
        return Ok(None);
    }
    const MAX_ROWS: usize = 512;
    let estimate = match right.as_ref() {
        PhysicalPlan::SeqScan {
            filter: None,
            runtime_filters,
            estimated_rows,
            ..
        } if runtime_filters.is_empty() => *estimated_rows,
        PhysicalPlan::IndexFastScan {
            filter: None,
            estimated_rows,
            ..
        } => *estimated_rows,
        _ => return Ok(None),
    };
    if estimate > MAX_ROWS as f64 {
        return Ok(None);
    }
    let mut fields = bridge::plan_output_template(left);
    let width = fields.len();
    fields.extend(bridge::plan_output_template(right));
    let Some(projection) =
        super::super::json_lateral::Projection::bind(stmt, &PlanRow::from_fields(fields))
    else {
        return Ok(None);
    };
    let slots = projection.field_indices();
    if slots.is_some() != fields_only {
        return Ok(None);
    }
    if let Some(slots) = &slots {
        let Some(start) = slots.iter().position(|i| *i >= width) else {
            return Ok(None);
        };
        let end = slots.iter().rposition(|i| *i >= width).unwrap() + 1;
        if !slots[start..end]
            .iter()
            .copied()
            .eq(slots[start]..slots[start] + end - start)
        {
            return Ok(None);
        }
    }
    let mut charge = ScanMemory::tracked();
    let cap = (charge.remaining() / 16).min(512 * 1024);
    let Some(mut build) = bridge::try_native_vec_input_stream(db, txn, right)? else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    while let Some(batch) = build.stream.next_batch()? {
        crate::engine::cancel::check_cancelled()?;
        if batch.visible_rows() > MAX_ROWS - rows.len() {
            return Ok(None);
        }
        for index in batch.visible_indices() {
            let row = batch.row(index);
            if fields_only && row.iter().any(|v| matches!(v, Value::Timestamp(_))) {
                return Ok(None);
            }
            let bytes = crate::engine::executor::mem_budget::estimate_row_bytes(&row)
                .saturating_add(std::mem::size_of::<Vec<Value>>());
            if !charge.add_within(bytes, cap) {
                return Ok(None);
            }
            rows.push(row);
        }
    }
    drop(build);

    Ok(Some(Build {
        left,
        width,
        projection,
        rows,
        charge,
    }))
}

pub(super) fn field_stream(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    plan: &PhysicalPlan,
    columns: &[Column],
) -> Result<Option<StreamingResultSet>, QueryError> {
    if !candidate(plan)
        || DEFER_PRODUCER.get()
        || !stmt.projection.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr {
                    expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                    ..
                }
            )
        })
        || !SelectResultNormalizer::new(columns, &stmt.projection)
            .adjustments
            .is_empty()
    {
        return Ok(None);
    }
    let Some(build) = prepare(db, txn, stmt, plan, true)? else {
        return Ok(None);
    };
    if build.rows.len() < 2 {
        return Ok(None);
    }
    let context =
        super::super::execution_context::ExecutionContext::capture(txn).fork_cursor_warnings();
    let Some(input) =
        bridge::try_stream_native_plan(db.clone(), txn, Arc::new(build.left.clone()), context)?
    else {
        return Ok(None);
    };
    let left = PlanRow::from_fields(bridge::plan_output_template(build.left));
    Ok(Some(super::super::json_lateral::field_product(
        db,
        txn,
        columns.to_vec(),
        input.cursor,
        left,
        build
            .projection
            .field_indices()
            .expect("bound field projection"),
        build.rows,
        build.charge,
    )))
}

pub(super) fn produce(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    plan: &PhysicalPlan,
    normalizer: &SelectResultNormalizer,
    tx: &mpsc::SyncSender<Result<QueuedChunk, QueryError>>,
    limit: usize,
) -> Result<bool, QueryError> {
    let Some(Build {
        left,
        width,
        mut projection,
        rows,
        charge: _charge,
    }) = prepare(db, txn, stmt, plan, false)?
    else {
        return Ok(false);
    };
    let Some(mut probe) = bridge::try_native_vec_input_stream(db, txn, left)? else {
        return Ok(false);
    };
    let mut pending = PendingRows::new();
    let mut first = true;
    let mut opening = true;
    while let Some(batch) = pull_batch(probe.stream.as_mut(), std::mem::take(&mut opening))? {
        for index in batch.visible_indices() {
            crate::engine::cancel::check_cancelled()?;
            let outer = batch.row(index);
            debug_assert_eq!(outer.len(), width);
            for (i, inner) in rows.iter().enumerate() {
                if i & crate::engine::cancel::SCALAR_ROW_CANCEL_MASK == 0 {
                    crate::engine::cancel::check_cancelled()?;
                }
                let mut result = projection.project(&Pair(&outer, inner))?;
                // Keep inline text in the channel. Expanding it before the
                // hand-off would allocate the same fields for every pair.
                normalizer.apply_domains(&mut result);
                if pending.push(result, if first { 1 } else { limit })? && !pending.flush(tx) {
                    return Ok(true);
                }
                first = false;
            }
        }
    }
    pending.flush(tx);
    Ok(true)
}
