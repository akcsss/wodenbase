//! Bind record arguments to ordinary typed column references before
//! projection pruning, including NULL geometry columns and hidden fields.
use super::*;
use crate::parser::Literal;
use crate::types::ColumnType;

pub(super) fn invalid_source() -> QueryError {
    crate::error::catalog::ER_WRONG_ARGUMENTS
        .error("Spatial export requires a visible row source with a geometry column")
}

// The first byte is private metadata for the ordered row feed. A NULL
// first feature must still publish the declared column types.
fn field_tag(kind: ColumnType, unsigned: bool) -> char {
    match kind {
        ColumnType::Geometry => 'G',
        ColumnType::Tiny => 's',
        ColumnType::Short if !unsigned => 's',
        ColumnType::Short | ColumnType::MediumInt => 'i',
        ColumnType::Long if !unsigned => 'i',
        ColumnType::Long | ColumnType::LongLong => 'l',
        ColumnType::Float => 'f',
        ColumnType::Double => 'd',
        ColumnType::Date | ColumnType::DateTime | ColumnType::Timestamp => 't',
        ColumnType::VarString | ColumnType::Time | ColumnType::Year => 'a',
        _ => 'x',
    }
}

fn descriptor(
    db: &Database,
    source: &TableRef,
    derived: Option<&SubQuery>,
) -> Result<Vec<(String, char)>, QueryError> {
    let mut columns = if let Some(query) = derived {
        crate::engine::executor::select::describe_subquery_columns(db, query)?
    } else if let Some(cte) = crate::engine::executor::cte::lookup_cte(&source.name) {
        cte.columns.clone()
    } else {
        let schema = db.table(&source.name)?;
        let mut fields: Vec<_> = schema
            .iter_select_columns()
            .map(|(i, c)| {
                (
                    c.name.clone(),
                    if matches!(c.data_type, crate::storage::schema::DataTypeKind::Bool) {
                        'b'
                    } else {
                        field_tag(schema.result_type(i), c.unsigned)
                    },
                )
            })
            .collect();
        apply_derived_column_aliases(source, fields.iter_mut().map(|(n, _)| n))?;
        return Ok(fields);
    };
    apply_derived_column_aliases(source, columns.iter_mut().map(|c| &mut c.name))?;
    Ok(columns
        .into_iter()
        .map(|c| {
            (
                c.name,
                field_tag(
                    c.column_type,
                    c.source.flags & crate::mysql::protocol::UNSIGNED_FLAG != 0,
                ),
            )
        })
        .collect())
}

pub(super) fn bind(db: &Database, select: &mut Select) -> Result<(), QueryError> {
    let expressions = select
        .projection
        .iter_mut()
        .filter_map(|item| match item {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .chain(select.having.iter_mut())
        .chain(select.order_by.iter_mut().map(|o| &mut o.expr));
    for expr in expressions {
        if matches!(
            expr,
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_)
        ) {
            continue;
        }
        crate::parser::visit::try_rewrite_value_expr(expr, |e| {
            let Expr::Function { name, args, .. } = e else {
                return Ok(true);
            };
            if !crate::parser::spatial_row_aggregate(name)
                || !matches!(args.first(), Some(Expr::Identifier(_)))
            {
                return Ok(true);
            }
            let Some(Expr::Identifier(alias)) = args.first() else {
                return Err(invalid_source());
            };
            let mut sources = select
                .from
                .iter()
                .enumerate()
                .map(|(i, t)| (t, select.derived.as_ref().filter(|_| i == 0)))
                .chain(select.joins.iter().map(|j| (&j.table, j.derived.as_ref())))
                .filter(|(t, _)| {
                    t.alias
                        .as_deref()
                        .unwrap_or_else(|| t.name.rsplit('.').next().unwrap_or(&t.name))
                        .eq_ignore_ascii_case(alias)
                });
            let (source, derived) = sources.next().ok_or_else(invalid_source)?;
            if sources.next().is_some() {
                return Err(invalid_source());
            }
            let fields = descriptor(db, source, derived)?;
            if fields.is_empty() {
                return Err(invalid_source());
            }
            // Bound layout: selector, optional filter, optional FlatGeobuf
            // index flag, then (typed key, value) pairs in published order.
            let flat = name.eq_ignore_ascii_case("ST_ASFLATGEOBUF");
            let selector = if flat { 2 } else { 1 };
            let mut bound = Vec::with_capacity(3 + 2 * fields.len());
            bound.push(
                args.get(selector)
                    .cloned()
                    .unwrap_or(Expr::Literal(Literal::Null)),
            );
            if let Some(filter) = args.get(selector + 1) {
                bound.push(filter.clone());
            }
            if flat {
                bound.push(args.get(1).cloned().unwrap_or(Expr::Literal(Literal::Null)));
            }
            for (key, tag) in fields {
                bound.push(Expr::Literal(Literal::String(format!("{tag}{key}"))));
                bound.push(Expr::CompoundIdentifier(vec![alias.clone(), key]));
            }
            *args = bound;
            Ok(false)
        })?;
    }
    Ok(())
}
