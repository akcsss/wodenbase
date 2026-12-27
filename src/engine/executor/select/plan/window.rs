//! window execution and preparation.

use super::*;

/// Sharing the sort also shares the evaluated keys. Keep volatile specifications independent.
pub(in crate::engine::executor::select) fn window_groups(
    windows: &[crate::planner::PhysicalWindowSpec],
) -> Result<Vec<Vec<usize>>, QueryError> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, window) in windows.iter().enumerate() {
        crate::engine::cancel::check_cancelled()?;
        if window
            .partition_by
            .iter()
            .chain(window.order_by.iter().map(|o| &o.expr))
            .all(crate::planner::expr_is_deterministic)
        {
            if let Some(group) = groups.iter_mut().find(|group| {
                let leader = &windows[group[0]];
                leader.partition_by == window.partition_by && leader.order_by == window.order_by
            }) {
                group.push(i);
                continue;
            }
        }
        groups.push(vec![i]);
    }
    Ok(groups)
}

/// Execute a `WindowAgg` plan node. Materialises the input rows, then
/// computes each window function in-place and appends the result as a
/// virtual column on every PlanRow.
///
/// Sort sharing: windows with identical `(partition_by, order_by)` are
/// grouped so the partition+sort work runs once per group.
/// Evaluate co-partitioned windows without retaining the complete input and
/// output at once. Both clustering and ordinal restoration use bounded sort
/// runs. Restoring ordinals preserves the WindowAgg input-order contract.
pub(in crate::engine::executor::select) fn window_partition_input_stream<'a>(
    db: &'a Arc<Database>,
    input: Box<dyn PlanStream + 'a>,
    windows: &'a [crate::planner::PhysicalWindowSpec],
    plan: &'a PhysicalPlan,
    ordinal_name: String,
    ordinal_position: usize,
) -> Result<Box<dyn PlanStream + 'a>, QueryError> {
    // A row ranked below K within any input chunk is also below K globally:
    // adding rows cannot improve its rank. Discard only these proven losers
    // before sorting the wide input by partition. Final window evaluation
    // still determines ranks over the surviving complete candidate set.
    let input = window_rank_prefilter(input, windows);
    struct Ordinals<'a> {
        input: Box<dyn PlanStream + 'a>,
        meta: ColMetaRef,
        ordinal: i64,
    }
    impl PlanStream for Ordinals<'_> {
        fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
            let Some(mut row) = self.input.next()? else {
                return Ok(None);
            };
            row.push_field(PlanField {
                meta: self.meta.clone(),
                value: Value::Int(self.ordinal),
            });
            self.ordinal = self.ordinal.checked_add(1).ok_or_else(|| {
                error(
                    crate::error::catalog::ER_UNKNOWN_ERROR,
                    "window input ordinal overflow",
                )
            })?;
            Ok(Some(row))
        }
    }
    struct Partitions<'a> {
        db: &'a Arc<Database>,
        input: Box<dyn PlanStream + 'a>,
        windows: &'a [crate::planner::PhysicalWindowSpec],
        plan: &'a PhysicalPlan,
        order: Vec<OrderBy>,
        pending: Option<PlanRow>,
        output: std::vec::IntoIter<PlanRow>,
        charge: Option<crate::engine::executor::mem_budget::ScopedCharge>,
        target_bytes: usize,
    }
    impl PlanStream for Partitions<'_> {
        fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
            loop {
                if let Some(row) = self.output.next() {
                    return Ok(Some(row));
                }
                self.output = Vec::new().into_iter();
                self.charge = None;
                let first = match self.pending.take() {
                    Some(row) => row,
                    None => match self.input.next()? {
                        Some(row) => row,
                        None => return Ok(None),
                    },
                };
                let fields = crate::engine::executor::select::eval::sort_fields_for_plan_rows(
                    &self.order,
                    Some(&first),
                );
                let mut key =
                    crate::engine::executor::select::eval::precompute_sort_keys_for_plan_row(
                        &first,
                        &self.order,
                    )?;
                let mut rows = Vec::new();
                let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
                let mut retained_bytes = 0usize;
                let mut row = first;
                loop {
                    // Cover the retained row and its evaluation copy before
                    // collecting another input row. The hard reserve leaves
                    // a clear error for an indivisible oversized partition.
                    let bytes = std::mem::size_of::<PlanRow>()
                        + row.fields.capacity() * std::mem::size_of::<PlanField>()
                        + row
                            .fields
                            .iter()
                            .map(|f| {
                                crate::engine::executor::mem_budget::estimate_value_bytes(&f.value)
                            })
                            .sum::<usize>();
                    charge.add_force(bytes.saturating_mul(2))?;
                    retained_bytes = retained_bytes.saturating_add(bytes.saturating_mul(2));
                    rows.push(row);
                    let Some(next) = self.input.next()? else {
                        break;
                    };
                    let next_key =
                        crate::engine::executor::select::eval::precompute_sort_keys_for_plan_row(
                            &next,
                            &self.order,
                        )?;
                    if crate::engine::executor::sort::compare_sort_keys(&fields, &key, &next_key)
                        != std::cmp::Ordering::Equal
                    {
                        // Amortize window/schema preparation across small,
                        // complete partitions. Never split a SQL partition:
                        // frames, peers and Top-K still see all of its rows.
                        if retained_bytes >= self.target_bytes {
                            self.pending = Some(next);
                            break;
                        }
                        key = next_key;
                    }
                    row = next;
                }
                self.output =
                    execute_window_agg(self.db, rows, self.windows, self.plan)?.into_iter();
                self.charge = Some(charge);
            }
        }
    }
    struct RemoveOrdinal<'a> {
        input: Box<dyn PlanStream + 'a>,
        position: usize,
    }
    impl PlanStream for RemoveOrdinal<'_> {
        fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
            Ok(self.input.next()?.map(|mut row| {
                row.fields.remove(self.position);
                row.schema = PlanRow::empty_schema();
                row
            }))
        }
    }
    let order: Vec<OrderBy> = windows[0]
        .partition_by
        .iter()
        .map(|expr| OrderBy {
            names_bound: false,
            expr: expr.clone(),
            asc: true,
            nulls_first: None,
        })
        .collect();
    let input = Ordinals {
        input,
        ordinal: 0,
        meta: intern_col_meta(ColMeta {
            column: ordinal_name.clone(),
            column_type: crate::types::ColumnType::LongLong,
            ..Default::default()
        }),
    };
    let clustered = crate::engine::executor::select::external_sort::sort_plan_input_stream(
        db.data_dir(),
        Box::new(input),
        &order,
        Some(plan),
    )?;
    let partitions = Partitions {
        db,
        input: clustered,
        windows,
        plan,
        order,
        pending: None,
        output: Vec::new().into_iter(),
        charge: None,
        target_bytes: crate::engine::executor::mem_budget::current_budget()
            .map_or(64 * 1024, |budget| {
                (budget.limit() / 16).clamp(1024, 64 * 1024)
            }),
    };
    let restored = crate::engine::executor::select::external_sort::sort_plan_input_stream(
        db.data_dir(),
        Box::new(partitions),
        &[OrderBy {
            names_bound: false,
            expr: Expr::Identifier(ordinal_name),
            asc: true,
            nulls_first: None,
        }],
        Some(plan),
    )?;
    Ok(Box::new(RemoveOrdinal {
        input: restored,
        position: ordinal_position,
    }))
}

#[cfg(test)]
pub(in crate::engine::executor) static WINDOW_RANK_PREFILTER_REJECTED:
    std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) fn window_rank_prefilter<'a>(
    input: Box<dyn PlanStream + 'a>,
    windows: &'a [crate::planner::PhysicalWindowSpec],
) -> Box<dyn PlanStream + 'a> {
    use crate::engine::executor::dispatch::{compute_window_partitions, RankKind};
    let Some(window) = windows.first().filter(|_| windows.len() == 1) else {
        return input;
    };
    let Some((k, kind)) = window.top_k.zip(RankKind::from_name(&window.name)) else {
        return input;
    };
    // Computed keys must only be evaluated by the final pass.
    if !window
        .partition_by
        .iter()
        .chain(window.order_by.iter().map(|o| &o.expr))
        .all(|e| matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)))
    {
        return input;
    }
    struct Candidates<'a> {
        input: Box<dyn PlanStream + 'a>,
        windows: &'a [crate::planner::PhysicalWindowSpec],
        k: usize,
        kind: RankKind,
        target: usize,
        pending: Option<PlanRow>,
        output: std::vec::IntoIter<PlanRow>,
        charge: Option<crate::engine::executor::mem_budget::ScopedCharge>,
        disabled: bool,
    }
    impl PlanStream for Candidates<'_> {
        fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
            loop {
                if let Some(row) = self.output.next() {
                    return Ok(Some(row));
                }
                self.output = Vec::new().into_iter();
                self.charge = None;
                if self.disabled {
                    return self
                        .pending
                        .take()
                        .map_or_else(|| self.input.next(), |row| Ok(Some(row)));
                }
                let mut rows = Vec::new();
                let mut bytes = 0usize;
                let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
                loop {
                    crate::engine::cancel::check_cancelled()?;
                    let next = match self.pending.take() {
                        Some(row) => Some(row),
                        None => self.input.next()?,
                    };
                    let Some(row) = next else {
                        break;
                    };
                    // Cover the row, projected key copy and partition/index
                    // scratch before buffering. On pressure, pass the original
                    // stream through; no restart or lost input is required.
                    let row_bytes = (estimate_row_bytes(&row) as usize).saturating_mul(3);
                    if !rows.is_empty() && bytes.saturating_add(row_bytes) > self.target {
                        self.pending = Some(row);
                        break;
                    }
                    if charge.add(row_bytes).is_err() {
                        self.pending = Some(row);
                        self.disabled = true;
                        break;
                    }
                    bytes = bytes.saturating_add(row_bytes);
                    rows.push(row);
                }
                if rows.is_empty() {
                    if self.disabled {
                        continue;
                    }
                    return Ok(None);
                }
                if !self.disabled {
                    let columns = rows[0]
                        .fields
                        .iter()
                        .map(|field| Column {
                            source: field.source.clone(),
                            name: field.column.clone(),
                            column_type: field.column_type,
                        })
                        .collect::<Vec<_>>();
                    let projection = window_group_input(&columns, self.windows, &[0]);
                    let values = rows
                        .iter()
                        .map(|row| {
                            projection
                                .positions
                                .iter()
                                .map(|&position| row.fields[position].value.clone())
                                .collect::<Vec<_>>()
                        })
                        .collect::<Vec<_>>();
                    let window = &self.windows[0];
                    let partitions = compute_window_partitions(
                        &projection.columns,
                        &values,
                        &window.partition_by,
                        &window.order_by,
                        Some((self.k, self.kind)),
                    )?;
                    let mut keep = vec![false; rows.len()];
                    for index in partitions.iter().flatten() {
                        keep[*index] = true;
                    }
                    // Stop prefiltering high-cardinality/unselective input;
                    // retaining candidates from this chunk is still exact.
                    self.disabled = keep.iter().filter(|&&v| v).count() * 4 >= rows.len() * 3;
                    let mut index = 0usize;
                    #[cfg(test)]
                    WINDOW_RANK_PREFILTER_REJECTED.fetch_add(
                        keep.iter().filter(|&&value| !value).count(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    rows.retain(|_| {
                        let retain = keep[index];
                        index += 1;
                        retain
                    });
                }
                self.output = rows.into_iter();
                self.charge = Some(charge);
            }
        }
    }
    Box::new(Candidates {
        input,
        windows,
        k,
        kind,
        target: crate::engine::executor::mem_budget::current_budget()
            .map_or(8 * 1024 * 1024, |budget| {
                (budget.limit() / 8).clamp(1024, 8 * 1024 * 1024)
            }),
        pending: None,
        output: Vec::new().into_iter(),
        charge: None,
        disabled: false,
    })
}

pub(in crate::engine::executor::select) fn execute_window_agg(
    db: &Arc<Database>,
    rows: Vec<PlanRow>,
    windows: &[crate::planner::PhysicalWindowSpec],
    plan: &PhysicalPlan,
) -> Result<Vec<PlanRow>, QueryError> {
    use crate::engine::executor::dispatch::{
        compute_window_partitions, evaluate_window_with_partitions,
    };
    if rows.is_empty() {
        return Ok(rows);
    }
    // Release the partition / per-window value materialisation when this
    // operator body returns rather than leaving it on the budget.
    let _materialization_scope = MaterializationChargeScope::enter();
    let columns: Vec<Column> = rows[0]
        .fields
        .iter()
        .map(|f| Column {
            // Plumb the catalog-derived wire metadata from
            // ColMeta.source so window-function result columns
            // expose real flags / length to JDBC.
            source: f.source.clone(),
            name: f.column.clone(),
            column_type: f.column_type,
        })
        .collect();
    // Group windows by (partition_by, order_by) for sort sharing. Windows
    // in the same group reuse a single partition+sort pass.
    let group_members = window_groups(windows)?;
    let group_inputs: Vec<WindowGroupInput> = group_members
        .iter()
        .map(|member_indices| window_group_input(&columns, windows, member_indices))
        .collect();
    // Estimate the in-memory working copy (`value_rows`, a full clone of the
    // input) without building it. A window is a blocking operator, but the
    // *output* reuses the original `rows`; the clone is purely the eval
    // working set. When it would exceed the per-query budget (TPC-DS Q51/Q67:
    // a window over a wide ~75-178 MiB join/rollup result), take the
    // spill path (§4.5 / docs) — sort-cluster the input by partition key to
    // disk and process one partition at a time, so only a single partition's
    // values are resident. At a roomy budget the clone fits and the in-memory
    // path runs unchanged (no regression).
    let est_value_rows_bytes: usize = group_inputs
        .iter()
        .map(|input| estimate_window_group_rows_bytes(&rows, &input.positions))
        .max()
        .unwrap_or(0);
    // The output slots survive every partition pass. Admit them before the
    // optional evaluation copy so concurrent CTE workers cannot both spend
    // the same snapshot of remaining memory.
    let _output_charge = crate::engine::executor::mem_budget::force_charge_scoped(
        rows.len()
            .saturating_mul(windows.len())
            .saturating_mul(std::mem::size_of::<Value>()),
    )?;
    let copy_charge = (|| {
        let mut charge = crate::engine::executor::mem_budget::ScopedCharge::new(0);
        charge.add(est_value_rows_bytes)?;
        Ok::<_, QueryError>(charge)
    })();
    let want_spill = !window_spill_disabled() && copy_charge.is_err();
    let _copy_charge = if want_spill { None } else { Some(copy_charge?) };

    // Top-N pushdown: honoured only for a single ranking window in the
    // in-memory path. `compute_window_partitions` truncates each partition to
    // its `rk <= k` prefix; the surviving row indices are then the only rows
    // emitted (the rest would be dropped by the enclosing `WHERE rk <= k`).
    let top_k = if windows.len() == 1 && !want_spill {
        windows[0].top_k.and_then(|k| {
            crate::engine::executor::dispatch::RankKind::from_name(&windows[0].name)
                .map(|kind| (k, kind))
        })
    } else {
        None
    };
    let mut kept_indices: Option<Vec<usize>> = None;
    let mut peak_partition_rows = 0u64;

    let mut window_values: Vec<Vec<Value>> = vec![Vec::new(); windows.len()];
    if want_spill {
        for (member_indices, group_input) in group_members.iter().zip(&group_inputs) {
            crate::engine::cancel::check_cancelled()?;
            let leader = &windows[member_indices[0]];
            for &wi in member_indices {
                crate::engine::cancel::check_cancelled()?;
                window_values[wi] = vec![Value::Null; rows.len()];
            }
            let peak = window_group_values_spilled(
                db,
                plan,
                WindowRows::Resident(rows.iter()),
                &group_input.columns,
                &group_input.positions,
                leader,
                member_indices,
                windows,
                &mut window_values,
                None,
            )?;
            peak_partition_rows = peak_partition_rows.max(peak);
        }
    } else {
        for (member_indices, group_input) in group_members.iter().zip(&group_inputs) {
            crate::engine::cancel::check_cancelled()?;
            let mut value_rows: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
            for (index, row) in rows.iter().enumerate() {
                if index % 256 == 0 {
                    crate::engine::cancel::check_cancelled()?;
                }
                value_rows.push(
                    group_input
                        .positions
                        .iter()
                        .map(|&pos| row.fields[pos].value.clone())
                        .collect(),
                );
            }
            let value_rows_bytes = value_rows.iter().fold(0usize, |acc, row| {
                acc.saturating_add(crate::engine::executor::mem_budget::estimate_row_bytes(row))
            });
            debug_assert!(value_rows_bytes <= est_value_rows_bytes);
            // Pick the first window's keys; all windows in this group share them.
            let leader = &windows[member_indices[0]];
            let partitions = compute_window_partitions(
                &group_input.columns,
                &value_rows,
                &leader.partition_by,
                &leader.order_by,
                top_k,
            )?;
            peak_partition_rows =
                peak_partition_rows.max(partitions.iter().map(Vec::len).max().unwrap_or(0) as u64);
            if top_k.is_some() {
                // Single-window group (top_k only set when windows.len()==1):
                // the kept rows are exactly the (truncated) partition members.
                kept_indices = Some(partitions.iter().flatten().copied().collect());
            }
            for &w_idx in member_indices {
                crate::engine::cancel::check_cancelled()?;
                let w = &windows[w_idx];
                let synth_expr = Expr::WindowFunction {
                    name: w.name.clone(),
                    args: w.args.clone(),
                    spec: Box::new(crate::parser::WindowSpec {
                        partition_by: w.partition_by.clone(),
                        order_by: w.order_by.clone(),
                        frame: w.frame.clone(),
                        inherits: None,
                        modifier: w.modifier,
                        direct_reference: false,
                    }),
                };
                let values = evaluate_window_with_partitions(
                    &synth_expr,
                    &partitions,
                    &group_input.columns,
                    &value_rows,
                )?;
                let values_bytes = values.iter().fold(0usize, |acc, value| {
                    acc.saturating_add(crate::engine::executor::mem_budget::estimate_value_bytes(
                        value,
                    ))
                });
                let inline_bytes = values
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Value>());
                if values_bytes > inline_bytes {
                    MATERIALIZATION_CHARGE_STACK.with(|stack| {
                        stack
                            .borrow_mut()
                            .last_mut()
                            .expect("window scope")
                            .add(values_bytes - inline_bytes)
                    })?;
                }
                window_values[w_idx] = values;
            }
        }
    }
    // Append window result columns to each PlanRow. We call
    // `push_field` (not the bare `fields.push`) so the lookup cache
    // gets reset; otherwise a previously-built schema lookup would not
    // know about the new window output column.
    let output_metas: Vec<_> = windows
        .iter()
        .map(|w| {
            intern_col_meta(ColMeta {
                invisible: false,
                table: String::new(),
                alias: None,
                column: w.output_alias.clone(),
                column_type: w.output_type,
                source: w.output_source.as_ref().clone(),
            })
        })
        .collect();
    if let Some(kept) = kept_indices {
        // Top-N pushdown: emit only the surviving rows, in original input
        // order (the enclosing query's ORDER BY re-sorts downstream).
        let mut mask = vec![false; rows.len()];
        for &i in &kept {
            crate::engine::cancel::check_cancelled()?;
            mask[i] = true;
        }
        let mut out = Vec::with_capacity(kept.len());
        for (row_idx, mut row) in rows.into_iter().enumerate() {
            crate::engine::cancel::check_cancelled()?;
            if !mask[row_idx] {
                continue;
            }
            for (w_idx, meta) in output_metas.iter().enumerate() {
                crate::engine::cancel::check_cancelled()?;
                row.push_field(PlanField {
                    meta: meta.clone(),
                    value: std::mem::replace(&mut window_values[w_idx][row_idx], Value::Null),
                });
            }
            out.push(row);
        }
        crate::engine::executor::select::analyze_stats::add_window_runtime(
            plan,
            if want_spill {
                "partition_spool"
            } else {
                "range_state"
            },
            peak_partition_rows,
        );
        return Ok(out);
    }
    let mut out = rows;
    for (w_idx, meta) in output_metas.iter().enumerate() {
        crate::engine::cancel::check_cancelled()?;
        for (row_idx, row) in out.iter_mut().enumerate() {
            crate::engine::cancel::check_cancelled()?;
            row.push_field(PlanField {
                meta: meta.clone(),
                value: std::mem::replace(&mut window_values[w_idx][row_idx], Value::Null),
            });
        }
    }
    crate::engine::executor::select::analyze_stats::add_window_runtime(
        plan,
        if want_spill {
            "partition_spool"
        } else {
            "range_state"
        },
        peak_partition_rows,
    );
    Ok(out)
}

fn plan_partition_key(
    row: &PlanRow,
    partition_by: &[Expr],
    collations: &[Option<u16>],
) -> Result<Vec<crate::engine::expr::ValueKey>, QueryError> {
    partition_by
        .iter()
        .zip(collations)
        .map(|(expr, collation)| {
            let value = eval_plan_expr(expr, row)?;
            Ok(crate::engine::expr::ValueKey::from_with_collation(
                &value, *collation,
            ))
        })
        .collect()
}

/// LIMIT-aware window evaluation. The child keeps its original row order, so
/// the requested output ordinals are known before window work begins. For
/// each shared window specification we retain only the complete partitions
/// containing those ordinals, evaluate them with the canonical frame engine,
/// and scatter just the requested results. Unbounded-following remains exact
/// because a selected partition is retained in full; unrelated partitions
/// never allocate result slots.
pub(super) fn execute_window_agg_limited(
    db: &Arc<Database>,
    txn: TxnView,
    input: &PhysicalPlan,
    windows: &[crate::planner::PhysicalWindowSpec],
    limit: usize,
    offset: usize,
) -> Result<Vec<PlanRow>, QueryError> {
    use crate::engine::executor::dispatch::{
        compute_window_partitions, evaluate_window_with_partitions,
    };
    use crate::engine::expr::ValueKey;

    if limit == 0 {
        return Ok(Vec::new());
    }
    let requested_end = offset.saturating_add(limit);
    let mut stream = execute_plan_stream(db, txn, input)?;
    // The caller caps `requested_end` at 4096. Keep this small prefix until
    // every requested row's partition key is known; rows before OFFSET may
    // belong to one of those partitions and therefore cannot be discarded
    // before the last requested key has been observed.
    let mut prefix = Vec::with_capacity(requested_end);
    while prefix.len() < requested_end {
        let Some(row) = stream.next()? else {
            break;
        };
        prefix.push(row);
    }
    if offset >= prefix.len() {
        return Ok(Vec::new());
    }
    let end = requested_end.min(prefix.len());
    let target_indices: Vec<usize> = (offset..end).collect();
    let target_position: hashbrown::HashMap<usize, usize, ahash::RandomState> = target_indices
        .iter()
        .copied()
        .enumerate()
        .map(|(position, index)| (index, position))
        .collect();
    let columns: Vec<Column> = prefix[0]
        .fields
        .iter()
        .map(|field| Column {
            source: field.source.clone(),
            name: field.column.clone(),
            column_type: field.column_type,
        })
        .collect();

    let group_members = window_groups(windows)?;

    struct LimitedWindowGroup {
        member_indices: Vec<usize>,
        input: WindowGroupInput,
        collations: Vec<Option<u16>>,
        wanted: hashbrown::HashSet<Vec<ValueKey>, ahash::RandomState>,
        rows: Vec<Vec<Value>>,
        original_indices: Vec<usize>,
    }

    let mut groups = Vec::with_capacity(group_members.len());
    for member_indices in group_members {
        crate::engine::cancel::check_cancelled()?;
        let group_input = window_group_input(&columns, windows, &member_indices);
        let leader = &windows[member_indices[0]];
        let mut wanted: hashbrown::HashSet<Vec<ValueKey>, ahash::RandomState> =
            hashbrown::HashSet::with_hasher(ahash::RandomState::new());
        let collations = crate::engine::executor::dispatch::window_partition_collations(
            &group_input.columns,
            &leader.partition_by,
        );
        for &index in &target_indices {
            crate::engine::cancel::check_cancelled()?;
            let key = plan_partition_key(&prefix[index], &leader.partition_by, &collations)?;
            wanted.insert(key);
        }
        groups.push(LimitedWindowGroup {
            member_indices,
            input: group_input,
            collations,
            wanted,
            rows: Vec::new(),
            original_indices: Vec::new(),
        });
    }

    let mut target_values = vec![vec![Value::Null; target_indices.len()]; windows.len()];
    let mut memory = crate::engine::executor::mem_budget::ScopedCharge::new(0);
    let mut original_index = 0usize;
    let mut consume = |row: &PlanRow, original_index: usize| -> Result<(), QueryError> {
        for group in &mut groups {
            crate::engine::cancel::check_cancelled()?;
            let leader = &windows[group.member_indices[0]];
            let key = plan_partition_key(row, &leader.partition_by, &group.collations)?;
            if !group.wanted.contains(&key) {
                continue;
            }
            let bytes = group
                .input
                .positions
                .iter()
                .map(|&position| {
                    crate::engine::executor::mem_budget::estimate_value_bytes(
                        &row.fields[position].value,
                    )
                })
                .sum::<usize>()
                .saturating_add(std::mem::size_of::<Vec<Value>>())
                .saturating_add(std::mem::size_of::<usize>());
            memory.add(bytes)?;
            group.rows.push(
                group
                    .input
                    .positions
                    .iter()
                    .map(|&position| row.fields[position].value.clone())
                    .collect(),
            );
            group.original_indices.push(original_index);
        }
        Ok(())
    };
    for row in &prefix {
        crate::engine::cancel::check_cancelled()?;
        consume(row, original_index)?;
        original_index += 1;
    }
    while let Some(row) = stream.next()? {
        consume(&row, original_index)?;
        original_index += 1;
    }
    for group in &groups {
        crate::engine::cancel::check_cancelled()?;
        let member_indices = &group.member_indices;
        let leader = &windows[member_indices[0]];
        let partitions = compute_window_partitions(
            &group.input.columns,
            &group.rows,
            &leader.partition_by,
            &leader.order_by,
            None,
        )?;
        for &window_index in member_indices {
            crate::engine::cancel::check_cancelled()?;
            let window = &windows[window_index];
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
            let values = evaluate_window_with_partitions(
                &expression,
                &partitions,
                &group.input.columns,
                &group.rows,
            )?;
            for (subset_index, original_index) in group.original_indices.iter().copied().enumerate()
            {
                if let Some(&target) = target_position.get(&original_index) {
                    target_values[window_index][target] = values[subset_index].clone();
                }
            }
        }
    }

    let metas: Vec<ColMetaRef> = windows
        .iter()
        .map(|window| {
            intern_col_meta(ColMeta {
                invisible: false,
                table: String::new(),
                alias: None,
                column: window.output_alias.clone(),
                column_type: window.output_type,
                source: window.output_source.as_ref().clone(),
            })
        })
        .collect();
    let mut output = Vec::with_capacity(target_indices.len());
    for (position, mut row) in prefix
        .into_iter()
        .skip(offset)
        .take(end.saturating_sub(offset))
        .enumerate()
    {
        for (window_index, meta) in metas.iter().cloned().enumerate() {
            crate::engine::cancel::check_cancelled()?;
            row.push_field(PlanField {
                meta,
                value: target_values[window_index][position].clone(),
            });
        }
        output.push(row);
    }
    Ok(output)
}

pub(in crate::engine::executor::select) fn window_spill_disabled() -> bool {
    crate::util::env::var("WB_WINDOW_SPILL_DISABLE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on"))
        .unwrap_or(false)
}

pub(in crate::engine::executor::select) struct WindowGroupInput {
    pub(in crate::engine::executor::select) columns: Vec<Column>,
    pub(in crate::engine::executor::select) positions: Vec<usize>,
}

pub(in crate::engine::executor::select) fn window_group_input(
    columns: &[Column],
    windows: &[crate::planner::PhysicalWindowSpec],
    member_indices: &[usize],
) -> WindowGroupInput {
    let mut needed = std::collections::HashSet::new();
    for &wi in member_indices {
        needed.extend(crate::planner::window_referenced_columns(
            &windows[wi].partition_by,
            &windows[wi].order_by,
            &windows[wi].args,
        ));
    }
    if needed.is_empty() {
        return WindowGroupInput {
            columns: Vec::new(),
            positions: Vec::new(),
        };
    }
    let mut positions: Vec<usize> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, column) in columns.iter().enumerate() {
        let lower = column.name.to_ascii_lowercase();
        if needed.contains(&lower) && seen.insert(lower) {
            positions.push(i);
        }
    }
    if positions.len() == columns.len() {
        return WindowGroupInput {
            columns: columns.to_vec(),
            positions: (0..columns.len()).collect(),
        };
    }
    WindowGroupInput {
        columns: positions.iter().map(|&i| columns[i].clone()).collect(),
        positions,
    }
}

pub(super) fn estimate_window_group_rows_bytes(rows: &[PlanRow], positions: &[usize]) -> usize {
    rows.iter()
        .map(|r| {
            positions
                .iter()
                .filter_map(|&pos| r.fields.get(pos))
                .map(|f| crate::engine::executor::mem_budget::estimate_value_bytes(&f.value))
                .sum::<usize>()
                .saturating_add(std::mem::size_of::<Vec<Value>>())
        })
        .sum()
}

pub(in crate::engine::executor::select) enum WindowRows<'a> {
    Resident(std::slice::Iter<'a, PlanRow>),
    Spilled(Box<crate::engine::executor::row_spool::RowSpoolReader>),
}

impl WindowRows<'_> {
    pub(in crate::engine::executor::select) fn next_projected<T>(
        &mut self,
        positions: &[usize],
        extra_slots: usize,
        mut project: impl FnMut(usize, Value) -> T,
    ) -> Result<Option<Vec<T>>, QueryError> {
        crate::engine::cancel::check_cancelled()?;
        let capacity = positions.len() + extra_slots;
        let mut fields;
        match self {
            Self::Resident(rows) => {
                let Some(row) = rows.next() else {
                    return Ok(None);
                };
                fields = Vec::with_capacity(capacity);
                fields.extend(
                    positions
                        .iter()
                        .enumerate()
                        .map(|(i, &p)| project(i, row.fields[p].value.clone())),
                );
            }
            Self::Spilled(reader) => {
                let Some(mut row) = reader.next()? else {
                    return Ok(None);
                };
                fields = Vec::with_capacity(capacity);
                fields.extend(
                    positions.iter().enumerate().map(|(i, &p)| {
                        project(i, std::mem::replace(&mut row.values[p], Value::Null))
                    }),
                );
            }
        }
        Ok(Some(fields))
    }
}

/// Project one window group's inputs and scatter its results by original
/// ordinal. Cluster direct partition keys with an external sort. Computed
/// partition keys stay with the canonical evaluator to avoid replay.
#[allow(clippy::too_many_arguments)]
pub(in crate::engine::executor::select) fn window_group_values_spilled(
    db: &Arc<Database>,
    plan: &PhysicalPlan,
    mut rows: WindowRows<'_>,
    columns: &[Column],
    positions: &[usize],
    leader: &crate::planner::PhysicalWindowSpec,
    member_indices: &[usize],
    windows: &[crate::planner::PhysicalWindowSpec],
    window_values: &mut [Vec<Value>],
    mut output_charge: Option<&mut crate::engine::executor::mem_budget::ScopedCharge>,
) -> Result<u64, QueryError> {
    use crate::engine::executor::dispatch::{
        compute_window_partitions, evaluate_window_with_partitions, window_partition_collations,
    };
    use crate::engine::executor::{mem_budget::ScopedCharge, memory_footprint::AllocatedBytes};
    use crate::engine::expr::ValueKey;
    let row_count = window_values[member_indices[0]].len();
    let mut evaluate = |part_values: &[Vec<Value>],
                        orig_idx: Option<&[usize]>|
     -> Result<u64, QueryError> {
        if part_values.is_empty() {
            return Ok(0);
        }
        let partitions = compute_window_partitions(
            columns,
            part_values,
            &leader.partition_by,
            &leader.order_by,
            None,
        )?;
        for &wi in member_indices {
            crate::engine::cancel::check_cancelled()?;
            let w = &windows[wi];
            let synth = Expr::WindowFunction {
                name: w.name.clone(),
                args: w.args.clone(),
                spec: Box::new(crate::parser::WindowSpec {
                    partition_by: w.partition_by.clone(),
                    order_by: w.order_by.clone(),
                    frame: w.frame.clone(),
                    inherits: None,
                    modifier: w.modifier,
                    direct_reference: false,
                }),
            };
            let vals = evaluate_window_with_partitions(&synth, &partitions, columns, part_values)?;
            for (pos, val) in vals.into_iter().enumerate() {
                crate::engine::cancel::check_cancelled()?;
                let bytes = val.allocated_bytes();
                if bytes != 0 {
                    if let Some(charge) = output_charge.as_deref_mut() {
                        charge.add_force(bytes)?;
                    } else {
                        charge_transient_materialization(bytes)?;
                    }
                }
                window_values[wi][orig_idx.map_or(pos, |indices| indices[pos])] = val;
            }
        }
        Ok(partitions.iter().map(Vec::len).max().unwrap_or_default() as u64)
    };

    // Computed partition expressions can be volatile. Keep projected values
    // in input order and evaluate each key once. No sort rows or ordinals
    // are needed for this pass.
    let cluster = &leader.partition_by;
    let mut memory = ScopedCharge::tracked();
    let mut buf = Vec::new();
    if cluster.is_empty()
        || !cluster
            .iter()
            .all(|e| matches!(e, Expr::Identifier(_) | Expr::CompoundIdentifier(_)))
    {
        while let Some(values) = rows.next_projected(positions, 0, |_, value| value)? {
            let bytes = values.allocated_bytes();
            memory.push_owned(&mut buf, values, bytes)?;
        }
        return evaluate(&buf, None);
    }

    // Lite schema = referenced columns (kept under their real names so the
    // window expressions resolve identically) + a trailing row-index column.
    let mut idx_name = "__wb_win_row_idx".to_string();
    while columns
        .iter()
        .any(|c| c.name.eq_ignore_ascii_case(&idx_name))
    {
        idx_name.push('_');
    }
    let mut lite_columns: Vec<Column> = columns.to_vec();
    lite_columns.push(Column {
        source: Default::default(),
        name: idx_name.clone(),
        column_type: crate::types::ColumnType::LongLong,
    });

    struct WindowLiteInput<'a> {
        rows: WindowRows<'a>,
        positions: &'a [usize],
        metas: Vec<ColMetaRef>,
        ordinal: usize,
    }
    impl PlanStream for WindowLiteInput<'_> {
        fn next(&mut self) -> Result<Option<PlanRow>, QueryError> {
            let Some(mut fields) =
                self.rows
                    .next_projected(self.positions, 1, |i, value| PlanField {
                        meta: self.metas[i].clone(),
                        value,
                    })?
            else {
                return Ok(None);
            };
            fields.push(PlanField {
                meta: self.metas[self.positions.len()].clone(),
                value: Value::Int(self.ordinal as i64),
            });
            self.ordinal += 1;
            Ok(Some(PlanRow::from_fields(fields)))
        }
    }
    let input = WindowLiteInput {
        rows,
        positions,
        metas: lite_columns
            .iter()
            .map(|column| {
                intern_col_meta(ColMeta {
                    column: column.name.clone(),
                    column_type: column.column_type,
                    source: column.source.clone(),
                    ..Default::default()
                })
            })
            .collect(),
        ordinal: 0,
    };

    // Preserve input order within each partition for stable ties.
    let mut order_by: Vec<OrderBy> = cluster
        .iter()
        .map(|e| OrderBy {
            names_bound: false,
            expr: e.clone(),
            asc: true,
            nulls_first: None,
        })
        .collect();
    order_by.push(OrderBy {
        names_bound: false,
        expr: Expr::Identifier(idx_name),
        asc: true,
        nulls_first: None,
    });
    let mut stream = crate::engine::executor::select::external_sort::sort_plan_input_stream(
        db.data_dir(),
        Box::new(input),
        &order_by,
        Some(plan),
    )?;
    let mut buf_key: Option<Vec<ValueKey>> = None;
    let mut indices = Vec::new();
    let collations = window_partition_collations(columns, cluster);
    let mut peak = 0;
    while let Some(mut lite_row) = stream.next()? {
        crate::engine::cancel::check_cancelled()?;
        let pkey = plan_partition_key(&lite_row, cluster, &collations)?;
        if buf_key.as_ref() != Some(&pkey) {
            peak = peak.max(evaluate(&buf, Some(&indices))?);
            buf.clear();
            indices.clear();
            // Reuse the two slot arrays, releasing the previous key and payloads.
            let retained = buf.capacity() * std::mem::size_of::<Vec<Value>>()
                + indices.capacity() * std::mem::size_of::<usize>();
            memory.release_bytes(memory.charged().saturating_sub(retained));
            memory.add_force(pkey.allocated_bytes())?;
            buf_key = Some(pkey);
        }
        let index = match lite_row.fields.pop().map(|field| field.value) {
            Some(Value::Int(index)) if (0..row_count as i64).contains(&index) => index as usize,
            _ => {
                return Err(error(
                    crate::error::catalog::ER_UNKNOWN_ERROR,
                    "invalid window row ordinal",
                ))
            }
        };
        memory.push_owned(&mut indices, index, 0)?;
        let values: Vec<_> = lite_row
            .fields
            .into_iter()
            .map(|field| field.value)
            .collect();
        let bytes = values.allocated_bytes();
        memory.push_owned(&mut buf, values, bytes)?;
    }
    Ok(peak.max(evaluate(&buf, Some(&indices))?))
}

// ============================================================
// Phase B #B3: pull-model adapters.
//
// `PlanStream` is a thin row-at-a-time interface over a physical
// plan. The first pass keeps the existing `execute_plan_rows`
// (collection-mode) intact and wraps its output in
// `MaterializedStream`. As true streaming sources land (e.g., a
// SeqScan that walks `scan_rows_limited` lazily), individual
// adapters can swap in without reshaping the consumer side.
// ============================================================
