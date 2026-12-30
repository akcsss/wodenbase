//! Physical inputs for ordinary JOIN evaluation with row provenance.
//! The caller supplies each alias's view and owns all lock/write decisions.
use super::mem_budget::ScopedCharge;
use crate::parser::{Select, TableRef};
use crate::planner::join_access::{self, Bounds, Lookup, Plan, Source};
use crate::storage::{
    Database, DmlRowRef, DmlStoredRow, IndexKey, IndexSchema, TableSchema, TxnView,
};
use crate::types::QueryError;

pub(super) fn select_plan(
    db: &Database,
    stmt: &Select,
    literal: Option<&crate::engine::api::CteResult>,
) -> Result<Option<Plan>, QueryError> {
    if stmt.from.len() != 1
        || stmt.joins.is_empty()
        || (stmt.derived.is_some() && literal.is_none())
        || literal.is_some_and(|l| l.spill.is_some())
        || stmt.joins.iter().any(|j| j.derived.is_some())
    {
        return Ok(None);
    }
    let mut tables = Vec::new();
    for r in stmt
        .from
        .iter()
        .skip(usize::from(literal.is_some()))
        .chain(stmt.joins.iter().map(|j| &j.table))
    {
        if super::cte::lookup_cte(&r.name).is_some() || r.has_table_function() {
            return Ok(None);
        }
        tables.push((r, db.table(&r.name)?));
    }
    let sources = tables
        .iter()
        .map(|(r, t)| Source {
            alias: r.alias.as_deref().unwrap_or(&t.name),
            reference: Some(r),
            hints: &stmt.query_hints,
            table: t,
        })
        .collect::<Vec<_>>();
    let rows = literal.map(|rows| join_access::Literals {
        alias: alias(&stmt.from[0]),
        rows,
    });
    Plan::build(
        &sources,
        &stmt.joins,
        stmt.selection.as_ref(),
        rows.as_ref(),
    )
    .map(Some)
}

fn alias(r: &TableRef) -> &str {
    r.alias
        .as_deref()
        .unwrap_or_else(|| r.name.rsplit('.').next().unwrap_or(&r.name))
}

// No key obtained from a row can survive a lock wait. The plan with
// statement constants is reusable, the per-pass sets below are not.
pub(super) struct Pass<'a> {
    inputs: Vec<Option<Reader<'a>>>,
}

#[derive(Clone, Copy)]
pub(super) enum Purpose {
    Lock,
    Write,
}

struct Reader<'a> {
    purpose: Purpose,
    lookup: &'a Lookup,
    keys: Vec<IndexKey>,
    memory: ScopedCharge,
    fallback: bool,
}

impl<'a> Pass<'a> {
    pub fn new(plan: Option<&'a Plan>, purpose: Purpose) -> Self {
        let inputs = plan
            .into_iter()
            .flat_map(|p| &p.inputs)
            .map(|p| {
                p.as_ref().map(|lookup| Reader {
                    purpose,
                    lookup,
                    keys: Vec::new(),
                    memory: ScopedCharge::new(0),
                    fallback: false,
                })
            })
            .collect();
        Self { inputs }
    }

    fn index<'t>(
        &self,
        slot: usize,
        table: &'t TableSchema,
        txn: TxnView,
    ) -> Option<&'t IndexSchema> {
        let reader = self.inputs.get(slot)?.as_ref()?;
        if reader.fallback {
            return None;
        }
        table
            .iter_queryable_indexes()
            .find(|i| i.name == reader.lookup.index && txn.snapshot_scn >= i.readable_from_scn)
    }

    pub fn can_project(&self, slot: usize, table: &TableSchema, txn: TxnView) -> bool {
        self.index(slot, table, txn).is_some_and(|i| i.primary)
            && !self
                .inputs
                .iter()
                .flatten()
                .any(|r| matches!(&r.lookup.bounds,Bounds::FromRow(d) if d.source==slot))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn read(
        &mut self,
        db: &Database,
        slot: usize,
        name: &str,
        table: &TableSchema,
        txn: TxnView,
        projection: Option<&[usize]>,
        mut emit: impl FnMut(DmlStoredRow) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let Some(index) = self.index(slot, table, txn) else {
            // A snapshot older than the chosen index cannot use it or
            // bound the memory needed for downstream dependencies.
            for reader in self.inputs.iter_mut().flatten() {
                if matches!(&reader.lookup.bounds,Bounds::FromRow(d) if d.source==slot) {
                    reader.fallback = true;
                }
            }
            return db.scan_rows_ordered_streaming_owned(name, txn, emit);
        };
        let (head, tail) = self.inputs.split_at_mut(slot + 1);
        let reader = head[slot].as_mut().unwrap();
        reader.visit(db, table, index, txn, projection, |row| {
            for next in tail.iter_mut().flatten() {
                if let Bounds::FromRow(driver) = &next.lookup.bounds {
                    if driver.source != slot || next.fallback {
                        continue;
                    }
                    let mut key = driver.template.clone();
                    for &(pos, column, target) in &driver.parts {
                        let value = &row.values[column];
                        let Some(part) = join_access::equality_part(value, target) else {
                            next.fallback = true;
                            break;
                        };
                        key.0[pos] = part;
                    }
                    if !key.contains_null() {
                        let bytes = key.heap_capacity_bytes();
                        next.memory.push_owned(&mut next.keys, key, bytes)?;
                    }
                }
            }
            emit(row)
        })
    }
}

impl Reader<'_> {
    fn visit(
        &mut self,
        db: &Database,
        table: &TableSchema,
        index: &IndexSchema,
        txn: TxnView,
        projection: Option<&[usize]>,
        mut emit: impl FnMut(DmlStoredRow) -> Result<(), QueryError>,
    ) -> Result<(), QueryError> {
        let keys = match &self.lookup.bounds {
            Bounds::Keys(keys) => keys.as_slice(),
            Bounds::FromRow(_) => {
                self.keys.sort_unstable();
                self.keys.dedup();
                &self.keys
            }
            Bounds::Range(..) => &[],
        };
        let mut memory = self.memory.sibling();
        let mut ids = match &self.lookup.bounds {
            Bounds::Range(low, high) => db.range_index_bounds_visible(
                table,
                index,
                Some(low.clone()),
                Some(high.clone()),
                txn,
            )?,
            _ => {
                let mut ids = Vec::new();
                for key in keys {
                    crate::engine::cancel::check_cancelled()?;
                    let hits = if key.0.len() == index.columns.len() {
                        db.lookup_index_visible(table, index, key.clone(), txn)?
                    } else {
                        db.prefix_index_visible(table, index, key.clone(), txn)?
                    };
                    if keys.len() == 1 {
                        ids = hits;
                        break;
                    }
                    for id in hits {
                        memory.push_owned(&mut ids, id, 0)?;
                    }
                }
                ids
            }
        };
        memory.cover(ids.capacity() * std::mem::size_of::<crate::storage::RowId>())?;
        // An old and a new index key can name the same physical row.
        // Restore heap order, including for multi-writes choosing the
        // first matching source, and read its visible version only once.
        ids.sort_unstable();
        ids.dedup();
        // Multi-table write counters include index candidates in addition
        // to snapshot reads and the final locked current-row reads.
        let examined = matches!(self.purpose, Purpose::Write)
            .then(|| crate::engine::perf_events::RowsExaminedBatch::for_table(table, false));
        for row_id in ids {
            if let Some(counter) = &examined {
                counter.add(1);
            }
            crate::engine::cancel::check_cancelled()?;
            let row_ref = DmlRowRef {
                storage_id: table.id,
                row_id,
            };
            let values = if let Some(indices) = projection {
                let Some(row) = db.read_row_columns_at(table.id, table, row_id, txn, indices)?
                else {
                    continue;
                };
                crate::engine::perf_events::record_work(
                    crate::engine::perf_events::WorkField::HandlerReadRnd,
                    1,
                );
                crate::engine::perf_events::record_rows_examined(1);
                row
            } else {
                let Some(row) = db.read_row_at(table, table.id, row_id, txn)? else {
                    continue;
                };
                // Repair entries are candidates, not proof of membership.
                let current = table.stored_index_key(index, &row.values)?;
                let matches = match &self.lookup.bounds {
                    Bounds::Range(low, high) => {
                        (current > low.key || (low.inclusive && current == low.key))
                            && (current < high.key || (high.inclusive && current == high.key))
                    }
                    _ => keys
                        .binary_search_by(|k| k.0[..].cmp(&current.0[..k.0.len()]))
                        .is_ok(),
                };
                if !matches {
                    continue;
                }
                row.values
            };
            emit(DmlStoredRow { row_ref, values })?;
        }
        Ok(())
    }
}
