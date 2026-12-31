//! Lock joined rows using private provenance columns. The ordinary join
//! planner evaluates predicates/order/limit; provenance never reaches clients.
mod locks;

use super::*;
use std::collections::{HashMap, HashSet};

struct Source {
    table: Arc<TableSchema>,
}

// Use the existing physical row address format. Only the private JOIN
// projection sees these values. A null-extended row has no lock target.
impl Source {
    fn origin(&self, value: &Value) -> Result<Option<crate::storage::DmlRowRef>, QueryError> {
        let address = match value {
            Value::Null => return Ok(None),
            Value::UInt(n) => *n,
            Value::Int(n) => *n as u64,
            _ => return Err(unsupported()),
        };
        crate::storage::rowid::resolve(&self.table, address)?
            .map(Some)
            .ok_or_else(unsupported)
    }
}

fn unsupported() -> QueryError {
    error(
        crate::error::catalog::ER_NOT_SUPPORTED_YET,
        "locking joins require addressable base rows or simple views without lateral sources",
    )
}

fn source_query(reference: &TableRef, derived: Option<&SubQuery>) -> Select {
    static TEMPLATE: std::sync::LazyLock<Select> = std::sync::LazyLock::new(|| {
        let Statement::Select(select) =
            crate::parser::parse_statement("SELECT * FROM __lock_source").unwrap()
        else {
            unreachable!()
        };
        select
    });
    let mut select = TEMPLATE.clone();
    select.table = Some(reference.name.clone());
    select.from = vec![reference.clone()];
    select.derived = derived.cloned();
    select
}

fn visible_name(reference: &TableRef) -> String {
    reference
        .alias
        .clone()
        .unwrap_or_else(|| crate::storage::split_table_name("test", &reference.name).1)
}

fn expand_projection(db: &Arc<Database>, select: &mut Select) -> Result<(), QueryError> {
    let mut columns = Vec::new();
    for (reference, derived) in select
        .from
        .iter()
        .take(1)
        .map(|t| (t, select.derived.as_ref()))
        .chain(select.joins.iter().map(|j| (&j.table, j.derived.as_ref())))
    {
        columns.push((
            visible_name(reference),
            super::select::describe_select_columns(db, &source_query(reference, derived))?,
        ));
    }
    let mut projection = Vec::new();
    for item in std::mem::take(&mut select.projection) {
        match item {
            SelectItem::Wildcard => {
                for (alias, fields) in &columns {
                    projection.extend(fields.iter().map(|field| SelectItem::Expr {
                        expr: Expr::CompoundIdentifier(vec![alias.clone(), field.name.clone()]),
                        alias: Some(field.name.clone()),
                    }));
                }
            }
            SelectItem::QualifiedWildcard(ref qualifier) => {
                let Some((alias, fields)) = columns
                    .iter()
                    .find(|(alias, _)| alias.eq_ignore_ascii_case(qualifier))
                else {
                    return Err(crate::error::catalog::ER_BAD_FIELD_ERROR
                        .error(format!("Unknown table '{qualifier}'")));
                };
                projection.extend(fields.iter().map(|field| SelectItem::Expr {
                    expr: Expr::CompoundIdentifier(vec![alias.clone(), field.name.clone()]),
                    alias: Some(field.name.clone()),
                }));
            }
            item => projection.push(item),
        }
    }
    select.projection = projection;
    Ok(())
}

// Private score columns follow the same lifetime as source provenance.
// Resolve them before replacing base tables with CTEs. A separate list
// per alias is required for self-joins and FOR UPDATE OF.
type LockScores = Vec<(String, Expr)>;

fn bind_match_columns(
    db: &Arc<Database>,
    query: &mut Select,
) -> Result<Vec<LockScores>, QueryError> {
    let references = query
        .from
        .iter()
        .chain(query.joins.iter().map(|j| &j.table))
        .map(|t| (visible_name(t), t.name.clone()))
        .collect::<Vec<_>>();
    let mut scores = vec![LockScores::new(); references.len()];
    let mut rewrite = |expr: &mut Expr| {
        crate::parser::visit::try_rewrite_value_expr(expr, |node| {
            let Expr::Function { name, args, .. } = node else {
                return Ok(true);
            };
            if name != crate::parser::FT_MATCH_FUNCTION {
                return Ok(true);
            }
            if args.len() < 3 {
                return Err(unsupported());
            }
            let mut source = None;
            for arg in &args[2..] {
                let pos = match arg {
                    Expr::CompoundIdentifier(parts) if parts.len() >= 2 => references
                        .iter()
                        .position(|(alias, _)| alias.eq_ignore_ascii_case(&parts[parts.len() - 2])),
                    Expr::Identifier(col) => {
                        let mut matching =
                            references.iter().enumerate().filter(|(_, (_, name))| {
                                db.table(name).is_ok_and(|t| t.column_index(col).is_ok())
                            });
                        let first = matching.next().map(|(i, _)| i);
                        if matching.next().is_some() {
                            return Err(unsupported());
                        }
                        first
                    }
                    _ => None,
                }
                .ok_or_else(unsupported)?;
                if source.replace(pos).is_some_and(|last| last != pos) {
                    return Err(crate::error::catalog::ER_FT_MATCHING_KEY_NOT_FOUND
                        .error("MATCH columns must belong to one FULLTEXT index"));
                }
            }
            let i = source.ok_or_else(unsupported)?;
            let list = &mut scores[i];
            let column = if let Some((column, _)) = list.iter().find(|(_, e)| e == node) {
                column.clone()
            } else {
                let name = format!("\0wb_lock_score_{i}_{}", list.len());
                list.push((name.clone(), node.clone()));
                name
            };
            *node = Expr::Function {
                name: "COALESCE".into(),
                args: vec![
                    Expr::CompoundIdentifier(vec![references[i].0.clone(), column]),
                    Expr::BoundValue(Value::Double(0.0)),
                ],
                distinct: false,
            };
            Ok(false)
        })
    };
    for item in &mut query.projection {
        if let SelectItem::Expr { expr, alias } = item {
            let name = alias.is_none().then(|| crate::parser::expr_to_sql(expr));
            let original = expr.clone();
            rewrite(expr)?;
            if alias.is_none() && *expr != original {
                *alias = name;
            }
        }
    }
    for expr in query
        .selection
        .iter_mut()
        .chain(query.joins.iter_mut().filter_map(|j| j.condition.as_mut()))
        .chain(query.order_by.iter_mut().map(|item| &mut item.expr))
        .chain(query.group_by.iter_mut())
        .chain(query.having.iter_mut())
    {
        rewrite(expr)?;
    }
    Ok(scores)
}

/// Only tableless constant branches have no physical origin. Reject
/// qualifiers at every set node, including nested UNION DISTINCT.
fn constant_source(input: &SubQuery) -> bool {
    let s = match input {
        SubQuery::Select(s) => s,
        SubQuery::SetOp(set) => {
            return set.op == crate::parser::SetOp::Union
                && set.all
                && set.order_by.is_empty()
                && set.limit.is_none()
                && set.offset.is_none()
                && constant_source(&set.left)
                && constant_source(&set.right)
        }
        _ => return false,
    };
    s.table.is_none()
        && s.from.is_empty()
        && s.values.is_none()
        && s.derived.is_none()
        && s.json_table.is_none()
        && s.joins.is_empty()
        && s.selection.is_none()
        && s.having.is_none()
        && s.group_by.is_empty()
        && s.order_by.is_empty()
        && s.limit.is_none()
        && s.offset.is_none()
        && !s.for_update
        && !s.sql_calc_found_rows
        && s.rls_security_context.is_none()
        && s.projection.iter().all(|item| {
            matches!(
                item,
                SelectItem::Expr {
                    expr: Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_),
                    ..
                }
            )
        })
}

/// A homogeneous integer UNION ALL needs neither a physical plan for every
/// prefix nor per-level batch coercion. Use the ordinary set descriptor and
/// spill budget. Mixed domains and unresolved parameters use the set engine.
fn integer_union(
    db: &Database,
    input: &SubQuery,
) -> Result<Option<crate::engine::api::CteResult>, QueryError> {
    use crate::parser::Literal;
    fn integer(item: &SelectItem) -> Option<Value> {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        match expr {
            Expr::Literal(Literal::Int(n)) | Expr::BoundValue(Value::Int(n)) => {
                Some(Value::Int(*n))
            }
            Expr::Literal(Literal::UInt(n)) | Expr::BoundValue(Value::UInt(n)) => {
                Some(Value::UInt(*n))
            }
            Expr::Placeholder(i) => {
                crate::engine::params::with_current_param(*i, |value| match value {
                    Some(v @ (Value::UInt(_) | Value::Int(_))) => Some(v.clone()),
                    _ => None,
                })
            }
            _ => None,
        }
    }
    // Called only after constant_source has validated the entire tree.
    let Some(first) = input.leftmost_select() else {
        return Ok(None);
    };
    if !first.projection.iter().all(|item| integer(item).is_some()) {
        return Ok(None);
    }
    let columns = super::select::describe_subquery_columns(db, input)?;
    if columns
        .iter()
        .any(|c| c.column_type != ColumnType::LongLong || c.source.dynamic_parameter)
    {
        return Ok(None);
    }
    let mut pending = vec![input];
    let mut builder =
        super::cte::CteSpillBuilder::new(columns.clone(), db.data_dir().to_path_buf());
    while let Some(branch) = pending.pop() {
        match branch {
            SubQuery::SetOp(set) => {
                pending.push(&set.right);
                pending.push(&set.left);
            }
            SubQuery::Select(select) => {
                crate::engine::cancel::check_cancelled()?;
                if select.projection.len() != columns.len() || !select.query_hints.is_empty() {
                    return Ok(None);
                }
                let mut row = Vec::with_capacity(columns.len());
                for (item, column) in select.projection.iter().zip(&columns) {
                    let Some(value) = integer(item) else {
                        return Ok(None);
                    };
                    let unsigned = column.source.flags & crate::mysql::protocol::UNSIGNED_FLAG != 0;
                    if unsigned != matches!(value, Value::UInt(_)) {
                        return Ok(None);
                    }
                    row.push(value);
                }
                builder.push(row)?;
            }
            _ => return Ok(None),
        }
    }
    builder.finish().map(Some)
}

/// Keep every referenced name across both sides, including ambiguous ones.
/// Restrict pruning to scalar, fully understood expression shapes. The
/// normal binder still resolves aliases, predicates and output metadata.
fn point_columns(stmt: &Select) -> Option<HashSet<String>> {
    let mut names = HashSet::new();
    let mut collect = |expr: &Expr| {
        !crate::parser::visit::any_expr_matching(
            expr,
            |node| {
                let name = match node {
                    Expr::Identifier(name) => name,
                    Expr::CompoundIdentifier(parts) if parts.len() == 2 => &parts[1],
                    Expr::Binary { .. }
                    | Expr::Literal(_)
                    | Expr::BoundValue(_)
                    | Expr::Placeholder(_) => return false,
                    _ => return true,
                };
                names.insert(name.to_ascii_lowercase());
                false
            },
            |_| true,
        )
    };
    for item in &stmt.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        if !collect(expr) {
            return None;
        }
    }
    if stmt
        .selection
        .iter()
        .chain(stmt.joins.iter().filter_map(|join| join.condition.as_ref()))
        .chain(stmt.order_by.iter().map(|order| &order.expr))
        .all(collect)
    {
        Some(names)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_source(
    db: &Arc<Database>,
    txn: TxnView,
    reference: &mut TableRef,
    derived: &mut Option<SubQuery>,
    sources: &mut Vec<Source>,
    stores: &mut HashMap<String, Arc<crate::engine::api::CteResult>>,
    skipped: Option<&HashSet<(usize, crate::storage::DmlRowRef)>>,
    require_update: bool,
    scores: &[(String, Expr)],
    pass: &mut super::join_inputs::Pass<'_>,
    required: Option<&HashSet<String>>,
) -> Result<String, QueryError> {
    let alias = visible_name(reference);
    if let Some(derived) = derived {
        if !scores.is_empty() {
            return Err(unsupported());
        }
        let SubQuery::Select(inner) = derived else {
            return Err(unsupported());
        };
        if inner.from.len() != 1
            || !inner.joins.is_empty()
            || (inner.no_merge && inner.rls_security_context.is_none())
            || inner.distinct
            || !inner.group_by.is_empty()
            || inner.having.is_some()
            || inner.limit.is_some()
            || inner.offset.is_some()
            || !inner.named_windows.is_empty()
            || inner.projection.iter().any(|item| {
                !matches!(
                    item,
                    SelectItem::Wildcard
                        | SelectItem::QualifiedWildcard(_)
                        | SelectItem::Expr {
                            expr: Expr::Identifier(_) | Expr::CompoundIdentifier(_),
                            ..
                        }
                )
            })
        {
            return Err(unsupported());
        }
        expand_projection(db, inner)?;
        let context = inner.rls_security_context.clone();
        let mut bind = || {
            bind_source(
                db,
                txn,
                &mut inner.from[0],
                &mut inner.derived,
                sources,
                stores,
                skipped,
                require_update,
                &[],
                pass,
                None,
            )
        };
        let token = match context {
            Some(context) => crate::engine::expr::with_row_security_identity(&context, bind)?,
            None => bind()?,
        };
        inner.table = Some(inner.from[0].name.clone());
        inner.projection.push(SelectItem::Expr {
            expr: Expr::CompoundIdentifier(vec![visible_name(&inner.from[0]), token.clone()]),
            alias: Some(token.clone()),
        });
        return Ok(token);
    }
    if reference.system_time.is_some()
        || reference.generate_series.is_some()
        || !reference.partitions.is_empty()
        || super::cte::lookup_cte(&reference.name).is_some()
    {
        return Err(unsupported());
    }
    let table = db.table(&reference.name)?;
    // A materialized origin store has no catalog indexes. Validate hints
    // against the real relation before replacing it with the private CTE.
    crate::planner::validate_table_index_hints(reference, &table)?;
    reference.index_hints.clear();
    let read = crate::engine::rls::binding(db, &table, crate::parser::rls::Command::Select, false)?;
    let write = if require_update {
        crate::engine::rls::binding(db, &table, crate::parser::rls::Command::Update, false)?
    } else {
        None
    };
    let enforce = read.is_some() || write.is_some();
    let slot = sources.len();
    let mut query = source_query(reference, None);
    let mut indices = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| !matches!(c.state, crate::storage::ColumnState::Dropped))
        .map(|(i, _)| i)
        .collect::<Vec<_>>();
    let mut projected = false;
    if let Some(names) = required.filter(|_| {
        pass.can_project(slot, &table, txn)
            && !enforce
            && scores.is_empty()
            && reference.column_aliases.is_empty()
            && !crate::storage::rowid::demanded()
    }) {
        let kept = indices
            .iter()
            .copied()
            .filter(|&i| names.contains(&table.columns[i].name.to_ascii_lowercase()))
            .collect::<Vec<_>>();
        if !kept.is_empty() && kept.len() < indices.len() {
            indices = kept;
            projected = true;
        }
    }
    query.projection = indices
        .iter()
        .map(|&i| SelectItem::Expr {
            expr: Expr::Identifier(table.columns[i].name.clone()),
            alias: None,
        })
        .collect();
    // The private source replaces the base relation for predicate evaluation.
    // Preserve its physical address just like ordinary planner scans do.
    // Wildcards have already been expanded against the original relation.
    let include_rowid = crate::storage::rowid::demanded()
        && !table.system
        && table.id != 0
        && table.find_column_index("rowid").is_none();
    if include_rowid {
        query.projection.push(SelectItem::Expr {
            expr: Expr::Identifier("ROWID".into()),
            alias: None,
        });
    }
    let mut columns = super::select::single_table_result_columns(&query, &table, Some(&alias))?;
    for (name, expression) in scores {
        columns.push(Column {
            name: name.clone(),
            column_type: ColumnType::Double,
            ..Default::default()
        });
        query.projection.push(SelectItem::Expr {
            expr: expression.clone(),
            alias: Some(name.clone()),
        });
    }
    let providers = super::select::fulltext_row::Providers::at_snapshot(
        db,
        txn,
        &table,
        &query,
        scores.iter().map(|(_, e)| e.clone()).collect(),
    )?;
    let token = format!("\0wb_lock_origin_{}", sources.len());
    columns.push(Column {
        name: token.clone(),
        column_type: ColumnType::LongLong,
        ..Default::default()
    });
    let mut builder = super::cte::CteSpillBuilder::new(columns, db.data_dir().to_path_buf());
    let mut append =
        |origin: crate::storage::DmlRowRef, values: Vec<Value>| -> Result<(), QueryError> {
            if skipped.is_some_and(|set| set.contains(&(sources.len(), origin))) {
                return Ok(());
            }
            if enforce
                && (!crate::engine::rls::row_allowed(
                    db,
                    txn,
                    &table,
                    crate::parser::rls::Command::Select,
                    false,
                    &values,
                )? || (require_update
                    && !crate::engine::rls::row_allowed(
                        db,
                        txn,
                        &table,
                        crate::parser::rls::Command::Update,
                        false,
                        &values,
                    )?))
            {
                return Ok(());
            }
            let mut values = if projected || values.len() == indices.len() {
                values
            } else {
                indices
                    .iter()
                    .map(|&i| values[i].clone())
                    .collect::<Vec<_>>()
            };
            let address = Value::UInt(crate::storage::rowid::for_row(&table, origin)?);
            if include_rowid {
                values.push(address.clone());
            }
            providers.append_scores(origin, &mut values);
            values.push(address);
            builder.push(values)
        };
    if reference.sample.is_some() {
        let (refs, _charge) = super::select::sampling::selected_refs(db, txn, reference)?;
        for origin in refs {
            if let Some(row) = db.dml_candidate_row_at_for_write(&table, origin, txn)? {
                append(row.row_ref, row.values)?;
            }
        }
    } else {
        pass.read(
            db,
            slot,
            &reference.name,
            &table,
            txn,
            projected.then_some(indices.as_slice()),
            |row| append(row.row_ref, row.values),
        )?;
    }
    let name = super::cte::next_inline_derived_name();
    stores.insert(name.clone(), Arc::new(builder.finish()?));
    reference.name = name;
    reference.alias = Some(alias);
    reference.sample = None;
    sources.push(Source { table });
    Ok(token)
}

pub(super) fn has_subquery(stmt: &Select) -> bool {
    stmt.selection.as_ref().is_some_and(expr_has_subquery)
        || stmt.projection.iter().any(select_item_has_subquery)
        || stmt.order_by.iter().any(|o| expr_has_subquery(&o.expr))
}

pub(super) fn has_match(stmt: &Select) -> bool {
    !crate::planner::collect_fulltext_matches_in_select(stmt).is_empty()
        || stmt
            .joins
            .iter()
            .filter_map(|j| j.condition.as_ref())
            .any(|e| {
                crate::parser::visit::any_expr_matching(
                    e,
                    |node| matches!(node, Expr::Function { name, .. } if name == crate::parser::FT_MATCH_FUNCTION),
                    |_| true,
                )
            })
}

pub(super) fn grouped_input(stmt: &Select) -> bool {
    stmt.distinct
        || !stmt.group_by.is_empty()
        || !stmt.grouping_sets.is_empty()
        || stmt.having.is_some()
        || select_projection_has_aggregate(&stmt.projection)
        || stmt
            .order_by
            .iter()
            .any(|o| expr_has_toplevel_aggregate(&o.expr))
}

// A grouped derived table has no one-to-one row provenance. Its
// nonlocking SELECT is a separate query block, never an outer lock target.
pub(super) fn grouped_derived(join: &crate::parser::Join) -> bool {
    !join.lateral
        && matches!(&join.derived, Some(SubQuery::Select(inner))
        if !inner.group_by.is_empty() && !inner.for_update && inner.lock_clause.is_none()
            && inner.rls_security_context.is_none() && inner.rls_expression_settings.is_none())
}

pub(super) fn resolve_sources<'a>(
    db: &Database,
    stmt: &'a Select,
) -> Result<std::borrow::Cow<'a, Select>, QueryError> {
    // Resolve merged columns before adding private provenance fields. The
    // coalesced projection must never expose a token or change lock targets.
    if crate::planner::select_has_join_using_natural(stmt) {
        let mut normalized = stmt.clone();
        crate::planner::resolve_join_using_natural(db, &mut normalized)?;
        // The resolver retains USING for metadata. All user references,
        // wildcard fields and ON predicates are now explicit. Rebinding it
        // against the private sources would include the provenance fields.
        for join in &mut normalized.joins {
            if join.condition.is_some() {
                join.using_columns.clear();
            }
        }
        Ok(std::borrow::Cow::Owned(normalized))
    } else {
        Ok(std::borrow::Cow::Borrowed(stmt))
    }
}

/// Returns a fully consumed result at the snapshot whose participating rows
/// are locked. Re-reading after waits prevents stale joins and unlocked rows
/// from appearing when a concurrent writer changes a join key.
pub(super) fn execute(
    db: &Arc<Database>,
    txn: TxnView,
    stmt: &Select,
    registry: &SessionRegistry,
) -> Result<Option<QueryResponse>, QueryError> {
    let mut literals = super::mem_budget::ScopedCharge::new(0);
    if !stmt.for_update {
        return Ok(None);
    }
    // The provenance path also handles single-table subqueries, including
    // correlated predicates, and re-evaluates them after waiting for locks.
    let has_subquery = has_subquery(stmt);
    let windowed = select_has_window_functions(stmt);
    // Page limits apply to output groups, never to their input locks.
    let grouped = grouped_input(stmt);
    if stmt.from.is_empty() || (stmt.joins.is_empty() && !has_subquery && !windowed && !grouped) {
        return Ok(None);
    }
    let resolved = resolve_sources(db, stmt)?;
    let stmt = resolved.as_ref();
    if stmt.from.len() != 1
        || (stmt.distinct && !windowed && !stmt.joins.is_empty())
        || stmt
            .joins
            .iter()
            .any(|j| j.natural || !j.using_columns.is_empty() || j.lateral)
        || stmt
            .from
            .iter()
            .chain(stmt.joins.iter().map(|j| &j.table))
            .any(|t| t.has_table_function() || t.system_time.is_some() || !t.partitions.is_empty())
    {
        return Err(unsupported());
    }
    crate::planner::validate_select_column_references(db, stmt)?;
    // Rechecking a volatile filter or a fresh sample could add an input
    // after the lock set was fixed, allowing an unlocked row into a frame.
    if (windowed || grouped)
        && (stmt
            .selection
            .iter()
            .chain(stmt.joins.iter().filter_map(|j| j.condition.as_ref()))
            .any(|expr| !crate::planner::expr_is_deterministic(expr))
            || stmt
                .from
                .iter()
                .chain(stmt.joins.iter().map(|j| &j.table))
                .any(|t| t.sample.is_some()))
    {
        return Err(crate::error::catalog::ER_NOT_SUPPORTED_YET
            .error("locking window or grouped queries require repeatable base row predicates"));
    }
    // A frame depends on every participating input row, even with a final
    // LIMIT. Lock and recheck the input, then evaluate the window once on
    // the stable stores, after excluding SKIP LOCKED rows.
    let aggregate = windowed || grouped || crate::planner::select_has_aggregate(db, stmt);
    super::dml::validate_lock_targets(stmt)?;
    if aggregate && super::select::optional_limit_value(stmt.limit.as_ref())? == Some(0) {
        let mut query = stmt.clone();
        query.for_update = false;
        query.lock_clause = None;
        return execute_select(db, txn, query, registry)?
            .materialize()
            .map(Some);
    }
    let clause = stmt
        .lock_clause
        .clone()
        .unwrap_or(crate::parser::LockClause {
            mode: crate::parser::LockClauseMode::ForUpdate,
            wait: crate::parser::LockWaitMode::Default,
            targets: Vec::new(),
        });
    let clauses: Vec<_> = stmt
        .from
        .iter()
        .chain(stmt.joins.iter().map(|join| &join.table))
        .map(|reference| clause.for_reference(reference))
        .collect();
    let literal = !stmt.joins.is_empty() && stmt.derived.as_ref().is_some_and(constant_source);
    if literal && (!clause.targets.is_empty() && clauses[0].is_some() || aggregate) {
        return Err(unsupported());
    }
    // Materialize once per execution. Reuse the typed, spillable relation
    // across lock retries, while rebuilding every physical source.
    let union = match &stmt.derived {
        Some(input) if literal => {
            let mut result = if let Some(result) = integer_union(db, input)? {
                result
            } else {
                let response =
                    super::dispatch::execute_subquery_response(db, txn, input, registry)?;
                super::select::materialize_response_with_spill(
                    response,
                    db.data_dir().to_path_buf(),
                )?
            };
            super::select::publish_derived_columns(
                &stmt.from[0],
                input,
                &stmt.query_hints,
                &mut result.columns,
            )?;
            Some(Arc::new(result))
        }
        _ => None,
    };
    // As with a literal input, materialize once per execution. Keep
    // source slots and lock clauses in the same compact order even when
    // a grouped input sits between two addressable tables.
    let mut grouped_stores = HashMap::new();
    for (i, join) in stmt.joins.iter().enumerate() {
        if !grouped_derived(join) {
            continue;
        }
        if !clause.targets.is_empty() && clauses[i + 1].is_some() {
            return Err(unsupported());
        }
        let input = join.derived.as_ref().expect("grouped derived query");
        let response = super::dispatch::execute_subquery_response(db, txn, input, registry)?;
        let mut result =
            super::select::materialize_response_with_spill(response, db.data_dir().to_path_buf())?;
        super::select::publish_derived_columns(
            &join.table,
            input,
            &stmt.query_hints,
            &mut result.columns,
        )?;
        grouped_stores.insert(i + 1, Arc::new(result));
    }
    let physical_clauses: std::borrow::Cow<'_, [_]> = if grouped_stores.is_empty() {
        std::borrow::Cow::Borrowed(&clauses[usize::from(literal)..])
    } else {
        std::borrow::Cow::Owned(
            clauses
                .iter()
                .enumerate()
                .skip(usize::from(literal))
                .filter(|(slot, _)| !grouped_stores.contains_key(slot))
                .map(|(_, clause)| clause.clone())
                .collect(),
        )
    };
    if physical_clauses.iter().all(Option::is_none) {
        return Err(unsupported());
    }
    let skip_locked = physical_clauses
        .iter()
        .flatten()
        .any(|clause| clause.wait == crate::parser::LockWaitMode::SkipLocked);
    let output_limit = if skip_locked {
        super::select::optional_limit_value(stmt.limit.as_ref())?
    } else {
        None
    };
    let output_offset = if skip_locked {
        super::select::limit_value_or_zero(stmt.offset.as_ref())?
    } else {
        0
    };
    // LIMIT 0 must keep the original empty query, even with OFFSET: widening
    // it would acquire locks for a statement that cannot return any rows.
    let skip_locked = skip_locked && output_limit != Some(0);
    let has_match = has_match(stmt);
    let plan = if !has_match && !aggregate && !has_subquery && !txn.dirty_read {
        super::join_inputs::select_plan(db, stmt, union.as_deref())?
    } else {
        None
    };
    let required = if plan
        .as_ref()
        .is_some_and(|p| p.inputs.iter().any(Option::is_some))
    {
        point_columns(stmt)
    } else {
        None
    };
    let mut locks = locks::JoinedLocks::new();
    loop {
        crate::engine::cancel::check_cancelled()?;
        let (current, _snapshot) = db.session_statement_view_with_guard(
            txn.txn_id,
            txn.isolation,
            (txn.isolation != crate::storage::IsolationLevel::ReadCommitted)
                .then_some(txn.snapshot_scn),
            false,
        );
        let mut query = stmt.clone();
        query.for_update = false;
        query.lock_clause = None;
        if stmt.joins.is_empty() && stmt.derived.is_none() && stmt.from.len() == 1 {
            // Materialize non-correlated subqueries in their original table
            // namespace before replacing the source with a private CTE. In
            // particular an inner unaliased reference to the same base table
            // must never be rebound to the outer CTE's alias by decorrelation.
            let source = &stmt.from[0];
            let table = db.table(&source.name)?;
            let table_name = crate::storage::split_table_name(DEFAULT_DATABASE, &source.name).1;
            let mut materialize = |expr: &mut Expr| -> Result<(), QueryError> {
                if expr_has_subquery(expr)
                    && !super::dml::expr_has_correlated_subquery(
                        db,
                        expr,
                        source.alias.as_deref(),
                        &table_name,
                        &table.columns,
                    )
                {
                    super::dml::materialize_subqueries(db, current, &mut literals, expr)?;
                }
                Ok(())
            };
            if let Some(selection) = &mut query.selection {
                materialize(selection)?;
            }
            for item in &mut query.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    materialize(expr)?;
                }
            }
            for item in &mut query.order_by {
                materialize(&mut item.expr)?;
            }
        }
        if skip_locked && !aggregate {
            query.limit = None;
            query.offset = None;
        }
        expand_projection(db, &mut query)?;
        let visible_width = query.projection.len();
        // Pin one current frontier across the heap and every score provider
        // for lock targets. Sources outside FOR UPDATE OF retain their own
        // consistent read. Rebuild all private stores on the next lock pass.
        let latest = has_match
            .then(|| db.session_statement_view_with_guard(txn.txn_id, txn.isolation, None, false));
        let lock_view = latest.as_ref().map_or(
            TxnView {
                snapshot_scn: u64::MAX,
                ..current
            },
            |v| v.0,
        );
        let scores = if has_match {
            bind_match_columns(db, &mut query)?
        } else {
            Vec::new()
        };
        let mut sources = Vec::new();
        let mut stores = HashMap::new();
        let mut pass =
            super::join_inputs::Pass::new(plan.as_ref(), super::join_inputs::Purpose::Lock);
        if let Some(result) = &union {
            let name = super::cte::next_inline_derived_name();
            stores.insert(name.clone(), result.clone());
            query.from[0].alias = Some(visible_name(&query.from[0]));
            query.from[0].name = name.clone();
            query.from[0].column_aliases.clear();
            query.table = Some(name);
            query.derived = None;
        }
        let references = std::iter::once((&mut query.from[0], &mut query.derived));
        let references = references.chain(
            query
                .joins
                .iter_mut()
                .map(|j| (&mut j.table, &mut j.derived)),
        );
        for (index, (reference, derived)) in references.enumerate().skip(usize::from(literal)) {
            let alias = visible_name(reference);
            if let Some(result) = grouped_stores.get(&index) {
                let name = super::cte::next_inline_derived_name();
                stores.insert(name.clone(), result.clone());
                reference.alias = Some(alias);
                reference.name = name;
                reference.column_aliases.clear();
                *derived = None;
                continue;
            }
            let token = bind_source(
                db,
                if clauses[index].is_some() {
                    lock_view
                } else {
                    current
                },
                reference,
                derived,
                &mut sources,
                &mut stores,
                aggregate.then_some(&locks.skipped),
                clauses[index]
                    .as_ref()
                    .is_some_and(|clause| clause.mode == crate::parser::LockClauseMode::ForUpdate),
                scores.get(index).map_or(&[], Vec::as_slice),
                &mut pass,
                required.as_ref(),
            )?;
            query.projection.push(SelectItem::Expr {
                expr: Expr::CompoundIdentifier(vec![alias, token.clone()]),
                alias: Some(token),
            });
        }
        query.table = Some(query.from[0].name.clone());
        let clauses = &physical_clauses;
        let aggregate_query = aggregate.then(|| {
            let mut final_query = query.clone();
            final_query.projection.truncate(visible_width);
            final_query
        });
        let token_offset = if aggregate {
            query.projection.drain(..visible_width);
            query.distinct = false;
            query.group_by.clear();
            query.grouping_sets.clear();
            query.group_by_modifier = crate::parser::GroupByModifier::None;
            query.having = None;
            query.order_by.clear();
            query.limit = None;
            query.offset = None;
            0
        } else {
            visible_width
        };
        let QueryResponse::ResultSet(mut result) =
            super::cte::with_cte_registry_extended(stores.clone(), || {
                execute_select(db, current, query, registry)?.materialize()
            })?
        else {
            return Err(unsupported());
        };
        let mut pass = locks::Pass::new(db, current, &sources, clauses);
        if skip_locked && !aggregate {
            // A conflict rejects a joined tuple. Removing one of its base
            // rows before the join could manufacture an unmatched outer row.
            pass.select_page(
                &mut locks,
                &mut result.rows,
                token_offset,
                output_offset,
                output_limit,
            )?;
        }
        pass.lock_in_order(
            &mut locks,
            &result.rows,
            token_offset,
            skip_locked && !aggregate,
        )?;
        if pass.changed {
            continue;
        }
        if let Some(query) = aggregate_query {
            return super::cte::with_cte_registry_extended(stores, || {
                execute_select(db, current, query, registry)?
                    .materialize()
                    .map(Some)
            });
        }
        pass.release_unused(&mut locks, &result.rows, token_offset)?;
        result.columns.truncate(visible_width);
        for row in &mut result.rows {
            row.truncate(visible_width);
        }
        return Ok(Some(QueryResponse::ResultSet(result)));
    }
}
