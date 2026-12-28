//! For a small unordered page, test extremality with an indexed anti join.
//! The witness side must see the entire group, even rows that fail the
//! candidate's WHERE clause or have no matching lookup.
use super::*;
use crate::parser::{boolean::collect_expr_conjuncts, Join, UnaryOp};
use crate::storage::{TableSchema, TxnView};

// A constant conjunct may already have moved through the wildcard.
fn tautology(expr: &Expr) -> bool {
    matches!(expr, Expr::Binary {left, op: BinaryOp::Eq,right}
        if left==right && matches!(**left,Expr::Literal(Literal::Int(_) | Literal::UInt(_))))
}

fn driver_table(inner: &Select) -> Option<&TableRef> {
    let Some(sub) = &inner.derived else {
        return inner.from.first();
    };
    let s = sub.as_select()?;
    if !ordinary(s)
        || s.derived.is_some()
        || !s.joins.is_empty()
        || !s.group_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.inlined_cte
        || !matches!(
            s.projection.as_slice(),
            [SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)]
        )
    {
        return None;
    }
    if s.selection.as_ref().is_some_and(|f| !tautology(f)) {
        return None;
    }
    s.from.first()
}

// Prove the complete two-column relationship, including which aggregate
// output is compared with which original column. No residual is discarded.
fn witness(
    db: &Database,
    inner: &Select,
    base: &TableRef,
    alias: &str,
) -> Option<(Join, String, String)> {
    let [join] = inner.joins.as_slice() else {
        return None;
    };
    let group = join.derived.as_ref()?.as_select()?;
    let [key] = group.group_by.as_slice() else {
        return None;
    };
    if group.inlined_cte
        || group.selection.is_some()
        || group.from[0].name != base.name
        || group.projection.len() != 2
    {
        return None;
    }
    let key = direct_column_name(key)?;
    let mut outputs = HashMap::new();
    let mut rank = None;
    for item in &group.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        let (col, op) = match expr {
            Expr::Function {
                name,
                args,
                distinct: false,
            } => {
                let [arg] = args.as_slice() else { return None };
                let col = direct_column_name(arg)?;
                rank = Some(col.clone());
                let op = if name.eq_ignore_ascii_case("max") {
                    BinaryOp::Gt
                } else if name.eq_ignore_ascii_case("min") {
                    BinaryOp::Lt
                } else {
                    return None;
                };
                (col, op)
            }
            _ if direct_column_name(expr)? == key => (key.clone(), BinaryOp::Eq),
            _ => return None,
        };
        outputs.insert(output_name(item)?, (col, op));
    }
    let rank = rank?;
    let table = grouped::schema(db, base)?;
    if key == rank
        || !table.live_column(&rank)?.data_type.is_integer()
        || !table
            .iter_queryable_indexes()
            .any(|i| supports_probe(i, &key, &rank))
    {
        return None;
    }
    let row = inner.from[0].optimizer_hint_name().to_ascii_lowercase();
    let other = join.table.optimizer_hint_name().to_ascii_lowercase();
    if other == alias {
        return None;
    }
    let mut terms = vec![];
    for filter in inner.selection.iter().chain(join.condition.iter()) {
        collect_expr_conjuncts(filter, &mut terms);
    }
    let mut on = vec![];
    for term in terms {
        if tautology(term) {
            continue;
        }
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = term
        else {
            return None;
        };
        let (mut l, mut r) = (field(left)?, field(right)?);
        if l.0 == other {
            std::mem::swap(&mut l, &mut r);
        }
        let (col, op) = outputs.remove(&r.1)?;
        if l.0 != row || r.0 != other || l.1 != col {
            return None;
        }
        on.push(Expr::Binary {
            left: Box::new(column(&other, &col)),
            op,
            right: Box::new(column(alias, &col)),
        });
    }
    if !outputs.is_empty() {
        return None;
    }
    let mut anti = join.clone();
    anti.table = base.clone();
    anti.table.alias = Some(other);
    anti.derived = None;
    anti.join_type = JoinType::Anti;
    anti.condition = combine_conjuncts(on);
    Some((anti, key, rank))
}

fn column(owner: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![owner.to_owned(), name.to_owned()])
}

// A mixed string/integer comparison can publish a truncation warning even
// on a row beyond the page. Check just that column in this statement view,
// in small ranges to bound deferred MVCC reads. Never rely on statistics.
pub(super) fn clean_numeric_column(
    db: &Database,
    txn: TxnView,
    schema: &TableSchema,
    name: &str,
) -> Result<bool, crate::types::QueryError> {
    let idx = schema.column_index(name)?;
    let strict = crate::engine::expr::strict_numeric_conversion_is_error();
    let pages = db.heap_page_count_for_storage(schema.id)?;
    for lo in (0..pages).step_by(128) {
        crate::engine::cancel::check_cancelled()?;
        let mut clean = true;
        db.scan_rows_columns_storage_streaming_range(
            schema,
            schema.id,
            txn,
            &[idx],
            lo,
            (lo + 128).min(pages),
            |row| {
                clean &= matches!(row[0], Value::Null)
                    || crate::types::value_str(&row[0]).is_some_and(|s| {
                        !(strict && s.is_empty())
                            && crate::util::decimal::parse_lenient_f64(s).clean
                    });
                Ok(())
            },
        )?;
        if !clean {
            return Ok(false);
        }
    }
    Ok(true)
}

// Normalization has already converted null-rejecting outer joins to
// inner joins. Exactly one required lookup can be repeated safely when
// ordinary equalities cover a complete key and use only the driver.
fn required_lookup<'a>(
    outer: &'a Select,
    scope: &Scope,
    alias: &str,
    filter: &Expr,
    covered_keys: &[bool],
    consumed: Option<usize>,
) -> Option<(&'a Join, Option<String>)> {
    let mut joins = outer
        .joins
        .iter()
        .enumerate()
        .filter(|(idx, j)| j.join_type == JoinType::Inner && Some(*idx) != consumed);
    let (idx, join) = joins.next()?;
    if joins.next().is_some() || !covered_keys[idx] || join.derived.is_some() {
        return None;
    }
    let name = join.table.optimizer_hint_name().to_ascii_lowercase();
    let mut deps = Required::default();
    mark(&mut deps, join.condition.as_ref()?);
    mark(&mut deps, filter);
    if !deps.bare.is_empty() || deps.qualified.keys().any(|n| n != alias && n != &name) {
        return None;
    }
    let mut check = None;
    let mut terms = vec![];
    collect_expr_conjuncts(filter, &mut terms);
    for term in terms {
        if safe_filter(scope, term) {
            continue;
        }
        if let Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } = term
        {
            if safe_filter(scope, expr) {
                continue;
            }
        }
        let Expr::Binary {
            left,
            op: BinaryOp::Eq | BinaryOp::NotEq,
            right,
        } = term
        else {
            return None;
        };
        let (left, right) = if field(left).is_some() {
            (left, right)
        } else {
            (right, left)
        };
        let (owner, col) = field(left)?;
        if owner != alias
            || !matches!(
                domain(scope, left),
                Some(Domain::CollatedCharString { .. } | Domain::CollatedString { .. })
            )
            || !matches!(literal(right), Some(Domain::Int))
            || check.as_ref().is_some_and(|prior| prior != &col)
        {
            return None;
        }
        check = Some(col);
    }
    Some((join, check))
}

fn supports_probe(index: &crate::storage::schema::IndexSchema, key: &str, rank: &str) -> bool {
    index.predicate.is_none()
        && !index.has_prefix_columns()
        && !index.has_expression_parts()
        && !index.has_multi_valued_parts()
        && matches!(index.columns.as_slice(), [first, second, ..]
            if first.eq_ignore_ascii_case(key) && second.eq_ignore_ascii_case(rank))
}

pub(super) struct Proof {
    key: String,
    rank: String,
    pub(super) numeric_guard: Option<String>,
}

impl Proof {
    pub(super) fn accepts(&self, candidate: &planner::PhysicalPlan) -> bool {
        use planner::PhysicalPlan::*;
        planner::plan_any(candidate, &mut |node| match node {
            // A hash probe may visit every row in a hot group. Both sides
            // read the same table and the required lookup cannot multiply
            // rows. Budget pairs using the unfiltered size on both sides.
            HashJoin {
                join_type: JoinType::Anti,
                right,
                ..
            } => {
                let rows = planner::estimated_rows(right);
                rows * rows <= crate::engine::executor::vec::batch::DEFAULT_BATCH_ROWS as f64
            }
            // An index on just the grouping key cannot bound the range.
            IndexNestedLoopJoin {
                join_type: JoinType::Anti,
                right_index,
                eq_prefix_len,
                ..
            } => *eq_prefix_len == 1 && supports_probe(right_index, &self.key, &self.rank),
            _ => false,
        })
    }
}

// A single monotone extremum comparison over a complete group is
// existential. The same comparison on the latest row would be incorrect.
// Consume the group only when no projection, other predicate or later
// lookup needs it. Each witness must see the original unfiltered table.
pub(super) fn membership(
    db: &Database,
    outer: &Select,
    required: &Required,
    covered: &[bool],
    idx: usize,
) -> Option<(Join, Expr)> {
    let join = outer.joins.get(idx)?;
    let group = join.derived.as_ref()?.as_select()?;
    let [group_key] = group.group_by.as_slice() else {
        return None;
    };
    let alias = join.table.optimizer_hint_name().to_ascii_lowercase();
    if !covered[idx]
        || group.selection.is_some()
        || group.inlined_cte
        || !required.bare.is_empty()
        || required.all.contains(&alias)
        || required.qualified.contains_key(&alias)
    {
        return None;
    }
    let mut deps = Required::default();
    for j in &outer.joins[idx + 1..] {
        mark(&mut deps, j.condition.as_ref()?);
    }
    if deps.qualified.contains_key(&alias) || !deps.bare.is_empty() {
        return None;
    }
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = join.condition.as_ref()?
    else {
        return None;
    };
    let (key, driver) = if field(left)?.0 == alias {
        (left, right)
    } else {
        (right, left)
    };
    if !field(driver)?
        .0
        .eq_ignore_ascii_case(outer.from[0].optimizer_hint_name())
    {
        return None;
    }
    let key_name = direct_column_name(group_key)?;
    // grouped_source already proved that all names are unique, and
    // every output is a grouping column or a direct extremum.
    let output_expr = |name: &str| {
        group.projection.iter().find_map(|item| {
            let SelectItem::Expr { expr, .. } = item else {
                return None;
            };
            (output_name(item)?.as_str() == name).then_some(expr)
        })
    };
    if direct_column_name(output_expr(&field(key)?.1)?)? != key_name {
        return None;
    }
    let base = &group.from[0];
    let schema = grouped::schema(db, base)?;
    if !schema.iter_queryable_indexes().any(|i| {
        i.predicate.is_none()
            && !i.has_expression_parts()
            && !i.has_prefix_columns()
            && !i.has_multi_valued_parts()
            && i.columns
                .first()
                .is_some_and(|c| c.eq_ignore_ascii_case(&key_name))
    }) {
        return None;
    }
    let mut terms = vec![];
    collect_expr_conjuncts(outer.selection.as_ref()?, &mut terms);
    let mut remaining = vec![];
    let mut witness = None;
    for term in terms {
        let mut refs = Required::default();
        mark(&mut refs, term);
        if !refs.qualified.contains_key(&alias) {
            remaining.push(term.clone());
            continue;
        }
        let Expr::Binary { left, op, right } = term else {
            return None;
        };
        let (output, op, bound) = if field(left).is_some() {
            (left, *op, right)
        } else {
            (right, crate::parser::boolean::flip_cmp(*op), left)
        };
        if witness.is_some() || !matches!(literal(bound), Some(Domain::Int)) {
            return None;
        }
        let Expr::Function {
            name,
            args,
            distinct: false,
        } = output_expr(&field(output)?.1)?
        else {
            return None;
        };
        if !(name.eq_ignore_ascii_case("MAX") && matches!(op, BinaryOp::Gt | BinaryOp::GtEq)
            || name.eq_ignore_ascii_case("MIN") && matches!(op, BinaryOp::Lt | BinaryOp::LtEq))
        {
            return None;
        }
        let [arg] = args.as_slice() else { return None };
        let metric = direct_column_name(arg)?;
        if !schema.live_column(&metric)?.data_type.is_integer() {
            return None;
        }
        witness = Some(Expr::Binary {
            left: Box::new(column(&alias, &metric)),
            op,
            right: bound.clone(),
        });
    }
    let mut semi = join.clone();
    semi.table = base.clone();
    semi.table.alias = Some(alias.clone());
    semi.derived = None;
    semi.join_type = JoinType::Semi;
    semi.condition = combine_conjuncts(vec![
        Expr::Binary {
            left: driver.clone(),
            op: BinaryOp::Eq,
            right: Box::new(column(&alias, &key_name)),
        },
        witness?,
    ]);
    Some((semi, combine_conjuncts(remaining)?))
}

pub(super) fn rewrite(
    db: &Database,
    outer: &Select,
    scope: &Scope,
    covered_keys: &[bool],
    inner: &mut Select,
    membership: Option<(usize, Join)>,
    filter: &Expr,
) -> Option<Proof> {
    let alias = outer.from[0].optimizer_hint_name().to_ascii_lowercase();
    let base = driver_table(inner)?.clone();
    let (anti, key, rank) = witness(db, inner, &base, &alias)?;
    let (lookup, check) = required_lookup(
        outer,
        scope,
        &alias,
        filter,
        covered_keys,
        membership.as_ref().map(|(i, _)| *i),
    )?;
    let row = inner.from[0].optimizer_hint_name();
    for item in &mut inner.projection {
        let SelectItem::Expr { expr, alias: label } = item else {
            return None;
        };
        let (owner, col) = field(expr)?;
        if !owner.eq_ignore_ascii_case(row)
            || label
                .as_ref()
                .is_some_and(|l| !l.eq_ignore_ascii_case(&col))
        {
            return None;
        }
        let Expr::CompoundIdentifier(parts) = expr else {
            return None;
        };
        parts[0] = alias.clone();
    }
    inner.table = Some(base.name.clone());
    inner.from[0] = base;
    inner.from[0].alias = Some(alias.clone());
    inner.derived = None;
    inner.joins.clear();
    if lookup
        .table
        .optimizer_hint_name()
        .eq_ignore_ascii_case(anti.table.optimizer_hint_name())
    {
        return None;
    }
    inner.joins.push(lookup.clone());
    if let Some((_, semi)) = membership {
        if semi
            .table
            .optimizer_hint_name()
            .eq_ignore_ascii_case(anti.table.optimizer_hint_name())
        {
            return None;
        }
        inner.joins.push(semi);
    }
    inner.joins.push(anti);
    // Ordinary equality with the grouped output would reject both NULL
    // grouping keys and NULL extrema. Strict inequality keeps every tie.
    inner.selection = combine_conjuncts(vec![
        filter.clone(),
        Expr::IsNotNull(Box::new(column(&alias, &key))),
        Expr::IsNotNull(Box::new(column(&alias, &rank))),
    ]);
    Some(Proof {
        key,
        rank,
        numeric_guard: check,
    })
}

// A unique (group, rank) means that the candidate itself is the only
// possible witness at its rank. Check the aggregate's filter on that row,
// then reject it if a better qualifying row exists *anywhere* in its group.
// Outer range restrictions must never be copied to the witness side.
pub(crate) fn correlated_extreme(db: &Database, stmt: &mut Select) {
    if let Some(next) = filtered_extreme(db, stmt).or_else(|| counted_extreme(db, stmt)) {
        *stmt = next;
    }
}

// COUNT over a page-free input never consumes the payload of a unique
// LEFT lookup. Keep the original join if it can multiply rows, if the
// filter references its columns or if its key postdates the snapshot.
fn counted_extreme(db: &Database, stmt: &Select) -> Option<Select> {
    let mut inner = merge::extremum_count_input(db, stmt)?.clone();
    let clock = crate::engine::expr::bind_clock_ranges(inner.selection.as_mut()?);
    let mut flat = filtered_extreme(db, &inner)?;
    let lookup = flat.joins.last()?;
    let schema = grouped::schema(db, &lookup.table)?;
    if schema.primary_definition_scn != 0
        || schema
            .iter_queryable_indexes()
            .any(|i| i.unique && i.readable_from_scn != 0)
    {
        return None;
    }
    let owner = flat.from[0].optimizer_hint_name().to_ascii_lowercase();
    let other = lookup.table.optimizer_hint_name().to_ascii_lowercase();
    let input = source(db, &lookup.table, None)?;
    let scope = Scope::from([
        (owner.clone(), source(db, &flat.from[0], None)?.columns),
        (other.clone(), input.columns),
    ]);
    let mut refs = Required::default();
    mark(&mut refs, flat.selection.as_ref()?);
    if !refs.bare.is_empty()
        || refs.qualified.keys().any(|q| q != &owner)
        || !covered(&scope, &other, &input.keys, lookup.condition.as_ref()?)
    {
        return None;
    }
    flat.joins.pop();
    flat.projection.clone_from(&stmt.projection);
    flat.order_by.clear();
    planner::validate_select_column_references(db, &flat).ok()?;
    if clock {
        crate::engine::cache::take_query_hint();
    }
    Some(flat)
}

fn filtered_extreme(db: &Database, stmt: &Select) -> Option<Select> {
    let filter = stmt.selection.as_ref()?;
    if !visit::value_expr_contains_subquery(filter)
        || stmt.derived.is_some()
        || !stmt.group_by.is_empty()
        || stmt.from.len() != 1
        || stmt
            .joins
            .iter()
            .any(|j| j.join_type != JoinType::Left || j.derived.is_some())
    {
        return None;
    }
    let mut terms = vec![];
    collect_expr_conjuncts(filter, &mut terms);
    let idx = terms.iter().position(|e| {
        matches!(e, Expr::Binary {op:BinaryOp::Eq,right,..} if matches!(&**right,Expr::Subquery(_)))
    })?;
    let Expr::Binary { left, right, .. } = terms.remove(idx) else {
        return None;
    };
    let Expr::Subquery(inner) = right.as_ref() else {
        return None;
    };
    let (owner, rank) = field(left)?;
    let base = &stmt.from[0];
    if !owner.eq_ignore_ascii_case(base.optimizer_hint_name())
        || !ordinary(inner)
        || inner.derived.is_some()
        || !inner.joins.is_empty()
        || !inner.group_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.inlined_cte
        || inner.from[0].name != base.name
    {
        return None;
    }
    let local = inner.from[0].optimizer_hint_name();
    if local.eq_ignore_ascii_case(&owner) {
        return None;
    }
    let schema = grouped::schema(db, base)?;
    if schema.primary_definition_scn != 0 || !schema.live_column(&rank)?.data_type.is_integer() {
        return None;
    }
    let inner_column = |e: &Expr| match e {
        Expr::Identifier(n) => Some(n.to_ascii_lowercase()),
        _ => field(e)
            .filter(|(q, _)| q.eq_ignore_ascii_case(local))
            .map(|(_, n)| n),
    };
    let [SelectItem::Expr {
        expr:
            Expr::Function {
                name,
                args,
                distinct: false,
            },
        ..
    }] = inner.projection.as_slice()
    else {
        return None;
    };
    let [arg] = args.as_slice() else { return None };
    if inner_column(arg)? != rank {
        return None;
    }
    let op = if name.eq_ignore_ascii_case("MAX") {
        BinaryOp::Gt
    } else if name.eq_ignore_ascii_case("MIN") {
        BinaryOp::Lt
    } else {
        return None;
    };
    let mut predicates = vec![];
    collect_expr_conjuncts(inner.selection.as_ref()?, &mut predicates);
    let mut group = None;
    let mut residual = vec![];
    for term in predicates {
        if let Expr::Binary {
            left: a,
            op: BinaryOp::Eq,
            right: b,
        } = term
        {
            let key = |l: &Expr, r: &Expr| {
                let n = inner_column(l)?;
                (field(r)? == (owner.clone(), n.clone())).then_some(n)
            };
            if let Some(n) = key(a, b).or_else(|| key(b, a)) {
                if group.replace(n).is_some() {
                    return None;
                }
                continue;
            }
        }
        let mut bound = term.clone();
        visit::try_rewrite_value_expr::<()>(&mut bound, |node| match node {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let n = inner_column(node).ok_or(())?;
                schema.live_column(&n).ok_or(())?;
                *node = column(&owner, &n);
                Ok(false)
            }
            _ => Ok(true),
        })
        .ok()?;
        residual.push(bound);
    }
    let group = group?;
    if group == rank
        || !schema.iter_queryable_indexes().any(|i| {
            i.unique
                && i.readable_from_scn == 0
                && i.columns.len() == 2
                && supports_probe(i, &group, &rank)
        })
    {
        return None;
    }
    let alias = "__extreme_witness";
    if owner == alias
        || stmt
            .joins
            .iter()
            .any(|j| j.table.optimizer_hint_name().eq_ignore_ascii_case(alias))
    {
        return None;
    }
    let mut outer = stmt.clone();
    outer.selection = combine_conjuncts(terms.into_iter().cloned().collect());
    if !ordinary_block(&outer)
        || outer.inlined_cte
        || outer.merged_output.is_some()
        || outer
            .projection
            .iter()
            .any(|p| !matches!(p,SelectItem::Expr{expr,..} if repeatable_aggregate_filter(expr)))
        || outer.order_by.iter().any(|o| field(&o.expr).is_none())
    {
        return None;
    }
    let mut refs = Required::default();
    visit::visit_select(&mut refs, &outer);
    if !refs.bare.is_empty() || refs.qualified.contains_key(alias) {
        return None;
    }
    let mut scope = Scope::from([(owner.clone(), source(db, base, None)?.columns)]);
    domain(&scope, &column(&owner, &group))?;
    // A large unfiltered outer should keep the grouped scan. Only admit a
    // selective, typed driver restriction. Estimates control cost, not truth.
    let selection = outer.selection.as_ref()?;
    let total = schema.stats.row_count as f64;
    if !planner::expr_is_deterministic(selection)
        || total < 256.0
        || planner::estimate_filter_rows(&schema, selection, total) > total * 0.25
        || refs.qualified.keys().any(|n| {
            n != &owner
                && !stmt
                    .joins
                    .iter()
                    .any(|j| n.eq_ignore_ascii_case(j.table.optimizer_hint_name()))
        })
    {
        return None;
    }
    for j in &stmt.joins {
        let other = j.table.optimizer_hint_name().to_ascii_lowercase();
        scope.insert(other, source(db, &j.table, None)?.columns);
        if !safe_filter(&scope, j.condition.as_ref()?) {
            return None;
        }
    }
    // The duplicated predicate must be total; do not change evaluation
    // counts of volatile calls, conversions, or diagnostic-producing code.
    for expr in &residual {
        if !simple_membership(&scope, expr) {
            return None;
        }
    }
    let mut on = vec![];
    for (n, op) in [(&group, BinaryOp::Eq), (&rank, op)] {
        on.push(Expr::Binary {
            left: Box::new(column(alias, n)),
            op,
            right: Box::new(column(&owner, n)),
        });
    }
    temporal_presence(&mut residual, &scope);
    let mut keep = Vec::new();
    crate::parser::boolean::split_conjuncts_owned(outer.selection.take()?, &mut keep);
    keep.push(Expr::IsNotNull(Box::new(column(&owner, &group))));
    keep.push(Expr::IsNotNull(Box::new(column(&owner, &rank))));
    for mut e in residual {
        keep.push(e.clone());
        visit::rewrite_value_expr(&mut e, |node| {
            if let Expr::CompoundIdentifier(parts) = node {
                parts[0] = alias.into();
            }
            true
        });
        on.push(e);
    }
    let mut witness = base.clone();
    witness.alias = Some(alias.into());
    temporal_presence(&mut keep, &scope);
    outer.selection = combine_conjuncts(keep);
    outer.joins.insert(
        0,
        Join {
            table: witness,
            join_type: JoinType::Anti,
            condition: combine_conjuncts(on),
            using_columns: vec![],
            natural: false,
            derived: None,
            straight: false,
            lateral: false,
        },
    );
    Some(outer)
}

fn simple_membership(scope: &Scope, e: &Expr) -> bool {
    match e {
        Expr::IsNotNull(arg) => domain(scope, arg).is_some(),
        Expr::Binary {
            left,
            op: BinaryOp::Or | BinaryOp::And,
            right,
        } => simple_membership(scope, left) && simple_membership(scope, right),
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => simple_membership(scope, expr),
        Expr::Function { name, .. } => {
            name.eq_ignore_ascii_case("ISNULL")
                && !crate::engine::expr::is_stored_function_name(name)
                && safe_filter(scope, e)
        }
        Expr::Binary { left, op, right } if crate::parser::boolean::is_comparison!(*op) => {
            let numeric = |x: &Expr| {
                matches!(
                    domain(scope, x).or_else(|| literal(x)),
                    Some(Domain::Int | Domain::UInt)
                )
            };
            numeric(left) && numeric(right)
        }
        _ => false,
    }
}

/// An ordered driver may stop probing a strict anti range once the page
/// fills. Only allow joined comparisons with identical key domains and
/// right-side tests that cannot raise diagnostics on an unvisited row.
pub(crate) fn ordered_anti(db: &Database, s: &Select) -> bool {
    let Some(join) = s.joins.first() else {
        return false;
    };
    if join.join_type != JoinType::Anti
        || join.derived.is_some()
        || s.derived.is_some()
        || s.from.len() != 1
        || join.table.name != s.from[0].name
        || s.joins
            .iter()
            .skip(1)
            .any(|j| j.join_type != JoinType::Left)
    {
        return false;
    }
    let mut scope = Scope::new();
    for t in [&s.from[0], &join.table] {
        let Some(base) = source(db, t, None) else {
            return false;
        };
        scope.insert(t.optimizer_hint_name().to_ascii_lowercase(), base.columns);
    }
    let Some(on) = join.condition.as_ref() else {
        return false;
    };
    let mut terms = Vec::new();
    collect_expr_conjuncts(on, &mut terms);
    let mut range = false;
    for e in terms {
        match e {
            Expr::Binary {
                left,
                op: op @ (BinaryOp::Eq | BinaryOp::Gt | BinaryOp::Lt),
                right,
            } if domain(&scope, left).is_some_and(|d| Some(d) == domain(&scope, right)) => {
                range |= *op != BinaryOp::Eq;
            }
            _ if simple_membership(&scope, e) => (),
            _ => return false,
        }
    }
    range
}

// A DATE/DATETIME always has nonempty text, including zero and incomplete
// calendar values. After a proven NOT NULL check the default TRIM cannot
// make that text empty. Keep the null test in place for SQL short circuit
// and expose the subsequent range to the ordinary Zone Map compiler.
fn temporal_presence(terms: &mut Vec<Expr>, scope: &Scope) {
    fn unary<'a>(e: &'a Expr, expected: &str) -> Option<&'a Expr> {
        let Expr::Function {
            name,
            args,
            distinct: false,
        } = e
        else {
            return None;
        };
        let [arg] = args.as_slice() else { return None };
        (name.eq_ignore_ascii_case(expected) && !crate::engine::expr::is_stored_function_name(name))
            .then_some(arg)
    }
    let mut present = HashSet::new();
    terms.retain_mut(|e| {
        if let Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } = e
        {
            if let Some(arg) = unary(expr, "ISNULL") {
                if matches!(domain(scope, arg), Some(Domain::Date | Domain::DateTime)) {
                    *e = Expr::IsNotNull(Box::new(arg.clone()));
                }
            }
        }
        match e {
            Expr::IsNotNull(arg)
                if matches!(domain(scope, arg), Some(Domain::Date | Domain::DateTime)) =>
            {
                if let Some(key) = field(arg) {
                    return present.insert(key);
                }
            }
            Expr::Binary {
                left,
                op: BinaryOp::Gt,
                right,
            } if !present.is_empty()
                && matches!(
                    crate::engine::expr::expr_literal_value(right),
                    Some(Value::Int(0) | Value::UInt(0))
                ) =>
            {
                if let Some(checked) = unary(left, "LENGTH").or_else(|| unary(left, "OCTET_LENGTH"))
                {
                    let arg = unary(checked, "TRIM").unwrap_or(checked);
                    if field(arg).is_some_and(|key| present.contains(&key)) {
                        if matches!(**right, Expr::Placeholder(_)) {
                            crate::engine::cache::take_query_hint();
                        }
                        return false;
                    }
                }
            }
            _ => (),
        }
        true
    });
}
