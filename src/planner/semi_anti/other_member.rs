//! A row that belongs to the inner population has a different peer iff
//! its non-NULL group occurs more than once. Preserve the surrounding OR
//! and let the existing batch IN operator materialize the duplicate keys.
use super::*;

fn column<'a>(expr: &'a Expr, alias: &str) -> Option<&'a str> {
    let Expr::CompoundIdentifier(parts) = expr else {
        return None;
    };
    let [owner, name] = parts.as_slice() else {
        return None;
    };
    owner.eq_ignore_ascii_case(alias).then_some(name)
}

fn literal_filter<'a>(term: &'a Expr, alias: &str) -> Option<(&'a str, &'a Literal)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = term
    else {
        return None;
    };
    match (&**left, &**right) {
        (col, Expr::Literal(value)) | (Expr::Literal(value), col) => {
            Some((column(col, alias)?, value))
        }
        _ => None,
    }
}

/// Auto-parameterization leaves subquery literals in place. Preserve only
/// matching outer equalities so the membership proof survives text planning.
/// Never equate independent parameter slots based on their first values.
pub(crate) fn shared_literals(select: &Select) -> Vec<Expr> {
    let Some(predicate) = &select.selection else {
        return vec![];
    };
    let [source] = select.from.as_slice() else {
        return vec![];
    };
    let Some(owner) = source.alias.as_deref() else {
        return vec![];
    };
    if !matches!(
        predicate,
        Expr::Binary {
            op: BinaryOp::And,
            ..
        }
    ) || !crate::parser::visit::value_expr_contains_subquery(predicate)
    {
        return vec![];
    }
    let terms = expr_conjuncts(predicate);
    let mut protected = Vec::new();
    for term in &terms {
        if !matches!(
            term,
            Expr::Binary {
                op: BinaryOp::Or,
                ..
            }
        ) {
            continue;
        }
        let mut branches = Vec::new();
        collect_expr_disjuncts(term, &mut branches);
        for node in branches.into_iter().flat_map(expr_conjuncts) {
            let Expr::Exists {
                subquery,
                negated: true,
            } = node
            else {
                continue;
            };
            let [inner] = subquery.from.as_slice() else {
                continue;
            };
            let (Some(alias), Some(filter)) = (&inner.alias, &subquery.selection) else {
                continue;
            };
            if inner.name != source.name {
                continue;
            }
            for (name, value) in expr_conjuncts(filter)
                .into_iter()
                .filter_map(|e| literal_filter(e, alias))
            {
                if let Some(&outer) = terms.iter().find(|e| {
                    literal_filter(e, owner)
                        .is_some_and(|(col, v)| col.eq_ignore_ascii_case(name) && v == value)
                }) {
                    protected.push(outer.clone());
                }
            }
        }
    }
    protected
}

fn plain_source(table: &TableRef) -> bool {
    !table.has_table_function()
        && table.sample.is_none()
        && table.system_time.is_none()
        && table.partitions.is_empty()
        && table.index_hints.is_empty()
        && table.column_aliases.is_empty()
        && !crate::engine::executor::cte::has_cte(&table.name)
}

fn duplicate_keys(
    db: &Database,
    outer: &Select,
    siblings: &[Expr],
    branch: &[&Expr],
    inner: &Select,
) -> Option<Expr> {
    let [source] = outer.from.as_slice() else {
        return None;
    };
    let [peer] = inner.from.as_slice() else {
        return None;
    };
    let owner = source.alias.as_deref()?;
    let alias = peer.alias.as_deref()?;
    if source.name != peer.name
        || owner.eq_ignore_ascii_case(alias)
        || !plain_source(source)
        || !plain_source(peer)
        || outer.derived.is_some()
        || outer.lock_clause.is_some()
        || outer.for_update
        || outer.rls_security_context.is_some()
        || outer.rls_expression_settings.is_some()
        || !outer.query_hints.is_empty()
        || outer
            .joins
            .iter()
            .any(|j| j.lateral || !matches!(j.join_type, JoinType::Left | JoinType::Inner))
        || !inner.joins.is_empty()
        || !subquery_body_is_decorrelatable(inner)
        || inner.lock_clause.is_some()
        || inner.sql_calc_found_rows
        || inner.straight_join
        || inner.rls_security_context.is_some()
        || inner.rls_expression_settings.is_some()
        || !inner.query_hints.is_empty()
        || !matches!(
            inner.projection.as_slice(),
            [SelectItem::Expr {
                expr: Expr::Literal(_),
                ..
            }]
        )
    {
        return None;
    }
    let schema = db.table(&source.name).ok()?;
    let [pk] = schema.primary_key.as_slice() else {
        return None;
    };
    if schema.system
        || schema.row_security.enabled
        || schema.is_partitioned()
        || schema.primary_definition_scn != 0
        || !schema
            .iter_queryable_indexes()
            .any(|i| i.primary && !i.has_prefix_columns() && !i.has_expression_parts())
    {
        return None;
    }
    let safe_column = |name: &str| {
        let c = schema.live_column(name)?;
        (c.generated_expr.is_none()
            && (c.data_type.is_integer() || matches!(c.data_type, DataTypeKind::VarChar { .. })))
        .then_some(c)
    };
    safe_column(pk)?;
    let mut group = None;
    let mut excludes_self = false;
    let mut filters = Vec::new();
    for term in expr_conjuncts(inner.selection.as_ref()?) {
        if let Some((name, value)) = literal_filter(term, alias) {
            let c = safe_column(name)?;
            if !(matches!(
                (&c.data_type, value),
                (DataTypeKind::VarChar { .. }, Literal::String(_))
            ) || (c.data_type.is_integer()
                && matches!(value, Literal::Int(_) | Literal::UInt(_))))
                || !siblings.iter().any(|e| {
                    literal_filter(e, owner)
                        .is_some_and(|(col, v)| col.eq_ignore_ascii_case(name) && v == value)
                })
            {
                return None;
            }
            filters.push(term.clone());
            continue;
        }
        let Expr::Binary { left, op, right } = term else {
            return None;
        };
        let (a, b) = if column(left, owner).is_some() {
            (left, right)
        } else {
            (right, left)
        };
        let name = column(a, owner)?;
        if !name.eq_ignore_ascii_case(column(b, alias)?) {
            return None;
        }
        match op {
            BinaryOp::Eq if group.is_none() => {
                safe_column(name)?;
                group = Some((a, b, name));
            }
            BinaryOp::NotEq if name.eq_ignore_ascii_case(pk) && !excludes_self => {
                excludes_self = true
            }
            _ => return None,
        }
    }
    let (tested, key, name) = group?;
    // Without a null-rejecting guard the original NOT EXISTS is true
    // for NULL, while a NOT IN over a nonempty set is unknown.
    let guards_group =
        |e: &Expr| column(e, owner).is_some_and(|col| col.eq_ignore_ascii_case(name));
    if !excludes_self
        || !branch.iter().any(|term| match term {
            Expr::IsNotNull(col) => guards_group(col),
            Expr::Binary {
                left,
                op: BinaryOp::NotEq,
                right,
            } => guards_group(left) || guards_group(right),
            _ => false,
        })
    {
        return None;
    }
    filters.push(Expr::IsNotNull(key.clone()));
    let mut grouped = inner.clone();
    grouped.projection = vec![SelectItem::Expr {
        expr: *key.clone(),
        alias: None,
    }];
    grouped.selection = combine_conjuncts(filters);
    grouped.group_by = vec![*key.clone()];
    grouped.having = Some(Expr::Binary {
        left: Box::new(Expr::Function {
            name: "COUNT".into(),
            args: vec![Expr::Wildcard],
            distinct: false,
        }),
        op: BinaryOp::Gt,
        right: Box::new(Expr::Literal(Literal::Int(1))),
    });
    Some(Expr::InSubquery {
        expr: tested.clone(),
        subquery: Box::new(grouped),
        negated: true,
    })
}

pub(super) fn rewrite(
    db: &Database,
    outer: &Select,
    siblings: &[Expr],
    predicate: &Expr,
) -> Option<Expr> {
    if !matches!(
        predicate,
        Expr::Binary {
            op: BinaryOp::Or,
            ..
        }
    ) || expr_has_volatile_evaluation(predicate)
    {
        return None;
    }
    let mut branches = Vec::new();
    collect_expr_disjuncts(predicate, &mut branches);
    for (i, branch) in branches.iter().enumerate() {
        let terms = expr_conjuncts(branch);
        for (j, term) in terms.iter().enumerate() {
            let Expr::Exists {
                subquery,
                negated: true,
            } = term
            else {
                continue;
            };
            let replacement = duplicate_keys(db, outer, siblings, &terms, subquery)?;
            let mut parts: Vec<_> = terms.into_iter().cloned().collect();
            parts[j] = replacement;
            let mut result: Vec<_> = branches.into_iter().cloned().collect();
            result[i] = combine_conjuncts(parts)?;
            return or_disjuncts(result);
        }
    }
    None
}
