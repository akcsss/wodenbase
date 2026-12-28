//! Pull a correlated JSON_TABLE directly into scalar aggregate slots. The
//! document remains borrowed from the outer row. No parameter copy, CTE
//! spool, or materialized group is needed for this query block.
use super::aggregate::{collect_aggregate_slots, AggregateKind};
use super::*;
use crate::parser::visit::try_inspect_value_expr;

#[cfg(test)]
thread_local! { pub(super) static FUSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Conservative domains shared by the planner and the executor. The
/// materialized JSON_TABLE boundary applies FLOAT rounding, temporal
/// conversion and collation metadata that a borrowed row must not bypass.
#[derive(Clone, Copy, PartialEq)]
enum Domain {
    Number,
    Text,
}

fn domain(column: &JsonTableColumnDef) -> Option<Domain> {
    use crate::parser::DataType;
    match column {
        JsonTableColumnDef::Ordinality { .. } => Some(Domain::Number),
        JsonTableColumnDef::Named {
            data_type,
            on_empty,
            on_error,
            ..
        } => {
            if matches!(on_empty, JsonTableOnResponse::Default(_))
                || matches!(on_error, JsonTableOnResponse::Default(_))
            {
                return None;
            }
            match data_type {
                DataType::TinyInt
                | DataType::SmallInt
                | DataType::MediumInt
                | DataType::Int
                | DataType::BigInt
                | DataType::Decimal(_)
                | DataType::Double(_) => Some(Domain::Number),
                DataType::Char(_) | DataType::VarChar(_) => Some(Domain::Text),
                _ => None,
            }
        }
        JsonTableColumnDef::Nested { .. } => None,
    }
}

struct Inputs<'a> {
    alias: &'a str,
    columns: &'a [JsonTableColumnDef],
}

impl Inputs<'_> {
    fn operand(&self, expr: &Expr) -> Option<Domain> {
        let name = match expr {
            Expr::Identifier(name) => name,
            Expr::CompoundIdentifier(parts)
                if parts.len() == 2 && parts[0].eq_ignore_ascii_case(self.alias) =>
            {
                &parts[1]
            }
            Expr::Literal(Literal::String(_))
            | Expr::BoundValue(Value::String(_) | Value::SmallString(_)) => {
                return Some(Domain::Text)
            }
            Expr::Literal(
                Literal::Int(_) | Literal::UInt(_) | Literal::Decimal(_) | Literal::Float(_),
            ) => return Some(Domain::Number),
            _ => return None,
        };
        self.columns.iter().find_map(|col| match col {
            JsonTableColumnDef::Named { name: field, .. }
            | JsonTableColumnDef::Ordinality { name: field }
                if field.eq_ignore_ascii_case(name) =>
            {
                domain(col)
            }
            _ => None,
        })
    }

    /// Only consume local references. A mixed-domain comparison can warn
    /// or convert differently after a derived-table boundary.
    fn local(&self, expr: &Expr) -> bool {
        try_inspect_value_expr(expr, |node| match node {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                self.operand(node).map(|_| false).ok_or(())
            }
            Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_) => Ok(false),
            Expr::IsNull(_) | Expr::IsNotNull(_) | Expr::Case { operand: None, .. } => Ok(true),
            Expr::Binary { left, op, right } if crate::parser::boolean::is_comparison!(*op) => {
                let l = self.operand(left);
                let r = self.operand(right);
                // Prepared parameters use the execution's ordinary comparison
                // binding. Never infer their type from the first outer row.
                if (l.is_some() && l == r)
                    || (l.is_some() && matches!(**right, Expr::Placeholder(_)))
                    || (r.is_some() && matches!(**left, Expr::Placeholder(_)))
                {
                    Ok(false)
                } else {
                    Err(())
                }
            }
            _ => Err(()),
        })
        .is_ok()
    }
}

/// Prove that the document is the only outer binding and all aggregate
/// arguments can be fed directly to the ordinary row accumulators. Do not
/// specialize for particular functions wrapping the finalized results.
pub(crate) fn eligible(sub: &Select) -> Option<(&JsonTableSource, &Expr)> {
    let [SelectItem::Expr { expr, .. }] = sub.projection.as_slice() else {
        return None;
    };
    let [table] = sub.from.as_slice() else {
        return None;
    };
    let scan = sub.derived.as_ref()?.as_select()?;
    let source = scan.json_table.as_ref()?;
    if !matches!(
        source.expr,
        Expr::Identifier(_) | Expr::CompoundIdentifier(_)
    ) || source.spatial_selector().is_some()
        || !matches!(scan.projection.as_slice(), [SelectItem::Wildcard])
        || scan.selection.is_some()
        || scan.rls_security_context.is_some()
        || scan.rls_expression_settings.is_some()
        || !table.column_aliases.is_empty()
        || !sub.joins.is_empty()
        || !sub.group_by.is_empty()
        || !sub.grouping_sets.is_empty()
        || sub.group_by_modifier != crate::parser::GroupByModifier::None
        || sub.having.is_some()
        || sub.distinct
        || !sub.order_by.is_empty()
        || sub.limit.is_some()
        || sub.offset.is_some()
        || sub.for_update
        || sub.lock_clause.is_some()
        || sub.sql_calc_found_rows
        || !sub.query_hints.is_empty()
        || !sub.named_windows.is_empty()
        || sub.rls_security_context.is_some()
        || sub.rls_expression_settings.is_some()
        || source.columns.iter().any(|c| domain(c).is_none())
        || !planner::expr_is_deterministic(expr)
    {
        return None;
    }
    let inputs = Inputs {
        alias: table.alias.as_deref().unwrap_or(&table.name),
        columns: &source.columns,
    };
    if sub.selection.as_ref().is_some_and(|p| !inputs.local(p)) {
        return None;
    }
    let mut has_aggregate = false;
    try_inspect_value_expr(expr, |node| match node {
        Expr::Function {
            name,
            args,
            distinct,
        } if planner::is_aggregate_function(name) => {
            let [arg] = args.as_slice() else {
                return Err(());
            };
            let star = matches!(arg, Expr::Wildcard);
            match AggregateKind::from_sql(name, *distinct, star) {
                Some(AggregateKind::CountStar) => {}
                Some(AggregateKind::Count) if inputs.local(arg) => {}
                Some(AggregateKind::Sum | AggregateKind::Avg)
                    if inputs.operand(arg) == Some(Domain::Number) => {}
                _ => return Err(()),
            }
            has_aggregate = true;
            Ok(false)
        }
        Expr::Function {
            distinct: false, ..
        }
        | Expr::Unary { .. }
        | Expr::Binary { .. }
        | Expr::Case { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::InList { .. } => Ok(true),
        Expr::Literal(_) | Expr::Placeholder(_) | Expr::BoundValue(_) => Ok(false),
        _ => Err(()),
    })
    .ok()?;
    has_aggregate.then_some((source, expr))
}

pub(super) fn execute(
    db: &Database,
    sub: &Select,
    source: &JsonTableSource,
    expr: &Expr,
    doc: &[u8],
) -> Result<Value, QueryError> {
    let columns = json_table_columns(db, source)?;
    let table = &sub.from[0];
    let alias = table.alias.as_deref().unwrap_or(&table.name);
    let mut row = PlanRow::from_fields(
        plan::synthetic_plan_metas(alias, &columns)
            .into_iter()
            .map(|meta| PlanField {
                meta,
                value: Value::Null,
            })
            .collect(),
    );
    let slots = collect_aggregate_slots(&[expr]);
    // All capability checks precede opening the cursor. After this point
    // conversion errors/warnings must never be replayed on another path.
    #[cfg(test)]
    FUSED.set(FUSED.get() + 1);
    let schema = input_schema_for_plan_row(&row);
    let mut states = slots
        .iter()
        .map(|slot| {
            let arg = (!slot.is_count_star)
                .then(|| CompiledPlanExpr::compile_once(&slot.args[0], &schema));
            (slot.key, arg, slot.make_accumulator())
        })
        .collect::<Vec<_>>();
    let mut level = JsonTableLevel::new(doc, 0..doc.len(), &source.path)?;
    while let Some(values) = level.next(doc, &source.columns)? {
        for (field, value) in row.fields.iter_mut().zip(values) {
            field.value = value;
        }
        if let Some(predicate) = &sub.selection {
            if !eval_plan_bool(predicate, &row)? {
                continue;
            }
        }
        for (_, arg, acc) in &mut states {
            if let Some(arg) = arg {
                if let Some(v) = arg.try_borrow_field(&row) {
                    acc.update_ref(v)?;
                } else {
                    acc.update(arg.eval(&row)?)?;
                }
            } else {
                acc.update_count_star_batch(1);
            }
        }
    }
    let mut results = std::collections::HashMap::with_capacity(states.len());
    for (key, _, acc) in states {
        results.insert(key, acc.finalize()?);
    }
    row.agg_values = Some(Arc::new(results));
    eval_aggregate_expr(expr, &[], &row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_table_stream_consumes_borrowed_array_with_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let crate::parser::Statement::Select(stmt) = crate::parser::parse_statement(
            "SELECT JSON_OBJECT('n',COUNT(*),'passed',COUNT(CASE WHEN s='ok' THEN 1 END),
                    'total',COALESCE(SUM(v),0))
             FROM JSON_TABLE(d.j,'$.rows[*]' COLUMNS(s VARCHAR(8) PATH '$.s',v BIGINT PATH '$.v')) jt",
        ).unwrap() else { panic!("select") };
        let source = stmt
            .derived
            .as_ref()
            .unwrap()
            .as_select()
            .unwrap()
            .json_table
            .as_ref()
            .unwrap();
        let before = FUSED.get();
        for (doc, expected) in [
            (
                r#"{"rows":[{"s":"ok","v":3},{"s":"err","v":-1},{"v":null}]}"#,
                serde_json::json!({"n":3,"passed":1,"total":2}),
            ),
            (
                r#"{"rows":[]}"#,
                serde_json::json!({"n":0,"passed":0,"total":0}),
            ),
            (r#"{}"#, serde_json::json!({"n":0,"passed":0,"total":0})),
        ] {
            let bytes = crate::engine::json::parse_text_opt(doc).unwrap();
            let (_, expr) = eligible(&stmt).unwrap();
            let value = execute(&db, &stmt, source, expr, &bytes).unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&value.to_display_string()).unwrap(),
                expected
            );
        }
        assert_eq!(FUSED.get() - before, 3);
    }
}
