//! Keep only predicate columns, ordering keys and a physical address in
//! the blocking sort. Restore the scan's original projection in key order.
use super::*;

pub(super) fn build<'a>(
    db: &'a Arc<Database>,
    txn: TxnView,
    plan: &'a PhysicalPlan,
    input: &'a PhysicalPlan,
    keys: &TopNKeyPlan,
    k: usize,
) -> Result<Option<VecBatchInput<'a>>, QueryError> {
    let (table, filter, projected, estimated_rows, runtime_filters) = match input {
        PhysicalPlan::SeqScan {
            table,
            filter,
            projected_columns,
            estimated_rows,
            runtime_filters,
            ..
        }
        | PhysicalPlan::ZoneMapScan {
            table,
            filter,
            projected_columns,
            estimated_rows,
            runtime_filters,
            ..
        } => (
            table,
            filter,
            projected_columns,
            *estimated_rows,
            runtime_filters,
        ),
        _ => return Ok(None),
    };
    // Random heap reads only pay for small windows with substantial column
    // savings. Dirty reads cannot guarantee a stable version across passes.
    if k == 0
        || k > 256
        || estimated_rows < k as f64 * 16.0
        || txn.dirty_read
        || table.schema.is_partitioned()
        || table.schema.system
        || table
            .schema
            .columns
            .iter()
            .any(|c| c.generated_expr.is_some() && !c.generated_stored)
        || table.schema.id == 0
        || table.sample.is_some()
        || table.system_time.is_some()
        || !runtime_filters.is_empty()
        || crate::storage::rowid::query_column_index(&table.schema).is_some()
    {
        return Ok(None);
    }
    let output = scan_projection_columns(table, projected.as_deref().map(Vec::as_slice));
    if output.len() != keys.template.len() {
        return Ok(None);
    }
    let mut needed = std::collections::BTreeSet::new();
    for source in &keys.sources {
        let TopNKeySource::Column(slot) = source else {
            return Ok(None);
        };
        needed.insert(output[*slot]);
    }
    if let Some(expr) = filter {
        if !super::super::plan::collect_table_column_refs(expr, &table.schema, &mut needed) {
            return Ok(None);
        }
    }
    if (needed.len() + 1) * 2 > output.len() {
        return Ok(None);
    }
    let narrow: Vec<_> = needed.into_iter().collect();
    let mut sources = keys.sources.clone();
    for source in &mut sources {
        if let TopNKeySource::Column(slot) = source {
            *slot = narrow
                .binary_search(&output[*slot])
                .expect("included sort key");
        }
    }
    let predicate = if let Some(expr) = filter {
        let schema = build_scan_batch_schema(table, &narrow);
        let Some(program) = expr_batch::BatchExprProgram::compile(expr, &schema)? else {
            return Ok(None);
        };
        Some(program)
    } else {
        None
    };
    let scan = compile_with_analysis(input, || {
        let tasks = build_batch_scan_tasks(
            db,
            txn,
            table,
            filter.as_ref(),
            matches!(input, PhysicalPlan::ZoneMapScan { .. }),
            None,
        )?;
        let mut scan = StorageBatchStream::new(
            db,
            txn,
            table,
            Some(&narrow),
            tasks.items,
            scan_morsel_pages(false),
        )?;
        scan.append_row_id(tasks.charge);
        let schema = scan.schema().clone();
        let mut stream: Box<dyn BatchOperator + 'a> = Box::new(scan);
        if let Some(program) = predicate {
            stream = Box::new(FilterBatchStream {
                upstream: stream,
                program,
                schema: schema.clone(),
                properties: BatchProperties::UNORDERED_SINGLE,
                analyze_plan: Some(input),
                analyze_recorded: false,
            });
        }
        Ok(NativeCompileOutcome::Native(VecBatchInput {
            stream,
            template: schema.fields().iter().map(batch_field_template).collect(),
        }))
    })?
    .expect("native scan");
    // A lookup can reject arbitrary candidates. Keep the complete
    // ordered address stream (including spill runs) for a Sort driver.
    // Only a real TopK is allowed to discard the tail.
    let full_order = matches!(plan, PhysicalPlan::Sort { .. });
    let compact = full_order && crate::engine::executor::sort::key_encode::sort_key_encode_enabled()
        && sources.iter().all(|source| matches!(source, TopNKeySource::Column(i)
            if matches!(scan.template[*i].column_type, ColumnType::Date | ColumnType::DateTime | ColumnType::Timestamp
                    | ColumnType::Tiny | ColumnType::Short | ColumnType::MediumInt | ColumnType::Long | ColumnType::LongLong)));
    let ordered: Box<dyn BatchOperator + 'a> = if compact {
        super::compact_sort_window::ordered_driver(db, plan, scan, keys, sources, k)
    } else if full_order {
        let fields = keys
            .specs
            .iter()
            .zip(&keys.collations)
            .map(
                |(spec, collation)| crate::engine::executor::sort::SortField {
                    ascending: spec.ascending,
                    nulls_first: spec.nulls_first,
                    collation_id: *collation,
                },
            )
            .collect();
        let columns = sources
            .into_iter()
            .map(|source| {
                let TopNKeySource::Column(slot) = source else {
                    unreachable!("only direct keys admitted")
                };
                vec_sort::SortKeySource::Column(slot)
            })
            .collect();
        let schema = scan.stream.schema().clone();
        Box::new(vec_sort::ExternalSortBatchOperator::new(
            Some(plan),
            scan.stream,
            schema,
            keys.properties.clone(),
            columns,
            fields,
            db.data_dir(),
        ))
    } else {
        Box::new(TopNBatchOperator {
            data_dir: db.data_dir().to_path_buf(),
            external_output: None,
            schema: scan.stream.schema().clone(),
            upstream: scan.stream,
            properties: BatchProperties::default(),
            sources,
            row_major_keys: false,
            specs: keys.specs.clone(),
            collations: keys.collations.clone(),
            parallel_workers: 1,
            k,
            offset: 0,
            output: None,
            reservation: None,
            exact_rand_index_top_one: None,
            spatial_knn: None,
        })
    };
    Ok(Some(VecBatchInput {
        stream: Box::new(Fetch {
            db,
            txn,
            plan,
            table,
            output,
            ordered,
            pending: None,
            batch_rows: k,
            properties: keys.properties.clone(),
            schema: template_to_batch_schema(&keys.template),
        }),
        template: keys.template.clone(),
    }))
}

struct Fetch<'a> {
    db: &'a Arc<Database>,
    txn: TxnView,
    plan: &'a PhysicalPlan,
    table: &'a crate::planner::PlanTable,
    output: Vec<usize>,
    ordered: Box<dyn BatchOperator + 'a>,
    pending: Option<(Batch, usize)>,
    batch_rows: usize,
    properties: BatchProperties,
    schema: Arc<BatchSchema>,
}

impl BatchOperator for Fetch<'_> {
    fn schema(&self) -> &Arc<BatchSchema> {
        &self.schema
    }
    fn properties(&self) -> BatchProperties {
        self.properties.clone()
    }

    fn next_batch(&mut self) -> Result<Option<Batch>, QueryError> {
        let (batch, start) = match self.pending.take() {
            Some(pending) => pending,
            None => loop {
                match self.ordered.next_batch()? {
                    Some(batch) if batch.visible_rows() != 0 => break (batch, 0),
                    Some(_) => continue,
                    None => return Ok(None),
                }
            },
        };
        let remaining = batch.visible_rows() - start;
        let count = remaining.min(self.batch_rows);
        let ids = batch.columns().last().expect("row address lane");
        let mut charge = mem_budget::ScopedCharge::new(0);
        let mut output = ScanBatchBuilder::new(self.schema.clone(), count);
        for row in batch.visible_indices().skip(start).take(count) {
            crate::engine::cancel::check_cancelled()?;
            let Value::Int(address) = ids.try_value_at(row)? else {
                return Err(
                    crate::error::catalog::ER_INTERNAL_ERROR.error("invalid sort heap row address")
                );
            };
            let (_, id) = crate::storage::rowid::decode(address as u64);
            let schema = &self.table.schema;
            let values = self
                .db
                .read_row_columns_at(schema.id, schema, id, self.txn, &self.output)?
                .ok_or_else(|| {
                    crate::error::catalog::ER_INTERNAL_ERROR
                        .error("sorted row missing from statement snapshot")
                })?;
            charge.add_force(mem_budget::estimate_row_bytes(&values))?;
            for (column, value) in output.columns.iter_mut().zip(&values) {
                column.push(value);
            }
            output.finish_row()?;
        }
        if count < remaining {
            self.pending = Some((batch, start + count));
        }
        // If many probes miss, amortize subsequent pulls while keeping
        // the same upper bound as a standalone late-fetch window.
        self.batch_rows = (self.batch_rows * 2).min(256);
        analyze_stats::add_deferred_sort_rows(self.plan, count as u64);
        let batch = output.finish()?.pop().expect("one batch per fetch window");
        Ok(Some(batch.with_memory_charge(charge)?))
    }
}
