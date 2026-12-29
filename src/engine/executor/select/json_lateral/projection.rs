//! Bound scalar projections for streaming lateral joins and their consumers.
use super::*;
use crate::engine::expr_program::{with_eval_scratch, ExprProgram, RowSource};

mod lookup;
use crate::engine::expr_program::EvalScratch;
use lookup::Lookup;

enum Item {
    Field(usize),
    Scalar(Arc<ExprProgram>),
    Repeated(Arc<ExprProgram>, Box<Lookup>),
    IntegerCase(Arc<ExprProgram>, usize, i64, Vec<usize>),
}

impl Item {
    #[inline]
    fn eval(
        &mut self,
        row: &dyn RowSource,
        scratch: &mut EvalScratch,
    ) -> Result<Value, QueryError> {
        match self {
            Self::Field(index) => Ok(row
                .value_ref(*index)
                .expect("bound projection field")
                .clone()),
            Self::Scalar(program) => program.eval_source(row, scratch),
            Self::Repeated(program, lookup) => lookup.eval(program, row, scratch),
            Self::IntegerCase(program, index, base, slots) => {
                if let Some(Value::Int(n)) = row.value_ref(*index) {
                    if let Some(&slot) = slots.get(n.wrapping_sub(*base) as usize) {
                        let value = row.value_ref(slot).expect("bound case field").clone();
                        return crate::engine::expr::coerce_result_to_expr_type(
                            value,
                            program.result_type(),
                        );
                    }
                }
                program.eval_source(row, scratch)
            }
        }
    }
}

pub(in crate::engine::executor::select) struct Projection {
    items: Vec<Item>,
    prefix: usize,
}

impl Projection {
    pub(in crate::engine::executor::select) fn field_indices(&self) -> Option<Vec<usize>> {
        self.items
            .iter()
            .map(|item| match item {
                Item::Field(i) => Some(*i),
                _ => None,
            })
            .collect()
    }

    pub(in crate::engine::executor::select) fn bind(
        stmt: &Select,
        sample: &PlanRow,
    ) -> Option<Self> {
        Self::bind_items(&stmt.projection, sample, 0)
    }

    fn bind_items(projection: &[SelectItem], sample: &PlanRow, passthrough: usize) -> Option<Self> {
        let schema = input_schema_for_plan_row(sample);
        let mut items = Vec::with_capacity(passthrough + projection.len());
        items.extend((0..passthrough).map(Item::Field));
        for item in projection {
            let SelectItem::Expr { expr, .. } = item else {
                return None;
            };
            // Do not move volatile, opaque or scope-dependent work across
            // a materialization boundary. Preserve the regular binder for
            // aggregate, charset and subquery validation.
            if derived_inner_expr_unsafe(expr) || !planner::expr_is_deterministic(expr) {
                return None;
            }
            items.push(match CompiledPlanExpr::compile_once(expr, &schema) {
                CompiledPlanExpr::SimpleField(index) => Item::Field(index),
                CompiledPlanExpr::Program(p) if !p.capability().legacy_escape => {
                    if let Some((index, base, slots)) = p.integer_case_slots() {
                        Item::IntegerCase(p, index, base, slots)
                    } else if let Some(lookup) = Lookup::new(expr, &p) {
                        Item::Repeated(p, Box::new(lookup))
                    } else {
                        Item::Scalar(p)
                    }
                }
                _ => return None,
            });
        }
        let prefix = items
            .iter()
            .enumerate()
            .take_while(|(i, item)| matches!(item, Item::Field(j) if i == j))
            .count();
        Some(Self { items, prefix })
    }

    // A native join can still have an interpreted terminal projection.
    // Keep the join and its physical schema, and replace only row-ordered
    // projections whose computed items have a value-only numeric input.
    pub(in crate::engine::executor::select) fn for_join_batch(
        stmt: &Select,
        input: &super::super::vec_bridge::VecResultBatchInput<'_>,
    ) -> Option<Self> {
        use super::super::vec_bridge::VecResultProjection;
        use crate::types::ColumnType;
        if !input.row_major_projection
            || crate::engine::expr::strict_numeric_materialization_active()
            || input.projection.len() != stmt.projection.len()
        {
            return None;
        }
        let sample = PlanRow::from_fields(input.template.clone());
        let bound = Self::bind(stmt, &sample)?;
        let integer = |i: usize| {
            let field = &sample.fields[i];
            matches!(
                field.column_type,
                ColumnType::Tiny
                    | ColumnType::Short
                    | ColumnType::MediumInt
                    | ColumnType::Long
                    | ColumnType::LongLong
            ) && field.source.flags & crate::mysql::protocol::UNSIGNED_FLAG == 0
        };
        let mut accelerated = false;
        for ((item, native), sql) in bound
            .items
            .iter()
            .zip(&input.projection)
            .zip(&stmt.projection)
        {
            match (item, native) {
                (Item::Field(i), VecResultProjection::Column(j)) if i == j => continue,
                (Item::Repeated(program, _), VecResultProjection::Expr(_))
                    if program.referenced_columns().iter().copied().all(integer) => {}
                (Item::IntegerCase(_, key, _, slots), VecResultProjection::Expr(_))
                    if integer(*key)
                        && matches!(
                            sql,
                            SelectItem::Expr {
                                expr: Expr::Case {
                                    else_result: None,
                                    ..
                                },
                                ..
                            }
                        )
                        && slots.iter().all(|&i| {
                            let ty = sample.fields[i].column_type;
                            ty == sample.fields[slots[0]].column_type
                                && (integer(i) || matches!(ty, ColumnType::Decimal { .. }))
                        }) => {}
                _ => return None,
            }
            accelerated = true;
        }
        accelerated.then_some(bound)
    }

    pub(in crate::engine::executor::select) fn project(
        &mut self,
        row: &impl RowSource,
    ) -> Result<Vec<Value>, QueryError> {
        let mut output = Vec::with_capacity(self.items.len());
        with_eval_scratch(|scratch| {
            // Field copies are the common case on wide joins. Keep their
            // slot lookup independent of the scalar interpreter and its
            // fallible return value.
            for item in &mut self.items {
                if let Item::Field(index) = item {
                    output.push(
                        row.value_ref(*index)
                            .expect("bound projection field")
                            .clone(),
                    );
                } else {
                    output.push(item.eval(row, scratch)?);
                }
            }
            Ok(output)
        })
    }

    // A derived projection commonly passes through every input and appends
    // computed values. Preserve ownership of the prefix, including LOBs.
    pub(super) fn project_owned(
        &mut self,
        mut input: Vec<Value>,
    ) -> Result<Vec<Value>, QueryError> {
        if self.prefix != input.len() {
            return self.project(&input.as_slice());
        }
        let width = input.len();
        input.reserve_exact(self.items.len() - width);
        with_eval_scratch(|scratch| {
            for item in &mut self.items[width..] {
                input.push(item.eval(&&input[..width], scratch)?);
            }
            Ok(input)
        })
    }
}

/// The consumer must read its only source exactly once, in order, to EOF.
/// Bind against the same published CTE columns as the materialized path.
pub(in crate::engine::executor::select) fn derived(
    stmt: &Select,
    derived: &SubQuery,
    alias: &str,
    columns: &[Column],
) -> Result<Option<(Projection, Vec<Column>)>, QueryError> {
    // A sorted join already owns the input rows in output order. A consumer
    // adding scalar fields to that entire row need not spool and rescan it.
    let append = matches!(
        stmt.projection.as_slice(),
        [SelectItem::Wildcard, SelectItem::Expr { .. }, ..]
    ) && stmt.merged_output.is_none()
        && derived.as_select().is_some_and(|inner| {
            !inner.no_merge
                && !inner.order_by.is_empty()
                && !inner.joins.is_empty()
                && inner.joins.iter().all(|join| !join.lateral)
                && inner.query_hints.is_empty()
                && !super::super::super::tx::select_has_locking_read(inner)
        });
    let lateral = derived.as_select().is_some_and(|inner| {
        !inner.no_merge
            && inner.joins.len() == 1
            && inner.joins[0].lateral
            && inner.joins[0].derived.as_ref().and_then(source).is_some()
    });
    if !(append || lateral)
        || stmt.from.len() != 1
        || !stmt.joins.is_empty()
        || stmt.selection.is_some()
        || stmt.distinct
        || !stmt.group_by.is_empty()
        || !stmt.grouping_sets.is_empty()
        || stmt.having.is_some()
        || !stmt.order_by.is_empty()
        || stmt.limit.is_some()
        || stmt.offset.is_some()
        || stmt.sql_calc_found_rows
        || stmt.no_merge
        || !stmt.query_hints.is_empty()
        || stmt.rls_security_context.is_some()
        || stmt.rls_expression_settings.is_some()
        || super::super::super::tx::select_has_locking_read(stmt)
    {
        return Ok(None);
    }
    let input = MaterializedSource {
        alias: alias.into(),
        table_name: alias.into(),
        columns: columns.to_vec(),
        rows: SourceRows::Owned(Vec::new()),
    };
    let sample = null_plan_row_for_sources(std::slice::from_ref(&input));
    let bound = if append {
        Projection::bind_items(&stmt.projection[1..], &sample, columns.len())
    } else {
        Projection::bind(stmt, &sample)
    };
    let Some(projection) = bound else {
        return Ok(None);
    };
    let plan = PhysicalPlan::CteScan {
        name: alias.into(),
        alias: Some(alias.into()),
        columns: input.columns,
        filter: None,
        estimated_rows: 0.0,
        cost: crate::engine::cbo::Cost::ZERO,
        projected_columns: None,
    };
    let output = empty_result_columns(stmt, &plan)?;
    // A wildcard can omit hidden fields. Only forward an exact prefix.
    if append && (output.len() != projection.items.len() || !output.starts_with(columns)) {
        return Ok(None);
    }
    Ok(Some((projection, output)))
}
