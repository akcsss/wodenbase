//! ST_FromFlatGeobufToTable is a standalone schema operation. Bind the
//! decoded columns into normal CREATE TABLE SQL so that metadata locks,
//! privileges, implicit commits and the binary log see the actual DDL.
use super::*;
use crate::parser::{DataType as D, SelectItem};
use crate::types::{Column, ColumnSource, ColumnType};

pub(super) fn matches(statement: &Statement) -> bool {
    matches!(statement,Statement::Select(s) if crate::parser::flatgeobuf_ddl(s))
}
fn wrong() -> QueryError {
    crate::error::catalog::ER_WRONG_ARGUMENTS.error("ST_FromFlatGeobufToTable requires a standalone SELECT with database, table and binary data")
}
fn argument(e: &Expr) -> Result<Value, QueryError> {
    match e {
        Expr::Literal(_) | Expr::BoundValue(_) | Expr::Placeholder(_) | Expr::UserVariable(_) => {
            crate::engine::expr::eval_const(e)
        }
        Expr::Function {
            name,
            args,
            distinct: false,
        } if name.eq_ignore_ascii_case("UNHEX")
            && args.len() == 1
            && matches!(
                args[0],
                Expr::Literal(_)
                    | Expr::BoundValue(_)
                    | Expr::Placeholder(_)
                    | Expr::UserVariable(_)
            ) =>
        {
            crate::engine::expr::eval_const(e)
        }
        _ => Err(wrong()),
    }
}
fn ident(v: Value) -> Result<String, QueryError> {
    let name = match v {
        Value::Bytes(b) => String::from_utf8(b).map_err(|_| wrong())?,
        _ => crate::types::value_str(&v).ok_or_else(wrong)?.to_owned(),
    };
    if name.is_empty()
        || name.chars().count() > 64
        || name.trim() != name
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '.' | '/' | '\\'))
    {
        return Err(wrong());
    }
    Ok(crate::parser::quote_ident(&name))
}

pub(super) fn execute(
    db: &Arc<Database>,
    session: &mut SessionContext,
    statement: Statement,
    registry: &SessionRegistry,
) -> Result<QueryResponse, QueryError> {
    let Statement::Select(mut select) = statement else {
        return Err(wrong());
    };
    let Some(SelectItem::Expr {
        expr:
            Expr::Function {
                args,
                distinct: false,
                ..
            },
        alias,
    }) = select.projection.pop()
    else {
        return Err(wrong());
    };
    if select != Select::default() || args.len() != 3 {
        return Err(wrong());
    }
    let response = || {
        QueryResponse::ResultSet(crate::engine::api::ResultSet::new(
            vec![Column {
                name: alias.unwrap_or_else(|| "ST_FromFlatGeobufToTable".into()),
                column_type: ColumnType::VarString,
                source: ColumnSource::default(),
            }],
            vec![vec![Value::Null]],
        ))
    };
    let database = argument(&args[0])?;
    let table = argument(&args[1])?;
    let data = argument(&args[2])?;
    if matches!(database, Value::Null)
        || matches!(table, Value::Null)
        || matches!(data, Value::Null)
    {
        return Ok(response());
    }
    let Value::Bytes(data) = data else {
        return Err(wrong());
    };
    let target = format!("{}.{}", ident(database)?, ident(table)?);
    let fields = crate::engine::geo::sql::FlatGeobufRows::schema(data, true)?;
    let mut defs = Vec::with_capacity(fields.len());
    for (name, kind, unsigned) in fields {
        let ty = match kind {
            D::Int => "INT",
            D::Bool => "BOOLEAN",
            D::BigInt => "BIGINT",
            D::TinyInt => "TINYINT",
            D::SmallInt => "SMALLINT",
            D::Float(_) => "FLOAT",
            D::Double(_) => "DOUBLE",
            D::Geometry(..) => "GEOMETRY",
            D::Text(_) => "LONGTEXT CHARACTER SET utf8mb4",
            D::Json => "JSON",
            D::DateTime { .. } => "DATETIME(6)",
            D::Blob(_) => "LONGBLOB",
            _ => return Err(wrong()),
        };
        let suffix = if unsigned { " UNSIGNED" } else { "" };
        defs.push(format!(
            "{} {ty}{suffix} NULL",
            crate::parser::quote_ident(&name)
        ));
    }
    let ddl = format!("CREATE TABLE {target} ({})", defs.join(","));
    let create = crate::parser::parse_statement(&ddl).map_err(|e| e.spec.error(e.message))?;
    if !matches!(create, Statement::CreateTable(_)) {
        return Err(wrong());
    }
    crate::engine::cancel::check_cancelled()?;
    super::super::execute_child_statement(db, session, create, registry, &ddl)?;
    Ok(response())
}
