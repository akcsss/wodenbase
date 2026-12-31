//! A correlated equality buried in an OR or a joined EXISTS can leave
//! Apply scanning an entire relation for every distinct outer key. Reuse
//! the normal IN executor, including its comparison domains, spillable
//! grouping and statement-local memory accounting.
use super::*;
use crate::engine::executor::mem_budget;

// Removing the equality can expose rows previously rejected by that
// test. Require compatible domains throughout the remaining predicates,
// so that materialization cannot introduce extra conversion warnings.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Domain {
    Integer,
    Text,
    Predicate,
}

fn domain(expr: &Expr, column: &impl Fn(&str, &str) -> Option<ColumnType>) -> Option<Domain> {
    use crate::parser::Literal;
    use Domain::*;
    let value = |v: &Value| match v {
        Value::Int(_) | Value::UInt(_) => Some(Integer),
        Value::String(_) | Value::SmallString(_) => Some(Text),
        _ => None,
    };
    let classify = |e: &Expr| domain(e, column);
    match expr {
        Expr::CompoundIdentifier(_) => {
            let (alias, name) = qualified(expr)?;
            match column(alias, name)? {
                ColumnType::Tiny
                | ColumnType::Short
                | ColumnType::MediumInt
                | ColumnType::Long
                | ColumnType::LongLong => Some(Integer),
                ColumnType::VarString => Some(Text),
                _ => None,
            }
        }
        Expr::Placeholder(index) => value(&crate::engine::params::current_param(*index)?),
        Expr::Literal(Literal::Int(_) | Literal::UInt(_) | Literal::Bool(_)) => Some(Integer),
        Expr::Literal(Literal::String(_)) => Some(Text),
        Expr::BoundValue(v) => value(v),
        Expr::IsNull(e) | Expr::IsNotNull(e) => classify(e).map(|_| Predicate),
        Expr::InList { expr, list, .. } => {
            let target = classify(expr)?;
            list.iter()
                .all(|item| classify(item) == Some(target))
                .then_some(Predicate)
        }
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => (classify(left)? == classify(right)?).then_some(Predicate),
        Expr::Binary {
            left,
            op: BinaryOp::And | BinaryOp::Or,
            right,
        } => (classify(left)? == Predicate && classify(right)? == Predicate).then_some(Predicate),
        Expr::Function {
            name,
            args,
            distinct: false,
        } => {
            let values = if name.eq_ignore_ascii_case("IF")
                && args.len() == 3
                && classify(&args[0])? == Predicate
            {
                &args[1..]
            } else if name.eq_ignore_ascii_case("IFNULL") || name.eq_ignore_ascii_case("COALESCE") {
                args.as_slice()
            } else {
                return None;
            };
            let target = classify(values.first()?)?;
            values[1..]
                .iter()
                .all(|e| classify(e) == Some(target))
                .then_some(target)
        }
        _ => None,
    }
}

fn qualified(expr: &Expr) -> Option<(&str, &str)> {
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let [alias, name] = parts.as_slice() else {
        return None;
    };
    Some((alias, name))
}

pub(super) fn build(
    db: &Arc<Database>,
    sub: &Select,
    row: &PlanRow,
    examined: u64,
) -> Option<Arc<Vec<Expr>>> {
    // Do not introduce a grouping pass for short lookups or when there
    // was no observable work sample. This is a cost gate only.
    if examined < 256
        || sub.from.len() != 1
        || sub.derived.is_some()
        || sub.values.is_some()
        || sub.json_table.is_some()
        || sub.limit.is_some()
        || sub.offset.is_some()
        || sub.having.is_some()
        || !sub.group_by.is_empty()
        || !sub.grouping_sets.is_empty()
        || !sub.order_by.is_empty()
        || !sub.named_windows.is_empty()
        || sub.sql_calc_found_rows
        || sub.rls_security_context.is_some()
        || sub.rls_expression_settings.is_some()
        || !matches!(
            sub.projection.as_slice(),
            [SelectItem::Expr {
                expr: Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_),
                ..
            }]
        )
        || sub
            .joins
            .iter()
            .any(|j| j.derived.is_some() || j.lateral || j.natural || !j.using_columns.is_empty())
    {
        return None;
    }
    let filter = sub.selection.as_ref()?;

    let mut sources = Vec::new();
    for r in sub.from.iter().chain(sub.joins.iter().map(|j| &j.table)) {
        if r.sample.is_some()
            || r.has_table_function()
            || r.system_time.is_some()
            || !r.column_aliases.is_empty()
        {
            return None;
        }
        let t = db.table(&r.name).ok()?;
        if t.system || t.row_security.enabled {
            return None;
        }
        sources.push((r.alias.as_deref().unwrap_or(&t.name).to_owned(), t));
    }
    let column = |alias: &str, name: &str| {
        if let Some((_, table)) = sources.iter().find(|(a, _)| a.eq_ignore_ascii_case(alias)) {
            Some(table.live_column(name)?.data_type.column_type())
        } else {
            Some(resolve_plan_field(row, Some(alias), name).ok()?.column_type)
        }
    };
    if domain(filter, &column) != Some(Domain::Predicate)
        || sub
            .joins
            .iter()
            .filter_map(|j| j.condition.as_ref())
            .any(|e| domain(e, &column) != Some(Domain::Predicate))
    {
        return None;
    }
    // At most one distinct group per source key, even when a join
    // multiplies rows. Keep the original Apply if both the grouped result
    // and its hash lookup are unlikely to fit the subquery memo grant.
    let grant = mem_budget::current_budget()
        .map_or_else(mem_budget::query_mem_limit_bytes, |b| b.limit())
        / 4;
    let pair = |inner: &Expr, outer: &Expr| {
        let (a, k) = qualified(inner)?;
        let (b, col) = qualified(outer)?;
        if sources.iter().any(|(name, _)| name.eq_ignore_ascii_case(b)) {
            return None;
        }
        let (_, table) = sources
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(a))?;
        let rows = (i128::from(table.stats.row_count)
            + i128::from(db.table_live_row_delta(table.id)))
        .max(0);
        if rows == 0 || rows > i128::from(examined) * 64 || rows * 256 > grant as i128 {
            return None;
        }
        let key = &table.columns[table.column_index(k).ok()?];
        let field = resolve_plan_field(row, Some(b), col).ok()?;
        if !key.data_type.is_integer()
            || !matches!(
                field.column_type,
                ColumnType::Tiny
                    | ColumnType::Short
                    | ColumnType::MediumInt
                    | ColumnType::Long
                    | ColumnType::LongLong
            )
            || field.source.flags
                & (crate::mysql::protocol::ENUM_FLAG | crate::mysql::protocol::SET_FLAG)
                != 0
        {
            return None;
        }
        Some((inner.clone(), outer.clone()))
    };
    let equality = |e: &Expr| {
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = e
        else {
            return None;
        };
        pair(left, right).or_else(|| pair(right, left))
    };
    let mut rest = planner::expr_conjuncts(filter);
    let (position, pairs) = rest.iter().enumerate().find_map(|(pos, term)| {
        let pairs = if let Expr::Binary {
            left,
            op: BinaryOp::Or,
            right,
        } = term
        {
            let a = equality(left)?;
            let b = equality(right)?;
            if a.0 != b.0 {
                return None;
            }
            vec![a, b]
        } else {
            vec![equality(term)?]
        };
        Some((pos, pairs))
    })?;
    rest.remove(position);
    let mut inner = sub.clone();
    inner.selection = planner::combine_conjuncts(rest.into_iter().cloned().collect());
    // Other outer references (e.g. in a join condition) stay in the
    // subquery and therefore remain part of the IN memo's binding key.
    let probes = pairs
        .into_iter()
        .map(|(key, value)| {
            inner.projection = vec![SelectItem::Expr {
                expr: key.clone(),
                alias: None,
            }];
            inner.group_by = vec![key];
            Expr::InSubquery {
                expr: Box::new(value),
                subquery: Box::new(inner.clone()),
                negated: false,
            }
        })
        .collect();
    Some(Arc::new(probes))
}
