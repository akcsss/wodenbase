//! Extent functions resolve SQL identifiers supplied at execution time. Build
//! a child SELECT and reuse the outer read view, never a fresh transaction.
use super::*;
use std::cell::RefCell;

thread_local! {
    static ACTIVE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

struct ExtentScope;

impl ExtentScope {
    fn enter(table: &str) -> Result<Self, QueryError> {
        ACTIVE.with(|stack| {
            let mut stack = stack.borrow_mut();
            if stack.len() >= 32 || stack.iter().any(|key| key == table) {
                return Err(crate::mysql::errors::unsupported(
                    "recursive Spatial extent lookup",
                ));
            }
            stack.push(table.to_owned());
            Ok(Self)
        })
    }
}

impl Drop for ExtentScope {
    fn drop(&mut self) {
        ACTIVE.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

fn identifier(value: &Value) -> Result<&str, QueryError> {
    let text = match value {
        Value::Bytes(bytes) => std::str::from_utf8(bytes).ok(),
        other => crate::types::value_str(other),
    };
    let name = text
        .filter(|s| !s.is_empty() && !s.contains('\0') && s.trim() == *s)
        .ok_or_else(|| {
            error(
                crate::error::catalog::ER_WRONG_ARGUMENTS,
                "Spatial extent expects nonempty database, table and column names",
            )
        })?;
    if name.chars().count() > 64 {
        return Err(error(
            crate::error::catalog::ER_TOO_LONG_IDENT,
            "Spatial extent identifier is too long",
        ));
    }
    Ok(name)
}

fn call(name: &str, args: Vec<Expr>) -> Expr {
    Expr::Function {
        name: name.into(),
        args,
        distinct: false,
    }
}

pub(crate) fn find_extent(args: &[Value], estimated: bool) -> Result<Value, QueryError> {
    crate::engine::cancel::check_cancelled()?;
    let unavailable = || {
        crate::mysql::errors::unsupported("Spatial extent requires an active statement read view")
    };
    let mut session =
        crate::engine::expr::current_session_context_snapshot().ok_or_else(unavailable)?;
    let (db, txn) = select::eval::current_read_view().ok_or_else(unavailable)?;
    let database = if args.len() == 3 {
        identifier(&args[0])?
    } else {
        if session.current_database.is_empty() {
            return Err(crate::error::catalog::ER_NO_DB_ERROR.error("No database selected"));
        }
        session.current_database.as_str()
    };
    let table = crate::storage::table_key(database, identifier(&args[args.len() - 2])?);
    let column = identifier(&args[args.len() - 1])?.to_owned();
    let _lookup = ExtentScope::enter(&table)?;
    let _hint = crate::engine::cache::suspend_query_hint();
    let _serial = crate::planner::force_serial_scope();
    let _partitions = super::super::partition_router::suspend_pruned_partitions();
    let registry = select::current_session_registry().unwrap_or_else(SessionRegistry::new);
    // A dynamic catalog lookup cannot capture caller CTE names or reuse
    // privileges granted only through an enclosing DEFINER view.
    session.view_security_overrides.clear();
    super::super::cte::with_cte_registry(Default::default(), || {
        select::eval::with_subquery_context_ctes(&db, txn, Default::default(), || {
            lookup(&db, txn, &mut session, &registry, table, column, estimated)
        })
    })
}

fn lookup(
    db: &Arc<Database>,
    txn: TxnView,
    session: &mut SessionContext,
    registry: &SessionRegistry,
    table: String,
    column: String,
    estimated: bool,
) -> Result<Value, QueryError> {
    let mut statement = Statement::Select(Select {
        projection: vec![SelectItem::Expr {
            expr: Expr::Identifier(column.clone()),
            alias: None,
        }],
        table: Some(table.clone()),
        from: vec![TableRef {
            name: table,
            alias: None,
            system_time: None,
            sample: None,
            index_hints: Vec::new(),
            partitions: Vec::new(),
            generate_series: None,
            graph_table: None,
            column_aliases: Vec::new(),
        }],
        ..Select::default()
    });
    super::super::rls::enforce_policy_statement(&statement)?;
    super::super::rls::enforce_statement(db, session, &statement)?;
    session.view_security_overrides =
        authorize_view_references_and_collect_security(db, session, &statement)?;
    qualify_statement_tables(db, session, &mut statement)?;
    // Remember the qualified identity before expanding views. A temporary
    // table may shadow either a persistent table or a view with this name.
    let target = match &statement {
        Statement::Select(s) if estimated => Some(s.from[0].name.clone()),
        _ => None,
    };
    super::super::routines::with_view_function_binding(|| {
        expand_views(db, session, &mut statement, 0)
    })?;
    let functions =
        super::super::routines::resolve_stored_functions(db, session, &mut statement, registry)?;
    if functions.tables.values().any(|write| *write) {
        return Err(crate::mysql::errors::unsupported(
            "Spatial extent on a view with a modifying function",
        ));
    }
    let grant = mdl::acquire_statement_mdl_with_routines(
        db,
        session,
        &statement,
        &functions.routines,
        &functions.tables,
    )?;
    let owner = session.connection_id as u64;
    let scope = super::super::stream_mdl::StatementScope::enter(db, owner);
    let mut estimate = None;
    let result = (|| {
        authorize_statement(db, session, &statement)?;
        let Statement::Select(mut select) = statement else {
            return Err(crate::mysql::errors::unsupported(
                "Spatial extent query shape",
            ));
        };
        acquire_serializable_select_table_locks(db, session, txn, &select)?;
        // Validate the declared input even for empty or all-NULL relations.
        crate::planner::validate_select_column_references(db, &select)?;
        let fields = select::describe_select_columns(db, &select)?;
        if !matches!(fields.as_slice(), [field] if field.column_type == ColumnType::Geometry) {
            return Err(error(
                crate::error::catalog::ER_WRONG_ARGUMENTS,
                "Spatial extent requires a geometry column",
            ));
        }
        if let Some(table) = target {
            use crate::engine::geo::ExtentEstimate;
            // A view has no independent spatial statistics. Never substitute
            // an underlying table for a filtered or DEFINER view.
            let bounds = if db
                .view_definition(&session.current_database, &table)
                .is_some()
            {
                ExtentEstimate::Missing
            } else {
                let schema = db.table(&table)?;
                if crate::engine::rls::scan_filter(db, &schema, None, false, None)?.is_some() {
                    return Err(crate::mysql::errors::unsupported(
                        "ST_EstimatedExtent with row security",
                    ));
                }
                db.estimated_spatial_extent(&schema, &column, txn)?
            };
            estimate = Some(match bounds {
                ExtentEstimate::Bounds(m) => crate::engine::geo::sql::box_text(m),
                ExtentEstimate::Empty => Value::Null,
                ExtentEstimate::Missing => {
                    crate::engine::api::push_statement_warning(
                        crate::error::ConditionLevel::Warning,
                        crate::error::catalog::ER_UNKNOWN_ERROR,
                        "ST_EstimatedExtent found no usable spatial bounds. Run ANALYZE TABLE on the base table.",
                    );
                    Value::Null
                }
            });
            return Ok(QueryResponse::Ok);
        }
        let SelectItem::Expr { expr, .. } = &mut select.projection[0] else {
            unreachable!()
        };
        // Removing the SRID maps latitude-first storage to external XY.
        // Extent then maintains just four doubles even for mixed SRIDs.
        let xy = call(
            "ST_SETSRID",
            vec![expr.clone(), Expr::BoundValue(Value::Int(0))],
        );
        *expr = call("ST_EXTENT", vec![xy]);
        select::execute_select(db, txn, select, registry)?.materialize()
    })();
    let response = super::super::stream_mdl::finish(db, owner, grant, result, scope.outermost())?;
    if let Some(value) = estimate {
        return Ok(value);
    }
    let rows = match &response {
        QueryResponse::ResultSet(rs) => &rs.rows,
        QueryResponse::SharedResultSet(rs) => &rs.rows,
        _ => {
            return Err(crate::mysql::errors::unsupported(
                "Spatial extent result type",
            ))
        }
    };
    let [row] = rows.as_slice() else {
        return Err(crate::mysql::errors::unsupported(
            "Spatial extent result shape",
        ));
    };
    crate::engine::geo::sql::eval("BOX2D", "Box2D", row)
}
