//! window execution and preparation.

use super::*;

use super::super::plan::{
    window_group_input, window_group_values_spilled, window_spill_disabled, WindowRows,
};
use crate::engine::executor::row_spool::{RowSpool, RowSpoolBatches, RowSpoolBuilder};

enum WindowInput {
    Resident(Vec<Vec<Value>>, mem_budget::ScopedCharge),
    Spilled(Arc<RowSpool>),
}

/// Spill the admitted prefix on the first soft miss, then write subsequent
/// rows directly. The upstream may contain observable expressions.
fn collect_window_value_rows(
    upstream: &mut dyn BatchOperator,
    data_dir: &std::path::Path,
) -> Result<WindowInput, QueryError> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut charge = mem_budget::ScopedCharge::new(0);
    let mut spool = None;
    while let Some(batch) = upstream.next_batch()? {
        crate::engine::cancel::check_cancelled()?;
        for row in batch.visible_indices() {
            let bytes = batch.columns().iter().fold(0usize, |n, column| {
                n.saturating_add(column.owned_value_bytes(row))
            });
            if spool.is_none() {
                if let Err(err) = charge.add(bytes) {
                    if window_spill_disabled() {
                        return Err(err);
                    }
                    let mut writer = RowSpoolBuilder::new(data_dir, batch.columns().len())?;
                    for values in std::mem::take(&mut rows) {
                        writer.append(&values)?;
                    }
                    charge.release_bytes(charge.charged());
                    spool = Some(writer);
                }
            }
            if spool.is_some() {
                charge.add_force(bytes)?;
            } else if rows.len() == rows.capacity() {
                let additional = rows.capacity().max(batch.visible_rows()).max(1);
                mem_budget::try_reserve_vec_hard(
                    &mut rows,
                    additional,
                    &mut charge,
                    "window retained rows",
                )?;
            }
            let mut values =
                mem_budget::try_vec_with_capacity(batch.columns().len(), "window retained row")?;
            for column in batch.columns() {
                values.push(column.try_value_at(row)?);
            }
            if let Some(writer) = spool.as_mut() {
                writer.append(&values)?;
                drop(values);
                charge.release_bytes(bytes);
            } else {
                rows.push(values);
            }
        }
    }
    match spool {
        Some(writer) => Ok(WindowInput::Spilled(writer.finish()?)),
        None => Ok(WindowInput::Resident(rows, charge)),
    }
}

struct SpoolProjection {
    rows: Vec<Vec<Value>>,
    memory: mem_budget::ScopedCharge,
}

/// Share one replay when the union of window inputs is narrow. Admission
/// precedes expression evaluation, so a miss can safely reopen the spool.
fn try_spool_projection(
    spool: &Arc<RowSpool>,
    count: usize,
    positions: &[usize],
) -> Result<Option<SpoolProjection>, QueryError> {
    use crate::engine::executor::memory_footprint::AllocatedBytes;
    let row_bytes = positions.len().saturating_mul(std::mem::size_of::<Value>());
    let bytes = count.saturating_mul(std::mem::size_of::<Vec<Value>>().saturating_add(row_bytes));
    let mut memory = mem_budget::ScopedCharge::new(0);
    if memory.add(bytes).is_err() {
        return Ok(None);
    }
    let mut rows = mem_budget::try_vec_with_capacity(count, "window spool projection")?;
    let mut input = WindowRows::Spilled(Box::new(spool.reader()?));
    while let Some(values) = input.next_projected(positions, 0, |_, v| v)? {
        let extra = values.allocated_bytes().saturating_sub(row_bytes);
        if extra > 0 && memory.add(extra).is_err() {
            return Ok(None);
        }
        rows.push(values);
    }
    Ok(Some(SpoolProjection { rows, memory }))
}

/// Merge result slots with the original input in bounded batches.
struct SpilledWindowOutput {
    input: RowSpoolBatches,
    schema: Arc<BatchSchema>,
    values: Vec<std::vec::IntoIter<Value>>,
    slots: mem_budget::ScopedCharge,
}
impl BatchOperator for SpilledWindowOutput {
    fn schema(&self) -> &Arc<BatchSchema> {
        &self.schema
    }
    fn next_batch(&mut self) -> Result<Option<Batch>, QueryError> {
        let Some(batch) = self.input.next_batch()? else {
            return Ok(None);
        };
        let count = batch.visible_rows();
        let mut columns = batch.into_columns()?;
        use crate::engine::executor::memory_footprint::AllocatedBytes;
        let mut extra = self.slots.sibling();
        extra.add_force(self.values.len().saturating_mul(
            count.saturating_mul(std::mem::size_of::<Value>())
                + std::mem::size_of::<ColumnVector>(),
        ))?;
        for values in &mut self.values {
            let values = values.by_ref().take(count).collect::<Vec<_>>();
            // The iterator keeps its slot capacity. Only the nested allocations
            // move into the output batch, along with their reservation.
            let payload = values.iter().map(AllocatedBytes::allocated_bytes).sum();
            extra.absorb(&mut self.slots.split(payload));
            columns.push(ColumnVector::Generic { values });
        }
        Ok(Some(Batch::from_owned_columns(
            self.schema.clone(),
            columns.with_reconciled_charge(extra)?,
        )))
    }
}

/// Blocking window operator inside the common batch graph. The ordinary path
/// evaluates partitions directly over value rows extracted from typed batches
/// and moves the results back into typed output batches. If the value-row work
/// area cannot be reserved, the same already-consumed input is handed to the
/// canonical partition-spool implementation; the upstream is never reopened.
pub(super) struct WindowBatchOperator<'a> {
    pub(super) db: &'a Arc<Database>,
    pub(super) txn: TxnView,
    pub(super) plan: &'a PhysicalPlan,
    pub(super) upstream: Option<Box<dyn BatchOperator + 'a>>,
    pub(super) input_template: Vec<PlanField>,
    pub(super) windows: &'a [crate::planner::PhysicalWindowSpec],
    pub(super) schema: Arc<BatchSchema>,
    pub(super) properties: BatchProperties,
    pub(super) output: std::vec::IntoIter<Batch>,
    pub(super) memory_charge: Option<crate::engine::executor::mem_budget::ScopedCharge>,
    pub(super) partition_output:
        Option<Box<dyn crate::engine::executor::select::plan::PlanStream + 'a>>,
    pub(super) co_partitioned: bool,
    pub(super) compact_input: bool,
    pub(super) prefix_output: Option<Box<dyn BatchOperator + 'a>>,
}

impl WindowBatchOperator<'_> {
    fn install_spool_output(
        &mut self,
        spool: &Arc<RowSpool>,
        values: Vec<Vec<Value>>,
        slots: mem_budget::ScopedCharge,
        peak: u64,
    ) -> Result<Option<Batch>, QueryError> {
        analyze_stats::add_window_runtime(self.plan, "partition_spool", peak);
        let mut output = SpilledWindowOutput {
            input: RowSpoolBatches::new(spool, template_to_batch_schema(&self.input_template))?,
            schema: self.schema.clone(),
            values: values.into_iter().map(Vec::into_iter).collect(),
            slots,
        };
        let first = output.next_batch()?;
        self.prefix_output = Some(Box::new(output));
        Ok(first)
    }

    fn install_output(
        &mut self,
        batches: Vec<Batch>,
        mut charge: mem_budget::ScopedCharge,
    ) -> Result<(), QueryError> {
        let actual = batches.iter().fold(0usize, |n, batch| {
            n.saturating_add(batch.memory_bytes())
                .saturating_add(
                    batch
                        .columns()
                        .len()
                        .saturating_mul(std::mem::size_of::<ColumnVector>()),
                )
                .saturating_add(128)
        });
        if actual > charge.charged() {
            charge.add_force(actual - charge.charged())?;
        } else {
            charge.release_bytes(charge.charged() - actual);
        }
        let owner = crate::engine::executor::vec::batch::BatchCharge::shared(charge)?;
        self.output = batches
            .into_iter()
            .map(|batch| batch.with_shared_charge(owner.clone()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter();
        self.memory_charge = None;
        Ok(())
    }
}

impl BatchOperator for WindowBatchOperator<'_> {
    fn schema(&self) -> &Arc<BatchSchema> {
        &self.schema
    }

    fn properties(&self) -> BatchProperties {
        self.properties.clone()
    }

    fn next_batch(&mut self) -> Result<Option<Batch>, QueryError> {
        if let Some(output) = self.prefix_output.as_mut() {
            return output.next_batch();
        }
        if self.compact_input {
            self.compact_input = false;
            if let Some(upstream) = self.upstream.take() {
                match compact_window::prepare(
                    upstream,
                    &self.input_template,
                    self.windows,
                    self.schema.clone(),
                    self.plan,
                )? {
                    compact_window::Preparation::Ready(batches, charge) => {
                        self.co_partitioned = false;
                        self.install_output(batches, charge)?;
                        return Ok(self.output.next());
                    }
                    compact_window::Preparation::Streaming(upstream) => {
                        self.upstream = Some(upstream);
                    }
                }
            }
        }
        if self.co_partitioned {
            if let Some(upstream) = self.upstream.take() {
                if crate::engine::executor::cte::cte_materialization_active()
                    && matches!(self.properties.ordering, BatchOrdering::Unordered)
                    && spooled_prefix_window::supported(&self.input_template, self.windows)
                {
                    self.prefix_output = Some(spooled_prefix_window::prepare(
                        upstream,
                        &self.input_template,
                        self.windows,
                        self.schema.clone(),
                        self.properties.clone(),
                        self.plan,
                        self.db.data_dir(),
                        false,
                        Some((
                            self.db.clone(),
                            super::super::execution_context::ExecutionContext::capture(self.txn),
                        )),
                    ));
                    return self
                        .prefix_output
                        .as_mut()
                        .expect("prefix window prepared")
                        .next_batch();
                }
                let mut ordinal_name = "__wb_window_input_ordinal".to_string();
                while self
                    .input_template
                    .iter()
                    .any(|f| f.column.eq_ignore_ascii_case(&ordinal_name))
                    || self
                        .windows
                        .iter()
                        .any(|w| w.output_alias.eq_ignore_ascii_case(&ordinal_name))
                {
                    ordinal_name.push('_');
                }
                let input = BatchPlanRowStream {
                    input: upstream,
                    template: self.input_template.clone(),
                    current: None,
                    visible: Vec::new(),
                    position: 0,
                    finished: false,
                };
                self.partition_output = Some(
                    crate::engine::executor::select::plan::window_partition_input_stream(
                        self.db,
                        Box::new(input),
                        self.windows,
                        self.plan,
                        ordinal_name,
                        self.input_template.len(),
                    )?,
                );
            }
            let Some(stream) = self.partition_output.as_mut() else {
                return Ok(None);
            };
            let mut values = Vec::new();
            while values.len() < DEFAULT_BATCH_ROWS {
                let Some(row) = stream.next()? else {
                    break;
                };
                values.push(row.fields.into_iter().map(|field| field.value).collect());
            }
            if values.is_empty() {
                self.partition_output = None;
                return Ok(None);
            }
            return Ok(value_rows_into_batches(self.schema.clone(), values)
                .into_iter()
                .next());
        }
        if let Some(mut upstream) = self.upstream.take() {
            use crate::engine::executor::dispatch::{
                compute_window_partitions, evaluate_window_with_partitions, RankKind,
            };

            let input = collect_window_value_rows(upstream.as_mut(), self.db.data_dir())?;
            drop(upstream);
            let mut columns: Vec<crate::types::Column> = self
                .input_template
                .iter()
                .map(|field| crate::types::Column {
                    source: field.source.clone(),
                    name: field.column.clone(),
                    column_type: field.column_type,
                })
                .collect();
            let group_members = super::super::plan::window_groups(self.windows)?;
            let (mut value_rows, mut charge, replay) = match input {
                WindowInput::Resident(rows, charge) => (rows, charge, None),
                WindowInput::Spilled(spool) => {
                    analyze_stats::add_spill_bytes(self.plan, spool.bytes());
                    let count = usize::try_from(spool.len()).map_err(|_| {
                        crate::error::catalog::ER_OUT_OF_RESOURCES.error("window input too large")
                    })?;
                    let mut slots = mem_budget::force_charge_scoped(
                        count
                            .saturating_mul(self.windows.len())
                            .saturating_mul(std::mem::size_of::<Value>()),
                    )?;
                    let all: Vec<_> = (0..self.windows.len()).collect();
                    let projection = window_group_input(&columns, self.windows, &all);
                    // Variable-width columns can exceed the workspace partway
                    // through a pass. Keep those on the partition path.
                    let shared = if group_members.len() > 1
                        && projection.positions.len() < columns.len()
                        && projection
                            .columns
                            .iter()
                            .all(|c| compact_window::fixed_width(c.column_type).is_some())
                    {
                        try_spool_projection(&spool, count, &projection.positions)?
                    } else {
                        None
                    };
                    if let Some(projected) = shared {
                        columns = projection.columns;
                        (projected.rows, slots, Some((spool, projected.memory)))
                    } else {
                        let mut values = vec![vec![Value::Null; count]; self.windows.len()];
                        let mut peak = 0;
                        for members in &group_members {
                            let group = window_group_input(&columns, self.windows, members);
                            let rows = WindowRows::Spilled(Box::new(spool.reader()?));
                            peak = peak.max(window_group_values_spilled(
                                self.db,
                                self.plan,
                                rows,
                                &group.columns,
                                &group.positions,
                                &self.windows[members[0]],
                                members,
                                self.windows,
                                &mut values,
                                Some(&mut slots),
                            )?);
                        }
                        return self.install_spool_output(&spool, values, slots, peak);
                    }
                }
            };
            if value_rows.is_empty() {
                return Ok(None);
            }

            let top_k = if self.windows.len() == 1 {
                self.windows[0]
                    .top_k
                    .and_then(|k| RankKind::from_name(&self.windows[0].name).map(|kind| (k, kind)))
            } else {
                None
            };
            let mut kept_indices = None;
            let mut peak_partition_rows = 0u64;
            let mut window_values = vec![Vec::new(); self.windows.len()];
            for members in &group_members {
                let leader = &self.windows[members[0]];
                let group_top_k = (self.windows.len() == 1).then_some(top_k).flatten();
                let partitions = compute_window_partitions(
                    &columns,
                    &value_rows,
                    &leader.partition_by,
                    &leader.order_by,
                    group_top_k,
                )?;
                peak_partition_rows = peak_partition_rows
                    .max(partitions.iter().map(Vec::len).max().unwrap_or(0) as u64);
                if group_top_k.is_some() {
                    kept_indices = Some(partitions.iter().flatten().copied().collect::<Vec<_>>());
                }
                for &window_index in members {
                    let window = &self.windows[window_index];
                    let expression = Expr::WindowFunction {
                        name: window.name.clone(),
                        args: window.args.clone(),
                        spec: Box::new(crate::parser::WindowSpec {
                            partition_by: window.partition_by.clone(),
                            order_by: window.order_by.clone(),
                            frame: window.frame.clone(),
                            inherits: None,
                            modifier: window.modifier,
                            direct_reference: false,
                        }),
                    };
                    window_values[window_index] = evaluate_window_with_partitions(
                        &expression,
                        &partitions,
                        &columns,
                        &value_rows,
                    )?;
                    use crate::engine::executor::memory_footprint::AllocatedBytes;
                    // Spilled inputs have already reserved all inline result slots.
                    let reserved = if replay.is_some() {
                        value_rows
                            .len()
                            .saturating_mul(std::mem::size_of::<Value>())
                    } else {
                        0
                    };
                    charge.add_force(
                        window_values[window_index]
                            .allocated_bytes()
                            .saturating_sub(reserved),
                    )?;
                }
            }

            if let Some((spool, projection_memory)) = replay {
                drop(value_rows);
                drop(projection_memory);
                return self.install_spool_output(
                    &spool,
                    window_values,
                    charge,
                    peak_partition_rows,
                );
            }
            if let Some(kept) = kept_indices {
                let mut keep = vec![false; value_rows.len()];
                for index in kept {
                    keep[index] = true;
                }
                let mut output = Vec::with_capacity(keep.iter().filter(|value| **value).count());
                for (row_index, mut row) in value_rows.into_iter().enumerate() {
                    if !keep[row_index] {
                        continue;
                    }
                    row.extend(
                        window_values
                            .iter_mut()
                            .map(|values| std::mem::replace(&mut values[row_index], Value::Null)),
                    );
                    output.push(row);
                }
                value_rows = output;
            } else {
                for (row_index, row) in value_rows.iter_mut().enumerate() {
                    row.extend(
                        window_values
                            .iter_mut()
                            .map(|values| std::mem::replace(&mut values[row_index], Value::Null)),
                    );
                }
            }
            analyze_stats::add_window_runtime(
                self.plan,
                "batch_partition_state",
                peak_partition_rows,
            );
            charge.add_force(
                value_rows
                    .len()
                    .saturating_mul(self.schema.len())
                    .saturating_mul(std::mem::size_of::<Value>())
                    .saturating_mul(2),
            )?;
            let batches = value_rows_into_batches(self.schema.clone(), value_rows);
            self.install_output(batches, charge)?;
        }
        let batch = self.output.next();
        if batch.is_none() {
            self.memory_charge = None;
        }
        Ok(batch)
    }
}

pub(super) fn try_build_window_batch<'a>(
    db: &'a Arc<Database>,
    txn: TxnView,
    plan: &'a PhysicalPlan,
) -> Result<Option<VecBatchInput<'a>>, QueryError> {
    let PhysicalPlan::WindowAgg { input, windows, .. } = plan else {
        return Ok(None);
    };
    let Some(VecBatchInput {
        stream,
        mut template,
    }) = try_native_vec_input_stream(db, txn, input)?
    else {
        return Ok(None);
    };
    let input_template = template.clone();
    template.extend(windows.iter().map(|window| PlanField {
        meta: crate::engine::executor::select::plan::intern_col_meta(ColMeta {
            invisible: false,
            table: String::new(),
            alias: None,
            column: window.output_alias.clone(),
            column_type: window.output_type,
            source: window.output_source.as_ref().clone(),
        }),
        value: Value::Null,
    }));
    let schema = template_to_batch_schema(&template);
    let input_schema = template_to_batch_schema(&input_template);
    let mut compact_input = windows
        .first()
        .is_some_and(|first| windows.iter().all(|w| w.partition_by == first.partition_by));
    // Clustering evaluates rows in a different order before restoring their
    // ordinals. Volatile/session-dependent expressions retain the existing
    // evaluator so side effects and per-row evaluation order cannot change.
    if compact_input {
        for expr in windows.iter().flat_map(|w| {
            w.partition_by
                .iter()
                .chain(w.order_by.iter().map(|o| &o.expr))
                .chain(w.args.iter())
        }) {
            if matches!(expr, Expr::Wildcard) {
                continue;
            }
            let safe = expr_batch::compile_for_batch(expr, &input_schema)?.is_some_and(|program| {
                let capability = program.capability();
                capability.deterministic && !capability.depends_on_session
            });
            if !safe {
                compact_input = false;
                break;
            }
        }
    }
    // An empty PARTITION BY denotes one complete partition. Try compact
    // columns for it too, but retain the ordinary single-partition evaluator
    // on admission failure rather than introducing an ordinal-restoring sort.
    let co_partitioned = compact_input
        && windows
            .first()
            .is_some_and(|first| !first.partition_by.is_empty());
    let properties = stream.properties();
    Ok(Some(VecBatchInput {
        stream: Box::new(WindowBatchOperator {
            db,
            txn,
            plan,
            upstream: Some(stream),
            input_template,
            windows,
            schema,
            properties,
            output: Vec::new().into_iter(),
            memory_charge: None,
            partition_output: None,
            co_partitioned,
            compact_input,
            prefix_output: None,
        }),
        template,
    }))
}

#[cfg(test)]
mod input_memory_tests {
    use super::*;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};

    #[test]
    fn general_window_admits_each_input_before_requesting_the_next_batch() {
        struct Input {
            budget: Arc<MemBudget>,
            schema: Arc<BatchSchema>,
            yielded: bool,
        }
        impl BatchOperator for Input {
            fn schema(&self) -> &Arc<BatchSchema> {
                &self.schema
            }
            fn next_batch(&mut self) -> Result<Option<Batch>, QueryError> {
                if self.yielded {
                    assert!(
                        self.budget.used() >= 8192,
                        "window retained its first input without a reservation"
                    );
                    return Ok(None);
                }
                self.yielded = true;
                Ok(Some(Batch::new(
                    self.schema.clone(),
                    vec![ColumnVector::Generic {
                        values: vec![Value::Bytes(vec![1; 8192])],
                    }],
                )))
            }
        }
        let budget = Arc::new(MemBudget::new(1024 * 1024));
        with_query_budget(budget.clone(), || {
            let schema = Arc::new(BatchSchema::new(vec![BatchField {
                table: String::new(),
                alias: None,
                name: "v".into(),
                column_type: ColumnType::Blob,
                source: Default::default(),
            }]));
            let mut input = Input {
                budget: budget.clone(),
                schema,
                yielded: false,
            };
            let dir = tempfile::tempdir().unwrap();
            let result = collect_window_value_rows(&mut input, dir.path()).unwrap();
            drop(result);
            assert_eq!(budget.used(), 0);
        });
    }
}
