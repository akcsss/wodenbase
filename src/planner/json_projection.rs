//! Push a JSON path demand to a scan only if the *entire* query block
//! observes the document through a proved-local table function and NULL
//! tests. No name, array path, aggregate wrapper or join order is fixed.
use super::*;
use crate::engine::executor::select::json_aggregate;
use crate::engine::json::JsonArrayProjection;
use crate::parser::visit::{visit_select, AstVisitor};

struct Demand<'a> {
    table: &'a PlanTable,
    name: &'a str,
    projection: Option<JsonArrayProjection>,
    rejected: bool,
}

impl Demand<'_> {
    fn bind(&self, sub: &Select) -> Option<JsonArrayProjection> {
        let (source, _) = json_aggregate::eligible(sub)?;
        match &source.expr {
            Expr::Identifier(name) if name.eq_ignore_ascii_case(self.name) => {}
            Expr::CompoundIdentifier(parts)
                if parts.len() == 2
                    && parts[1].eq_ignore_ascii_case(self.name)
                    && matches_table(
                        &parts[0],
                        self.table.schema.name.rsplit('.').next()?,
                        self.table.alias.as_deref(),
                    ) => {}
            _ => return None,
        }
        let column = self.table.schema.column_index(self.name).ok()?;
        if self.table.schema.result_type(column) != ColumnType::Json {
            return None;
        }
        JsonArrayProjection::new(column, source)
    }
}

impl AstVisitor for Demand<'_> {
    fn enter_expr(&mut self, expr: &Expr) {
        self.rejected |= match expr {
            Expr::Subquery(sub) => {
                if self.projection.is_some() {
                    true
                } else {
                    self.projection = self.bind(sub);
                    self.projection.is_none()
                }
            }
            Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::QuantifiedComparison { .. } => {
                true
            }
            Expr::Identifier(name) => name.eq_ignore_ascii_case(self.name),
            Expr::CompoundIdentifier(parts) => parts
                .last()
                .is_some_and(|s| s.eq_ignore_ascii_case(self.name)),
            _ => false,
        };
    }
    fn continue_expr_walk(&self) -> bool {
        !self.rejected
    }
    fn walk_expr_children(&self, expr: &Expr) -> bool {
        // The scalar proof above validates its input and rejects every
        // other outer binding. Direct SQL NULL tests need no JSON bytes.
        !matches!(expr, Expr::Subquery(_))
            && !matches!(expr,
            Expr::IsNull(arg)|Expr::IsNotNull(arg) if matches!(&**arg,Expr::Identifier(_)|Expr::CompoundIdentifier(_)))
    }
}

pub(super) fn apply(plan: &mut PhysicalPlan, select: &Select) {
    // Discover the candidate once, before walking a plan or any table
    // schema. The usual plain column projections never need either walk.
    let mut document = None;
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return;
        };
        if matches!(
            expr,
            Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Literal(_)
                | Expr::Placeholder(_)
        ) {
            continue;
        }
        if crate::parser::visit::try_inspect_value_expr(expr, |node| {
            let Expr::Subquery(sub) = node else {
                return Ok(true);
            };
            if document.is_some() {
                return Err(());
            }
            let source = sub
                .derived
                .as_ref()
                .and_then(SubQuery::as_select)
                .and_then(|s| s.json_table.as_ref())
                .ok_or(())?;
            let name = match &source.expr {
                Expr::Identifier(name) if select.joins.is_empty() => name,
                Expr::CompoundIdentifier(parts) if parts.len() == 2 => &parts[1],
                _ => return Err(()),
            };
            document = Some(name.clone());
            Ok(false)
        })
        .is_err()
        {
            return;
        }
    }
    let Some(name) = document else { return };
    if select.derived.is_some()
        || select.from.len() != 1
        || select.for_update
        || select.lock_clause.is_some()
        || select.rls_security_context.is_some()
        || select.rls_expression_settings.is_some()
        || select.pruned_join_wildcard
        || select.merged_output.is_some()
        || select.distinct
        || !select.group_by.is_empty()
        || !select.grouping_sets.is_empty()
        || !select.named_windows.is_empty()
        || select.having.is_some()
        || select
            .joins
            .iter()
            .any(|j| j.derived.is_some() || j.natural || !j.using_columns.is_empty())
    {
        return;
    }
    plan.walk_mut(|node| {
        let table = match node {
            PhysicalPlan::IndexLookup {
                table,
                covering: false,
                ..
            }
            | PhysicalPlan::IndexMultiLookup {
                table,
                covering: false,
                ..
            }
            | PhysicalPlan::IndexRangeScan {
                table,
                covering: false,
                ..
            } => table,
            _ => return,
        };
        if table.schema.column_index(&name).is_err() {
            return;
        }
        let mut demand = Demand {
            table,
            name: &name,
            projection: None,
            rejected: false,
        };
        visit_select(&mut demand, select);
        if !demand.rejected {
            table.json_projection = demand.projection.map(Arc::new);
        }
    });
}
