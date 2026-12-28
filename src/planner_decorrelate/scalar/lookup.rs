//! A string-valued scalar cannot use the numeric runtime-point memo: replacing
//! it with an untyped parameter loses its collation. Keep the two columns as
//! columns and let the existing index join bind the probe on every execution.
use super::{is_simple_body_for_scalar, source_matches_qualifier};
use crate::parser::{BinaryOp, Expr, Join, JoinType, Select, SelectItem, TableRef};
use crate::planner::{expr_to_plan_constraint, index_bounds};
use crate::storage::{DataTypeKind, Database, TableSchema};
use std::sync::Arc;

struct Source<'a> {
    table: &'a TableRef,
    schema: Arc<TableSchema>,
}

impl<'a> Source<'a> {
    fn new(db: &Database, select: &'a Select) -> Option<Self> {
        let [table] = select.from.as_slice() else {
            return None;
        };
        if !select.joins.is_empty()
            || !is_simple_body_for_scalar(select)
            || select.group_by_modifier != crate::parser::GroupByModifier::None
            || select.table.as_ref() != Some(&table.name)
            || select.lock_clause.is_some()
            || select.sql_calc_found_rows
            || select.straight_join
            || select.no_merge
            || select.inlined_cte
            || select.merged_output.is_some()
            || select.rls_expression_settings.is_some()
            || select.rls_security_context.is_some()
            || !select.query_hints.is_empty()
            || select.values.is_some()
            || select.json_table.is_some()
            || table.system_time.is_some()
            || table.sample.is_some()
            || table.generate_series.is_some()
            || table.graph_table.is_some()
            || !table.index_hints.is_empty()
            || !table.partitions.is_empty()
            || !table.column_aliases.is_empty()
            || crate::engine::executor::cte::has_cte(&table.name)
        {
            return None;
        }
        let schema = db.table(&table.name).ok()?;
        if schema.system || schema.is_partitioned() || schema.row_security.enabled {
            return None;
        }
        Some(Self { table, schema })
    }

    fn owner(&self) -> &str {
        self.table.alias.as_deref().unwrap_or(&self.schema.name)
    }

    // Resolve in the original block. A bare column missing locally could
    // refer to the enclosing query. Never lift an unresolved reference.
    fn column(&self, expr: &Expr) -> Option<usize> {
        let name = match expr {
            Expr::Identifier(name) => name,
            Expr::CompoundIdentifier(parts)
                if parts.len() == 2 && source_matches_qualifier(self.table, &parts[0]) =>
            {
                &parts[1]
            }
            _ => return None,
        };
        let pos = self.schema.find_column_index(name)?;
        self.schema.columns[pos]
            .generated_expr
            .is_none()
            .then_some(pos)
    }

    fn qualified(&self, pos: usize) -> Expr {
        Expr::CompoundIdentifier(vec![
            self.owner().into(),
            self.schema.columns[pos].name.clone(),
        ])
    }

    // A UNIQUE index is a cardinality proof only in its own comparison
    // domain. In particular, numeric comparison can match both '1' and '01'.
    fn key_filter(&self, terms: &[&Expr], dynamic: Option<usize>) -> Option<Vec<Expr>> {
        let mut fixed = Vec::new();
        let mut filters = Vec::new();
        for term in terms {
            let Expr::Binary {
                left,
                op: BinaryOp::Eq,
                right,
            } = term
            else {
                return None;
            };
            let (pos, value) = if let Some(pos) = self.column(left) {
                (pos, right.as_ref())
            } else {
                (self.column(right)?, left.as_ref())
            };
            let col = &self.schema.columns[pos];
            if !matches!(
                value,
                Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_)
            ) || !(col.data_type.is_integer()
                || matches!(col.data_type, DataTypeKind::VarChar { .. }))
                || !index_bounds::equality_fixes_order_value(
                    &self.schema,
                    &col.name,
                    &expr_to_plan_constraint(value)?,
                )
            {
                return None;
            }
            fixed.push(pos);
            filters.push(eq(self.qualified(pos), value.clone()));
        }
        if let Some(pos) = dynamic {
            fixed.push(pos);
        }
        let unique = self.schema.iter_queryable_indexes().any(|index| {
            index.unique
                && index.predicate.is_none()
                && !index.has_prefix_columns()
                && !index.has_expression_parts()
                && !index.has_multi_valued_parts()
                && index.columns.len() == fixed.len()
                && index.columns.iter().all(|name| {
                    self.schema.find_column_index(name).is_some_and(|pos| {
                        !self.schema.columns[pos].nullable && fixed.contains(&pos)
                    })
                })
        });
        unique.then_some(filters)
    }
}

fn eq(left: Expr, right: Expr) -> Expr {
    Expr::Binary {
        left: Box::new(left),
        op: BinaryOp::Eq,
        right: Box::new(right),
    }
}

fn scalar_eq(expr: &Expr) -> Option<(&Expr, &Select)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = expr
    else {
        return None;
    };
    match (&**left, &**right) {
        (column, Expr::Subquery(query)) | (Expr::Subquery(query), column) => Some((column, query)),
        _ => None,
    }
}

/// Operate only on the disposable planning copy, after binding parameter
/// domains. Keep the original SELECT for authorization and snapshot replans.
pub(crate) fn rewrite(db: &Database, select: &Select) -> Option<Select> {
    let predicate = select.selection.as_ref()?;
    if !select.joins.is_empty()
        || !matches!(
            predicate,
            Expr::Binary {
                op: BinaryOp::Eq | BinaryOp::And,
                ..
            }
        )
        || !crate::parser::visit::value_expr_contains_subquery(predicate)
        || !crate::planner::decorrelate_enabled_external()
    {
        return None;
    }
    let mut terms = crate::planner::expr_conjuncts(predicate);
    let at = terms.iter().position(|term| scalar_eq(term).is_some())?;
    let (column, sub) = scalar_eq(terms.remove(at))?;
    let [SelectItem::Expr {
        expr: projected, ..
    }] = sub.projection.as_slice()
    else {
        return None;
    };
    let outer = Source::new(db, select)?;
    let inner = Source::new(db, sub)?;
    let probe = outer.column(column)?;
    let key = inner.column(projected)?;
    if outer.owner().eq_ignore_ascii_case(inner.owner())
        || !matches!(
            outer.schema.columns[probe].data_type,
            DataTypeKind::VarChar { .. }
        )
        || !matches!(
            inner.schema.columns[key].data_type,
            DataTypeKind::VarChar { .. }
        )
        || outer.schema.wire_column_source(probe).collation_id
            != inner.schema.wire_column_source(key).collation_id
    {
        return None;
    }
    let mut on = outer.key_filter(&terms, Some(probe))?;
    let driver = inner.key_filter(
        &crate::planner::expr_conjuncts(sub.selection.as_ref()?),
        None,
    )?;
    on.push(eq(outer.qualified(probe), inner.qualified(key)));
    let mut joined = select.clone();
    for item in &mut joined.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        *expr = outer.qualified(outer.column(expr)?);
    }
    joined.from[0] = inner.table.clone();
    joined.table.clone_from(&sub.table);
    joined.selection = crate::planner::combine_conjuncts(driver);
    joined.joins.push(Join {
        table: outer.table.clone(),
        join_type: JoinType::Inner,
        condition: crate::planner::combine_conjuncts(on),
        using_columns: vec![],
        natural: false,
        derived: None,
        straight: false,
        lateral: false,
    });
    Some(joined)
}
