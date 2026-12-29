//! Statement-local execution of implicitly lateral JSON_TABLE sources.
use super::super::mem_budget::ScopedCharge;
use super::*;
use crate::engine::api::{ResultChunk, ResultCursor, SqlWarnings, StreamingResultSet};
use crate::parser::JoinType;

mod projection;
mod replay;
pub(super) use projection::Projection;
use replay::Documents;

// Only the parser's column-preserving charset wrappers are eligible. In
// particular, an arbitrary expression under COLLATE may have side effects.
fn is_domain_column(item: &SelectItem) -> bool {
    let SelectItem::Expr {
        expr,
        alias: Some(alias),
    } = item
    else {
        return false;
    };
    let mut value = expr;
    for function in ["COLLATE", "CONVERT_USING"] {
        if let Expr::Function {
            name,
            args,
            distinct: false,
        } = value
        {
            if name == function && matches!(args.as_slice(), [_, Expr::Literal(Literal::String(_))])
            {
                value = &args[0];
            }
        }
    }
    matches!(value, Expr::Identifier(name) if name == alias)
}

/// The parser emits a wildcard scan, optionally inside a non-mergeable
/// character-domain projection. Never unwrap an arbitrary lateral SELECT.
pub(super) fn source(derived: &SubQuery) -> Option<&JsonTableSource> {
    let body = derived.as_select()?;
    let scan = if body.json_table.is_some() {
        body
    } else {
        if !body.no_merge
            || body.from.len() != 1
            || !body.joins.is_empty()
            || body.selection.is_some()
            || !body.group_by.is_empty()
            || body.having.is_some()
            || !body.order_by.is_empty()
            || body.limit.is_some()
            || body.offset.is_some()
            || body.distinct
            || body.for_update
            || body.lock_clause.is_some()
            || body.rls_security_context.is_some()
            || body.rls_expression_settings.is_some()
            || body.projection.is_empty()
            || !body.projection.iter().all(is_domain_column)
        {
            return None;
        }
        body.derived.as_ref()?.as_select()?
    };
    let source = scan.json_table.as_ref()?;
    (matches!(scan.projection.as_slice(), [SelectItem::Wildcard])
        && scan.selection.is_none()
        && planner::expr_is_deterministic(&source.expr))
    .then_some(source)
}

/// Move whole AND terms only when the base side is never null-extended.
/// A decorrelated EXISTS or NOT EXISTS can add a semi/anti join after
/// JSON_TABLE. Neither join publishes columns from its right input.
pub(super) fn take_scan_filter(db: &Database, stmt: &mut Select) -> Option<Expr> {
    let filter = stmt.selection.as_ref()?;
    let [table] = stmt.from.as_slice() else {
        return None;
    };
    if !stmt.joins.iter().any(|join| join.lateral)
        || stmt.derived.is_some()
        || stmt.pruned_join_wildcard
        || stmt.rls_security_context.is_some()
        || stmt.rls_expression_settings.is_some()
        || table.has_table_function()
        || table.system_time.is_some()
        || table.sample.is_some()
        || is_system_table_query(&table.name)
        || super::super::cte::has_cte(&table.name)
    {
        return None;
    }
    let schema = db.table(&table.name).ok()?;
    let alias = table
        .alias
        .as_deref()
        .unwrap_or_else(|| table.name.rsplit('.').next().unwrap_or(&table.name));
    let mut right_names = Vec::new();
    for join in &stmt.joins {
        let preserves_base = matches!(
            join.join_type,
            JoinType::Inner | JoinType::Cross | JoinType::Left
        ) || (!join.lateral
            && matches!(join.join_type, JoinType::Semi | JoinType::Anti));
        if !preserves_base
            || join.natural
            || !join.using_columns.is_empty()
            || join
                .condition
                .as_ref()
                .is_some_and(|on| !planner::expr_is_deterministic(on))
            || join
                .table
                .alias
                .as_deref()
                .unwrap_or(&join.table.name)
                .eq_ignore_ascii_case(alias)
        {
            return None;
        }
        if !join.lateral {
            // A plain join before JSON_TABLE also preserves the base side.
            // Include its columns when checking unqualified names below.
            let right = &join.table;
            if join.derived.is_some()
                || right.has_table_function()
                || right.system_time.is_some()
                || right.sample.is_some()
                || is_system_table_query(&right.name)
                || super::super::cte::has_cte(&right.name)
                || right
                    .alias
                    .as_deref()
                    .unwrap_or_else(|| right.name.rsplit('.').next().unwrap_or(&right.name))
                    .eq_ignore_ascii_case(alias)
            {
                return None;
            }
            let table = db.table(&right.name).ok()?;
            if crate::engine::rls::might_require_binding(db, &table) {
                return None;
            }
            right_names.extend(table.columns.iter().map(|column| column.name.clone()));
            continue;
        }
        let json = source(join.derived.as_ref()?)?;
        if json.flatgeobuf_args().is_some() {
            right_names.extend(
                json_table_columns(db, json)
                    .ok()?
                    .into_iter()
                    .map(|c| c.name),
            );
        } else {
            planner::json_table_column_names(&json.columns, &mut right_names);
        }
    }
    let mut terms = Vec::new();
    collect_top_level_and(filter, &mut terms);
    // Keep a read-only EXISTS and its suffix in the original joined scope.
    // Never reorder the scan across a volatile condition or a lock.
    let mut trailing = Vec::new();
    if let Some(position) = terms
        .iter()
        .position(|term| !planner::expr_is_deterministic(term))
    {
        let Expr::Exists { subquery: q, .. } = terms[position] else {
            return None;
        };
        let [source] = q.from.as_slice() else {
            return None;
        };
        if !q.joins.is_empty()
            || q.derived.is_some()
            || q.json_table.is_some()
            || q.values.is_some()
            || !q.group_by.is_empty()
            || q.having.is_some()
            || !q.order_by.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
            || q.lock_clause.is_some()
            || q.for_update
            || q.sql_calc_found_rows
            || source.has_table_function()
            || source.sample.is_some()
            || source.system_time.is_some()
            || !matches!(
                q.projection.as_slice(),
                [SelectItem::Expr {
                    expr: Expr::Literal(_),
                    ..
                }]
            )
            || !q
                .selection
                .as_ref()
                .is_some_and(planner::expr_is_deterministic)
        {
            return None;
        }
        if terms[position + 1..]
            .iter()
            .any(|term| !planner::expr_is_deterministic(term))
        {
            return None;
        }
        trailing = terms.split_off(position);
    }
    let (pushed, mut residual): (Vec<_>, Vec<_>) = terms.into_iter().cloned().partition(|term| {
        crate::parser::visit::try_inspect_value_expr(term, |node| {
            let ok = match node {
                Expr::Identifier(name) => {
                    schema.column_index(name).is_ok()
                        && !right_names.iter().any(|n| n.eq_ignore_ascii_case(name))
                }
                Expr::CompoundIdentifier(parts) => matches!(parts.as_slice(), [q, name]
                    if q.eq_ignore_ascii_case(alias) && schema.column_index(name).is_ok()),
                Expr::Literal(_)
                | Expr::BoundValue(_)
                | Expr::Placeholder(_)
                | Expr::Unary { .. }
                | Expr::Binary { .. }
                | Expr::IsNull(_)
                | Expr::IsNotNull(_)
                | Expr::InList { .. }
                | Expr::Between { .. }
                | Expr::Like { .. }
                | Expr::Case { .. } => true,
                Expr::Function { name, .. } => !planner::is_aggregate_function(name),
                _ => false,
            };
            ok.then_some(true).ok_or(())
        })
        .is_ok()
    });
    let pushed = planner::combine_conjuncts(pushed)?;
    residual.extend(trailing.into_iter().cloned());
    stmt.selection = planner::combine_conjuncts(residual);
    Some(pushed)
}

/// Restrict a physical input of a lateral join to keys that can still
/// match the materialized prefix. In particular a decorrelated EXISTS
/// must not copy a wide JSON row once per row of an unrelated full scan.
/// The original ON stays in place, including its non-key conjuncts.
pub(super) fn keyed_input_filter(
    db: &Database,
    base: &TableRef,
    join: &crate::parser::Join,
    rows: &[PlanRow],
) -> Option<Expr> {
    use crate::parser::BinaryOp;
    use crate::storage::DataTypeKind;
    // Called only after take_scan_filter has validated all the join
    // sources, their aliases, visibility barriers and join directions.
    let left = db.table(&base.name).ok()?;
    let right = db.table(&join.table.name).ok()?;
    if left.is_partitioned()
        || right.is_partitioned()
        || crate::engine::rls::might_require_binding(db, &left)
        || join.derived.is_some()
        || !matches!(
            join.join_type,
            JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti
        )
    {
        return None;
    }
    fn alias(t: &TableRef) -> &str {
        t.alias
            .as_deref()
            .unwrap_or_else(|| t.name.rsplit('.').next().unwrap_or(&t.name))
    }
    fn column<'a>(e: &'a Expr, t: &TableRef) -> Option<&'a str> {
        let Expr::CompoundIdentifier(parts) = e else {
            return None;
        };
        let [q, c] = parts.as_slice() else {
            return None;
        };
        q.eq_ignore_ascii_case(alias(t)).then_some(c)
    }
    let mut terms = Vec::new();
    collect_top_level_and(join.condition.as_ref()?, &mut terms);
    for term in terms {
        let Expr::Binary {
            left: a,
            op: BinaryOp::Eq,
            right: b,
        } = term
        else {
            continue;
        };
        let (l, r) = if let Some(pair) = column(a, base)
            .zip(column(b, &join.table))
            .or_else(|| column(b, base).zip(column(a, &join.table)))
        {
            pair
        } else {
            continue;
        };
        let lc = &left.columns[left.column_index(l).ok()?];
        let rc = &right.columns[right.column_index(r).ok()?];
        if lc.invisible
            || rc.invisible
            || lc.generated_expr.is_some()
            || rc.generated_expr.is_some()
            || !right.iter_queryable_indexes().any(|i| {
                i.unique
                    && i.supports_scalar_access()
                    && !i.expanded_unique()
                    && i.predicate.is_none()
                    && matches!(i.columns.as_slice(), [name] if name.eq_ignore_ascii_case(r))
                    && !i.column_prefix_lengths.iter().any(Option::is_some)
                    && !i.key_expressions.iter().any(Option::is_some)
            })
        {
            continue;
        }
        // Restrict only exact equality domains. Never turn a mixed
        // numeric/text comparison into a lookup with different coercion.
        let text = matches!(lc.data_type, DataTypeKind::VarChar { .. })
            && matches!(rc.data_type, DataTypeKind::VarChar { .. })
            && lc.collation.as_ref().unwrap_or(&left.collation)
                == rc.collation.as_ref().unwrap_or(&right.collation)
            && lc.charset.as_ref().unwrap_or(&left.charset)
                == rc.charset.as_ref().unwrap_or(&right.charset);
        if !text
            && !(lc.data_type.is_integer()
                && lc.data_type == rc.data_type
                && (lc.unsigned == rc.unsigned || lc.data_type == DataTypeKind::BigInt))
        {
            continue;
        }
        let mut keys = Vec::new();
        let mut bytes = 0;
        for row in rows {
            let value = eval::resolve_plan_field(row, Some(alias(base)), l)
                .ok()?
                .value_ref();
            match value {
                Value::Null => continue,
                Value::Int(_) | Value::UInt(_) if !text => {}
                Value::String(_) | Value::SmallString(_) if text => {}
                _ => return None,
            }
            // Mixed BIGINT signedness is safe only within the common
            // range. Bind in the index domain or use the original join.
            let converted;
            let value = match (value, rc.unsigned) {
                (Value::UInt(n), false) => {
                    converted = Value::Int(i64::try_from(*n).ok()?);
                    &converted
                }
                (Value::Int(n), true) => {
                    converted = Value::UInt(u64::try_from(*n).ok()?);
                    &converted
                }
                _ => value,
            };
            if keys
                .iter()
                .any(|k| matches!(k, Expr::BoundValue(v) if v == value))
            {
                continue;
            }
            bytes += crate::types::value_str(value).map_or(8, str::len);
            if keys.len() >= 128 || bytes > 16384 {
                return None;
            }
            keys.push(Expr::BoundValue(value.clone()));
        }
        let key = Box::new(Expr::Identifier(rc.name.clone()));
        return Some(match keys.len() {
            0 => Expr::Literal(crate::parser::Literal::Bool(false)),
            1 => Expr::Binary {
                left: key,
                op: BinaryOp::Eq,
                right: Box::new(keys.pop()?),
            },
            _ => Expr::InList {
                expr: key,
                list: keys,
                negated: false,
            },
        });
    }
    None
}

/// A final, non-aggregating join can write these outputs without ever
/// materializing the (often much larger) concatenated row. Bind against the
/// normal joined schema, including aliases and ambiguity checks.
struct OutputField {
    index: usize,
    if_null: Option<(Value, crate::engine::expr_type::ExprType)>,
}

fn utf8_collated_field(expr: &Expr) -> Option<&Expr> {
    let Expr::Function {
        name,
        args,
        distinct: false,
    } = expr
    else {
        return None;
    };
    let [field, Expr::Literal(Literal::String(collation))] = args.as_slice() else {
        return None;
    };
    (name.eq_ignore_ascii_case("COLLATE")
        && crate::charset::resolve_collation(collation).ok()?.charset == "utf8mb4")
        .then_some(field)
}

// Only these declarations always produce String or NULL, including for
// DEFAULT and EXISTS. Binary and other charset conversions must still run.
fn string_column(column: &JsonTableColumnDef) -> bool {
    use crate::parser::DataType;
    matches!(
        column,
        JsonTableColumnDef::Named {
            data_type: DataType::Char(_) | DataType::VarChar(_),
            ..
        }
    )
}

fn identity_projection(items: &[SelectItem], columns: &[JsonTableColumnDef]) -> bool {
    items.len() == columns.len()
        && items.iter().zip(columns).all(|(item, column)| {
            let name = match column {
                JsonTableColumnDef::Named { name, .. }
                | JsonTableColumnDef::Ordinality { name } => name,
                JsonTableColumnDef::Nested { .. } => return false,
            };
            let SelectItem::Expr { expr, .. } = item else {
                return false;
            };
            let field = if string_column(column) {
                utf8_collated_field(expr).unwrap_or(expr)
            } else {
                expr
            };
            matches!(field, Expr::Identifier(id) if id == name)
        })
}

fn bind_output(
    items: &[SelectItem],
    left: &PlanRow,
    right: &MaterializedSource,
    raw_columns: &[JsonTableColumnDef],
) -> Option<Vec<OutputField>> {
    let mut fields: Vec<_> = left
        .fields
        .iter()
        .map(|field| PlanField {
            meta: field.meta.clone(),
            value: Value::Null,
        })
        .collect();
    fields.extend(null_right_fields(right));
    let sample = PlanRow::from_fields(fields);
    let mut output = Vec::with_capacity(items.len());
    for item in items {
        let SelectItem::Expr { expr, .. } = item else {
            // Mirror the materialized join's wildcard order and alias rules.
            for (index, field) in sample.fields.iter().enumerate() {
                if let SelectItem::QualifiedWildcard(qualifier) = item {
                    if !field
                        .alias
                        .as_deref()
                        .is_some_and(|alias| alias.eq_ignore_ascii_case(qualifier))
                    {
                        continue;
                    }
                }
                output.push(OutputField {
                    index,
                    if_null: None,
                });
            }
            continue;
        };
        let collated = utf8_collated_field(expr);
        let (field, if_null) = match expr {
            Expr::Function {
                name,
                args,
                distinct: false,
            } if name.eq_ignore_ascii_case("IFNULL") => {
                let [field, Expr::Literal(default)] = args.as_slice() else {
                    return None;
                };
                use crate::engine::expr_type::{aggregate_branch_types, ExprTypeKind};
                let domain = aggregate_branch_types(
                    plan::plan_bound_expr_type(field, &sample),
                    plan::plan_bound_expr_type(&args[1], &sample),
                );
                // Numeric IFNULL uses the ordinary result coercion. Text
                // and temporal domains have additional formatting rules.
                if !matches!(
                    domain.kind,
                    ExprTypeKind::Integer { .. }
                        | ExprTypeKind::Decimal { .. }
                        | ExprTypeKind::Float { .. }
                ) {
                    return None;
                }
                (
                    field,
                    Some((crate::engine::expr::literal_value(default), domain)),
                )
            }
            _ => (collated.unwrap_or(expr), None),
        };
        let (qualifier, name) = match field {
            Expr::Identifier(name) => (None, name),
            Expr::CompoundIdentifier(parts) => {
                (parts.iter().rev().nth(1).map(String::as_str), parts.last()?)
            }
            _ => return None,
        };
        let index = sample
            .schema
            .resolve_index(&sample.fields, qualifier, name)
            .ok()?;
        if collated.is_some()
            && !string_column(raw_columns.get(index.checked_sub(left.fields.len())?)?)
        {
            return None;
        }
        output.push(OutputField { index, if_null });
    }
    Some(output)
}

fn project_output(fields: &[OutputField], left: &PlanRow, right: &[Value]) -> Vec<Value> {
    fields
        .iter()
        .map(|field| {
            let value = if field.index < left.fields.len() {
                &left.fields[field.index].value
            } else {
                &right[field.index - left.fields.len()]
            };
            match (value, &field.if_null) {
                (Value::Null, Some((default, _))) => default.clone(),
                _ => value.clone(),
            }
        })
        .collect()
}

fn emit_output(
    fields: &[OutputField],
    left: &PlanRow,
    right: &[Value],
    rows: &mut Vec<Vec<Value>>,
    charge: &mut super::super::mem_budget::ScopedCharge,
) -> Result<(), QueryError> {
    let row = project_output(fields, left, right);
    charge.add_non_spillable(super::super::mem_budget::estimate_row_bytes(&row))?;
    rows.push(row);
    Ok(())
}

enum TableInput {
    Document(CompiledPlanExpr),
    Circle(&'static str, Vec<CompiledPlanExpr>),
}
impl TableInput {
    fn rows(
        &self,
        source: &JsonTableSource,
        left: &PlanRow,
        columns: &[Column],
    ) -> Result<JsonTableRows, QueryError> {
        match self {
            Self::Document(expr) => JsonTableRows::from_value(source, expr.eval(left)?, columns),
            Self::Circle(op, programs) => {
                let values = programs
                    .iter()
                    .map(|p| p.eval(left))
                    .collect::<Result<Vec<_>, _>>()?;
                JsonTableRows::circle(op, &values)
            }
        }
    }
}

pub(super) struct JsonLateral<'a> {
    source: &'a JsonTableSource,
    document: Documents,
    projection: Option<(PlanProjectionProgram, PlanRow)>,
    metadata: MaterializedSource,
}

impl<'a> JsonLateral<'a> {
    pub(super) fn prepare(
        db: &Database,
        table: &TableRef,
        derived: &'a SubQuery,
        sample: &PlanRow,
    ) -> Result<Option<Self>, QueryError> {
        let Some(source) = source(derived) else {
            return Ok(None);
        };
        let body = derived.as_select().unwrap();
        let mut columns = describe_subquery_columns(db, derived)?;
        publish_derived_columns(table, derived, &[], &mut columns)?;
        let alias = table.alias.clone().unwrap_or_else(|| table.name.clone());
        let metadata = MaterializedSource {
            alias: alias.clone(),
            table_name: alias,
            columns,
            rows: SourceRows::Owned(Vec::new()),
        };
        // Evaluate the original projection on the raw typed fields, including
        // CONVERT_USING for non-UTF8 charsets. Its metadata is described above
        // through the same derived boundary used for empty inputs and PREPARE.
        let projection = if let Some(scan) = &body.derived {
            validate_select_static_collations(body)?;
            if identity_projection(&body.projection, &source.columns) {
                None
            } else {
                let mut raw = describe_subquery_columns(db, scan)?;
                publish_derived_columns(&body.from[0], scan, &[], &mut raw)?;
                let input = MaterializedSource {
                    alias: body.from[0]
                        .alias
                        .clone()
                        .unwrap_or_else(|| body.from[0].name.clone()),
                    table_name: body.from[0].name.clone(),
                    columns: raw,
                    rows: SourceRows::Owned(Vec::new()),
                };
                let row = null_plan_row_for_sources(&[input]);
                let program = PlanProjectionProgram::compile_once(&row, &body.projection);
                Some((program, row))
            }
        } else {
            None
        };
        Ok(Some(Self {
            source,
            document: Documents::new(
                {
                    let schema = input_schema_for_plan_row(sample);
                    let compile = |expr: &Expr| CompiledPlanExpr::compile_once(expr, &schema);
                    if let Some((op, args)) = source.circle_args() {
                        TableInput::Circle(op, args.iter().map(compile).collect())
                    } else {
                        TableInput::Document(compile(
                            source
                                .flatgeobuf_args()
                                .map_or(&source.expr, |(_, data)| data),
                        ))
                    }
                },
                source,
            ),
            projection,
            metadata,
        }))
    }

    fn output_fields(&self, items: &[SelectItem], left: &PlanRow) -> Option<Vec<OutputField>> {
        let raw = if self.projection.is_none()
            && !self
                .source
                .columns
                .iter()
                .any(|column| matches!(column, JsonTableColumnDef::Nested { .. }))
        {
            self.source.columns.as_slice()
        } else {
            &[]
        };
        bind_output(items, left, &self.metadata, raw)
    }

    pub(super) fn join(
        mut self,
        rows: Vec<PlanRow>,
        kind: JoinType,
        condition: Option<&Expr>,
        charge: &mut super::super::mem_budget::ScopedCharge,
        terminal: Option<(&[SelectItem], &mut Vec<Vec<Value>>)>,
    ) -> Result<(Vec<PlanRow>, MaterializedSource), QueryError> {
        let metas = intern_source_metas(&self.metadata, &self.metadata.table_name);
        let mut terminal = terminal
            .and_then(|(items, output)| Some((self.output_fields(items, &rows[0])?, output)));
        let mut out = Vec::new();
        for mut left in rows {
            crate::engine::cancel::check_cancelled()?;
            self.document
                .start(self.source, &left, &self.metadata.columns)?;
            let mut matched = false;
            let mut consumed = 0;
            while let Some(mut values) = self.document.next(self.source)? {
                consumed += 1;
                if let Some((program, input)) = &mut self.projection {
                    for (field, value) in input.fields.iter_mut().zip(values) {
                        field.value = value;
                    }
                    values = program.project_row_values_with_capacity(input, metas.len())?;
                }
                if let Some((fields, output)) = &mut terminal {
                    emit_output(fields, &left, &values, output, charge)?;
                    matched = true;
                    continue;
                }
                let mut fields = Vec::with_capacity(left.fields.len() + metas.len());
                // A rejected LEFT JOIN candidate may still need a null-extended
                // row. Otherwise the final flat match can take the input values.
                if (condition.is_none() || kind != JoinType::Left || matched)
                    && self.document.last_flat_match()
                {
                    fields.append(&mut left.fields);
                } else {
                    fields.extend_from_slice(&left.fields);
                }
                fields.extend(
                    metas
                        .iter()
                        .cloned()
                        .zip(values)
                        .map(|(meta, value)| PlanField { meta, value }),
                );
                let joined = PlanRow::from_fields(fields);
                if let Some(on) = condition {
                    if !eval::eval_plan_bool(on, &joined)? {
                        continue;
                    }
                }
                matched = true;
                push_join_row(charge, &mut out, joined)?;
            }
            generate_series::record_invocation(consumed);
            if !matched && kind == JoinType::Left {
                if let Some((fields, output)) = &mut terminal {
                    emit_output(
                        fields,
                        &left,
                        &vec![Value::Null; metas.len()],
                        output,
                        charge,
                    )?;
                    continue;
                }
                let mut fields = left.fields;
                fields.extend(null_right_fields(&self.metadata));
                push_join_row(charge, &mut out, PlanRow::from_fields(fields))?;
            }
        }
        if let Some((fields, output)) = terminal {
            // Defer conversions until all documents have been evaluated, just
            // like ordinary projection. Preserve row and warning order.
            let conversions: Vec<_> = fields
                .iter()
                .enumerate()
                .filter_map(|(i, f)| f.if_null.as_ref().map(|(_, domain)| (i, *domain)))
                .collect();
            if !conversions.is_empty() {
                for row in output {
                    crate::engine::cancel::check_cancelled()?;
                    for &(i, domain) in &conversions {
                        let value = std::mem::replace(&mut row[i], Value::Null);
                        row[i] = crate::engine::expr::coerce_result_to_expr_type(value, domain)?;
                    }
                }
            }
        }
        Ok((out, self.metadata))
    }
}

// A pull adapter, not a second producer. The child retains its own scan
// snapshot and backpressure, including when a UNION ALL branch is dormant.
pub(super) fn can_stream(stmt: &Select, table: &TableRef) -> bool {
    let [join] = stmt.joins.as_slice() else {
        return false;
    };
    join.lateral
        && matches!(
            join.join_type,
            JoinType::Inner | JoinType::Cross | JoinType::Left
        )
        && join.derived.as_ref().and_then(source).is_some()
        && !join.natural
        && join.using_columns.is_empty()
        && join
            .condition
            .as_ref()
            .is_none_or(planner::expr_is_deterministic)
        && stmt.from.len() == 1
        && stmt.derived.is_none()
        && !table.has_table_function()
        && table.system_time.is_none()
        && table.sample.is_none()
        && !is_system_table_query(&table.name)
        && !super::super::cte::has_cte(&table.name)
        && !stmt.pruned_join_wildcard
        && stmt.rls_security_context.is_none()
        && stmt.rls_expression_settings.is_none()
        && !stmt.distinct
        && stmt.group_by.is_empty()
        && stmt.having.is_none()
        && stmt.order_by.is_empty()
        && stmt.limit.is_none()
        && stmt.offset.is_none()
        && stmt.selection.is_none()
        && !stmt.sql_calc_found_rows
        && !super::super::tx::select_has_locking_read(stmt)
        && !planner::connection_thread_execution_required()
        && !stream::on_stream_worker()
}

/// A qualified field list over a closed document cannot need hidden left
/// inputs. Keep wildcard binding for mixed scopes, predicates and wrappers.
pub(super) fn base_projection(
    db: &Database,
    stmt: &Select,
    table: &TableRef,
) -> Option<Vec<SelectItem>> {
    let [join] = stmt.joins.as_slice() else {
        return None;
    };
    if !stmt.projection.iter().all(|item| {
        matches!(
            item,
            SelectItem::Expr {
                expr: Expr::CompoundIdentifier(_),
                ..
            }
        )
    }) {
        return None;
    }
    let document = source(join.derived.as_ref()?)?;
    if !replay::closed_source(document)
        || join.condition.as_ref().is_some_and(|on| {
            !matches!(
            crate::engine::expr_program::ExprCompiler::capture_execution_constant(on),
            Some(Value::Int(n)) if n != 0)
        })
    {
        return None;
    }
    let left = table
        .alias
        .as_deref()
        .unwrap_or_else(|| table.name.rsplit('.').next().unwrap_or(&table.name));
    let right = join.table.alias.as_deref().unwrap_or(&join.table.name);
    if left.eq_ignore_ascii_case(right) {
        return None;
    }
    let schema = db.table(&table.name).ok()?;
    let mut required = Vec::new();
    for item in &stmt.projection {
        let SelectItem::Expr {
            expr: Expr::CompoundIdentifier(parts),
            ..
        } = item
        else {
            return None;
        };
        let [qualifier, name] = parts.as_slice() else {
            return None;
        };
        if qualifier.eq_ignore_ascii_case(right) {
            continue;
        }
        if !qualifier.eq_ignore_ascii_case(left) {
            return None;
        }
        let index = schema.column_index(name).ok()?;
        if schema.columns[index].invisible {
            return None;
        }
        if !required.contains(&index) {
            required.push(index);
        }
    }
    if required.is_empty() || required.len() >= schema.columns.len() {
        return None;
    }
    Some(
        required
            .into_iter()
            .map(|i| SelectItem::Expr {
                expr: Expr::Identifier(schema.columns[i].name.clone()),
                alias: None,
            })
            .collect(),
    )
}

pub(super) enum Open {
    Stream(StreamingResultSet),
    Materialized(MaterializedSource),
}

pub(super) fn open(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    table: &TableRef,
    response: QueryResponse,
) -> Result<Open, QueryError> {
    let columns = match &response {
        QueryResponse::ResultSet(rs) => rs.columns.clone(),
        QueryResponse::SharedResultSet(rs) => rs.columns.to_vec(),
        QueryResponse::StreamingResultSet(rs) => rs.columns.clone(),
        _ => {
            return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
                .error("expected a SELECT source for lateral join"))
        }
    };
    let mut primary = MaterializedSource {
        alias: table
            .alias
            .clone()
            .unwrap_or_else(|| table.name.rsplit('.').next().unwrap().to_owned()),
        table_name: table.name.clone(),
        columns,
        rows: SourceRows::Owned(Vec::new()),
    };
    let join = &stmt.joins[0];
    let left = null_plan_row_for_sources(std::slice::from_ref(&primary));
    let json = JsonLateral::prepare(db, &join.table, join.derived.as_ref().unwrap(), &left)?
        .expect("checked JSON_TABLE shape");
    let projection = if json.projection.is_some() {
        None
    } else if let Some(fields) = json.output_fields(&stmt.projection, &left) {
        Some(Output::Fields(fields))
    } else {
        let mut sample = left.clone();
        sample.fields.extend(null_right_fields(&json.metadata));
        Projection::bind(stmt, &sample).map(Output::Computed)
    };
    let Some(projection) = projection else {
        // The scan was opened for its real result schema. Never run it again
        // when a projection requires the ordinary materializing executor.
        let QueryResponse::ResultSet(rs) = response.materialize()? else {
            unreachable!()
        };
        primary.columns = rs.columns;
        primary.rows = SourceRows::Owned(rs.rows);
        return Ok(Open::Materialized(primary));
    };
    let (_, input) = super::super::dispatch::response_into_cursor(response)?;
    let right = null_right_fields(&json.metadata);
    let flat_columns = if json.source.flatgeobuf_args().is_some() {
        json.metadata.columns.clone()
    } else {
        Vec::new()
    };
    let columns = join_output_columns(stmt, &[primary, json.metadata], None)?;
    let context = execution_context::ExecutionContext::capture(txn)
        .fork_worker_cancellation()
        .fork_cursor_warnings();
    let state = Expansion {
        input,
        document: RightInput::Document {
            flat_columns,
            document: json.document,
            source: json.source.clone(),
        },
        // Only a closed, warning-free true constant can skip ON. In
        // particular a false condition still participates in LEFT matching.
        condition: join
            .condition
            .as_ref()
            .filter(|on| {
                !matches!(crate::engine::expr_program::ExprCompiler::capture_execution_constant(on),
                Some(Value::Int(n)) if n != 0)
            })
            .cloned(),
        outer: join.join_type == JoinType::Left,
        left,
        right,
        projection,
        active: false,
        matched: false,
        consumed: 0,
        left_memory: ScopedCharge::for_budget(Some(context.budget().clone())),
    };
    Ok(Open::Stream(stream_result(
        db,
        context,
        columns,
        Producer::Expand(Box::new(state)),
    )))
}

pub(super) use projection::derived as derived_projection;

pub(super) fn project_derived(
    db: &Arc<Database>,
    txn: TxnView,
    response: QueryResponse,
    projection: Projection,
    columns: Vec<Column>,
) -> QueryResponse {
    let QueryResponse::StreamingResultSet(input) = response else {
        unreachable!()
    };
    let context = execution_context::ExecutionContext::capture(txn)
        .fork_worker_cancellation()
        .fork_cursor_warnings();
    QueryResponse::StreamingResultSet(stream_result(
        db,
        context,
        columns,
        Producer::Project(input.cursor, projection),
    ))
}

fn stream_result(
    db: &Arc<Database>,
    context: execution_context::ExecutionContext,
    columns: Vec<Column>,
    state: Producer,
) -> StreamingResultSet {
    let memory = ScopedCharge::for_budget(Some(context.budget().clone()));
    StreamingResultSet {
        columns,
        found_rows: None,
        cursor: Box::new(LateralCursor {
            db: db.clone(),
            context,
            state,
            rows: Vec::new().into_iter(),
            memory,
            batch_rows: stream::stream_batch_rows(),
            first: true,
            done: false,
            pending_error: None,
        }),
    }
}

enum Output {
    Fields(Vec<OutputField>),
    Computed(Projection),
}

enum Producer {
    Expand(Box<Expansion>),
    Project(Box<dyn ResultCursor>, Projection),
}

impl Producer {
    fn next(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        match self {
            Self::Expand(expansion) => expansion.next(),
            Self::Project(input, projection) => {
                crate::engine::cancel::check_cancelled()?;
                input
                    .next_row()?
                    .map(|row| projection.project_owned(row))
                    .transpose()
            }
        }
    }
}

// Both a scanned dimension and a constant document can supply the
// repeating portion of an output row. Keep the original scan snapshot
// and the build reservation alive until the consumer closes.
enum RightInput {
    Document {
        flat_columns: Vec<Column>,
        document: Documents,
        source: JsonTableSource,
    },
    Stored {
        rows: Vec<Vec<Value>>,
        offset: usize,
        _memory: ScopedCharge,
    },
}

impl RightInput {
    fn start(&mut self, left: &PlanRow) -> Result<(), QueryError> {
        match self {
            Self::Document {
                document,
                source,
                flat_columns,
            } => document.start(source, left, flat_columns),
            Self::Stored { offset, .. } => {
                *offset = 0;
                Ok(())
            }
        }
    }

    fn next(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        match self {
            Self::Document {
                document, source, ..
            } => document.next(source),
            Self::Stored { rows, offset, .. } => {
                let row = rows.get(*offset);
                *offset += usize::from(row.is_some());
                Ok(row.cloned())
            }
        }
    }

    fn repeated(&mut self) -> Option<(&[Vec<Value>], &mut usize)> {
        match self {
            Self::Document { document, .. } => document.repeated(),
            Self::Stored { rows, offset, .. } => Some((rows, offset)),
        }
    }

    fn finish(&self, consumed: u64) {
        if matches!(self, Self::Document { .. }) {
            generate_series::record_invocation(consumed);
        }
    }
}

pub(super) fn field_product(
    db: &Arc<Database>,
    txn: TxnView,
    columns: Vec<Column>,
    input: Box<dyn ResultCursor>,
    left: PlanRow,
    fields: Vec<usize>,
    rows: Vec<Vec<Value>>,
    memory: ScopedCharge,
) -> StreamingResultSet {
    let context = execution_context::ExecutionContext::capture(txn)
        .fork_worker_cancellation()
        .fork_cursor_warnings();
    let state = Expansion {
        input,
        document: RightInput::Stored {
            rows,
            offset: 0,
            _memory: memory,
        },
        condition: None,
        outer: false,
        left,
        right: Vec::new(),
        projection: Output::Fields(
            fields
                .into_iter()
                .map(|index| OutputField {
                    index,
                    if_null: None,
                })
                .collect(),
        ),
        active: false,
        matched: false,
        consumed: 0,
        left_memory: ScopedCharge::for_budget(Some(context.budget().clone())),
    };
    stream_result(db, context, columns, Producer::Expand(Box::new(state)))
}

struct Expansion {
    input: Box<dyn ResultCursor>,
    document: RightInput,
    condition: Option<Expr>,
    outer: bool,
    left: PlanRow,
    right: Vec<PlanField>,
    projection: Output,
    active: bool,
    matched: bool,
    consumed: u64,
    left_memory: ScopedCharge,
}

impl Expansion {
    fn open_left(&mut self) -> Result<bool, QueryError> {
        if !self.active {
            let Some(row) = self.input.next_row()? else {
                return Ok(false);
            };
            self.left_memory
                .cover(super::super::mem_budget::estimate_row_bytes(&row))?;
            debug_assert_eq!(row.len(), self.left.fields.len());
            for (field, value) in self.left.fields.iter_mut().zip(row) {
                field.value = value;
            }
            self.document.start(&self.left)?;
            self.active = true;
            self.consumed = 0;
            self.matched = false;
        }
        Ok(true)
    }

    // A completed, diagnostic-free document can be delivered as runs of
    // repeated fields. Any residual predicate or conversion needs row order.
    fn visit_repeated(
        &mut self,
        visit: &mut crate::engine::api::RepeatVisitor<'_>,
        done: &mut bool,
    ) -> Result<usize, QueryError> {
        let Output::Fields(fields) = &self.projection else {
            return Ok(0);
        };
        if self.condition.is_some()
            || self.document.repeated().is_none()
            || fields.iter().any(|f| f.if_null.is_some())
        {
            return Ok(0);
        }
        let width = self.left.fields.len();
        let Some(start) = fields.iter().position(|f| f.index >= width) else {
            return Ok(0);
        };
        let end = fields.iter().rposition(|f| f.index >= width).unwrap() + 1;
        let source = fields[start].index - width;
        if fields[start..end]
            .iter()
            .enumerate()
            .any(|(i, f)| f.index != width + source + i)
        {
            return Ok(0);
        }
        let mut total = 0;
        loop {
            crate::engine::cancel::check_cancelled()?;
            if !self.open_left()? {
                *done = true;
                break;
            }
            let (dictionary, offset) = self.document.repeated().expect("replay remains open");
            if *offset == dictionary.len() {
                self.document.finish(self.consumed);
                self.active = false;
                continue;
            }
            let Output::Fields(fields) = &self.projection else {
                unreachable!()
            };
            let mut fixed = project_output(fields, &self.left, &dictionary[*offset]);
            let (count, more) = visit(crate::engine::api::RepeatedProjection {
                fixed: &mut fixed,
                start,
                columns: source..source + (end - start),
                dictionary,
                offset: *offset,
            })?;
            if count == 0 {
                break;
            }
            if count > dictionary.len() - *offset {
                return Err(
                    crate::error::catalog::ER_INTERNAL_ERROR.error("invalid repeated row count")
                );
            }
            *offset += count;
            self.matched = true;
            self.consumed += count as u64;
            total += count;
            if !more {
                break;
            }
        }
        Ok(total)
    }

    fn next(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        loop {
            crate::engine::cancel::check_cancelled()?;
            if !self.open_left()? {
                return Ok(None);
            }
            let values = self.document.next()?;
            let null_extend = values.is_none();
            if null_extend {
                self.active = false;
                self.document.finish(self.consumed);
                if self.matched || !self.outer {
                    continue;
                }
            } else {
                self.consumed += 1;
            }
            let values = values.unwrap_or_else(|| vec![Value::Null; self.right.len()]);
            let mut row =
                if self.condition.is_some() || matches!(self.projection, Output::Computed(_)) {
                    // ON sees both inputs. Restore the left-only shape before
                    // evaluating the next document, even after a rejected row.
                    let width = self.left.fields.len();
                    self.left
                        .fields
                        .extend(
                            self.right
                                .iter()
                                .zip(values)
                                .map(|(field, value)| PlanField {
                                    meta: field.meta.clone(),
                                    value,
                                }),
                        );
                    let passes = null_extend
                        || match &self.condition {
                            None => true,
                            Some(on) => eval::eval_plan_bool(on, &self.left)?,
                        };
                    let row = if passes {
                        Some(match &mut self.projection {
                            Output::Fields(fields) => project_output(fields, &self.left, &[]),
                            Output::Computed(projection) => {
                                projection.project(&PlanRowSource(&self.left))?
                            }
                        })
                    } else {
                        None
                    };
                    self.left.fields.truncate(width);
                    let Some(row) = row else { continue };
                    row
                } else {
                    let Output::Fields(fields) = &self.projection else {
                        unreachable!()
                    };
                    project_output(fields, &self.left, &values)
                };
            if let Output::Fields(fields) = &self.projection {
                for (field, value) in fields.iter().zip(&mut row) {
                    if let Some((_, domain)) = &field.if_null {
                        *value = crate::engine::expr::coerce_result_to_expr_type(
                            std::mem::replace(value, Value::Null),
                            *domain,
                        )?;
                    }
                }
            }
            self.matched = true;
            return Ok(Some(row));
        }
    }
}

struct LateralCursor {
    db: Arc<Database>,
    context: execution_context::ExecutionContext,
    state: Producer,
    rows: std::vec::IntoIter<Vec<Value>>,
    memory: ScopedCharge,
    batch_rows: usize,
    first: bool,
    done: bool,
    pending_error: Option<QueryError>,
}

impl std::fmt::Debug for LateralCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LateralCursor")
            .field("buffered", &self.rows.len())
            .finish_non_exhaustive()
    }
}

impl LateralCursor {
    fn ensure_batch(&mut self) -> Result<(), QueryError> {
        self.context
            .cancellation()
            .check()
            .map_err(|err| self.context.budget().terminal_oom().unwrap_or(err))?;
        if self.rows.len() != 0 {
            return Ok(());
        }
        self.rows = Vec::new().into_iter();
        self.memory.release_bytes(self.memory.charged());
        if let Some(err) = self.pending_error.take() {
            return Err(err);
        }
        if self.done {
            return Ok(());
        }
        // Restore parameters, SQL mode, diagnostics and cancellation once per
        // bounded pull. Don't wait for a full batch to return the first row.
        let limit = if self.first { 1 } else { self.batch_rows };
        self.first = false;
        let mut rows = Vec::new();
        let mut heap = 0usize;
        let mut reserved = 0usize;
        let result = self.context.run(&self.db, || -> Result<(), QueryError> {
            use crate::engine::executor::memory_footprint::AllocatedBytes;
            loop {
                let Some(row) = self.state.next()? else {
                    self.done = true;
                    break;
                };
                // Amortize governor updates across a bounded batch. Spare
                // credit is optional; a tight budget admits the exact row.
                heap = heap.saturating_add(row.allocated_bytes());
                if heap > reserved {
                    let needed = heap - reserved;
                    let chunk = needed.max(16 * 1024);
                    let cap = self
                        .memory
                        .charged()
                        .saturating_add(self.memory.remaining());
                    if limit > 1 && self.memory.add_within(chunk, cap) {
                        reserved = reserved.saturating_add(chunk);
                    } else {
                        self.memory.add_force(needed)?;
                        reserved = heap;
                    }
                }
                self.memory.push_owned(&mut rows, row, 0)?;
                if rows.len() >= limit || self.memory.charged() >= stream::STREAM_BATCH_BYTES {
                    break;
                }
            }
            Ok(())
        });
        self.memory.release_bytes(reserved.saturating_sub(heap));
        if let Err(err) = result {
            self.done = true;
            let err = self.context.terminal_error(err);
            if rows.is_empty() || self.context.budget().terminal_oom().is_some() {
                return Err(err);
            }
            self.pending_error = Some(err);
        }
        self.rows = rows.into_iter();
        Ok(())
    }
}

impl ResultCursor for LateralCursor {
    fn visit_repeated(
        &mut self,
        visit: &mut crate::engine::api::RepeatVisitor<'_>,
    ) -> Result<usize, QueryError> {
        if self.first || self.done || self.rows.len() != 0 || self.pending_error.is_some() {
            return Ok(0);
        }
        let Producer::Expand(expansion) = &mut self.state else {
            return Ok(0);
        };
        if expansion.document.repeated().is_none() {
            return Ok(0);
        }
        self.memory.release_bytes(self.memory.charged());
        self.context
            .run(&self.db, || expansion.visit_repeated(visit, &mut self.done))
            .map_err(|e| self.context.terminal_error(e))
    }

    fn flush_first_row(&self) -> bool {
        true
    }

    fn next_row(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        self.ensure_batch()?;
        Ok(self.rows.next())
    }

    fn next_chunk(&mut self) -> Result<Option<ResultChunk>, QueryError> {
        self.ensure_batch()?;
        if self.rows.len() == 0 {
            return Ok(None);
        }
        // As in PlanStreamCursor, the charge stays here until the next pull.
        Ok(Some(ResultChunk::Rows(
            std::mem::take(&mut self.rows).collect(),
        )))
    }

    fn take_warnings(&mut self) -> SqlWarnings {
        let mut warnings = match &mut self.state {
            Producer::Expand(expansion) => expansion.input.take_warnings(),
            Producer::Project(input, _) => input.take_warnings(),
        };
        warnings.append(&mut self.context.warning_sink().lock());
        warnings
    }
}
