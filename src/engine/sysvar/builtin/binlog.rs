//! Binlog configuration reads are independent of GTID history.
use std::cell::OnceCell;

use crate::engine::sysvar::backend::SysVar;
use crate::engine::sysvar::ctx::{ReadCtx, WriteCtx};
use crate::engine::sysvar::meta::{Access, DataType, Scope, SelectType, SysVarDef};
use crate::engine::sysvar::registry::Registry;
use crate::engine::sysvar::value::SysVarValue;
use crate::types::QueryError;

// Keep both spellings visible in SHOW VARIABLES, but give each backend one
// configuration key for option precedence, provenance and persistence.
pub(crate) const SEMI_SYNC_ALIASES: &[(&str, &str)] = &[
    (
        "rpl_semi_sync_master_enabled",
        "rpl_semi_sync_source_enabled",
    ),
    (
        "rpl_semi_sync_master_timeout",
        "rpl_semi_sync_source_timeout",
    ),
    (
        "rpl_semi_sync_master_wait_no_slave",
        "rpl_semi_sync_source_wait_no_replica",
    ),
    (
        "rpl_semi_sync_master_wait_for_slave_count",
        "rpl_semi_sync_source_wait_for_replica_count",
    ),
    (
        "rpl_semi_sync_slave_enabled",
        "rpl_semi_sync_replica_enabled",
    ),
];

pub(crate) fn config_name(name: &str) -> &str {
    if name.starts_with("rpl_semi_sync_") {
        for &(legacy, current) in SEMI_SYNC_ALIASES {
            if legacy == name {
                return current;
            }
        }
    }
    name
}

/// A snapshot belongs to one registry walk, never to a session or an epoch.
/// Commits and receiver progress do not bump the system variable epoch.
#[derive(Default)]
pub(in crate::engine::sysvar) struct Snapshot {
    config: OnceCell<crate::binlog::BinlogConfig>,
    gtids: OnceCell<Result<(String, String), QueryError>>,
}

fn snapshot_value(ctx: &ReadCtx<'_>, canon: &str) -> SysVarValue {
    if canon == "log_bin" {
        return SysVarValue::Bool(crate::binlog::enabled());
    }
    let current;
    let config = match ctx.binlog {
        Some(snapshot) => snapshot.config.get_or_init(crate::binlog::config_snapshot),
        None => {
            current = crate::binlog::config_snapshot();
            &current
        }
    };
    if canon == "log_replica_updates" {
        return SysVarValue::Bool(config.log_replica_updates);
    }
    SysVarValue::String(config.variable(canon))
}

fn read_gtid(ctx: &ReadCtx<'_>, name: &str) -> Result<SysVarValue, QueryError> {
    let read = || match ctx.db {
        Some(db) => crate::binlog::gtid_snapshot(db),
        None => Ok(crate::binlog::protocol_gtid_snapshot()),
    };
    let executed = name == "gtid_executed";
    let value = if let Some(snapshot) = ctx.binlog {
        let pair = snapshot
            .gtids
            .get_or_init(read)
            .as_ref()
            .map_err(Clone::clone)?;
        if executed {
            pair.0.clone()
        } else {
            pair.1.clone()
        }
    } else {
        let pair = read()?;
        if executed {
            pair.0
        } else {
            pair.1
        }
    };
    Ok(SysVarValue::String(value))
}

pub(crate) fn register(reg: &mut Registry) {
    // Genuinely read-only at runtime (fixed at server startup / derived from
    // manager state): a `SET` returns the standard read-only error.
    let read_only: &[&'static str] = &[
        "log_bin",
        "binlog_checksum",
        "server_id",
        "server_uuid",
        "gtid_mode",
        "enforce_gtid_consistency",
        "expire_logs_days",
        "max_binlog_cache_size",
        "max_binlog_stmt_cache_size",
    ];
    for name in read_only {
        let canon: &'static str = *name;
        let def = SysVarDef::new(canon, Scope::Global, DataType::String { max_len: None });
        let def = match canon {
            "log_bin" => def.with_select_type(SelectType::Bool),
            "server_id"
            | "expire_logs_days"
            | "max_binlog_cache_size"
            | "max_binlog_stmt_cache_size" => def.with_select_type(SelectType::UInt),
            _ => def,
        };
        reg.register(SysVar::settable(
            def.with_access(Access::ReadOnly)
                .with_doc("Binlog / GTID configuration (configured at server startup)."),
            move |ctx| snapshot_value(ctx, canon),
            move |_ctx: &mut WriteCtx<'_>, _v: SysVarValue| -> Result<(), QueryError> {
                Err(crate::engine::sysvar::errors::read_only_variable(canon))
            },
        ));
    }

    reg.register(SysVar::settable(
        SysVarDef::new(
            "binlog_expire_logs_seconds",
            Scope::Global,
            DataType::UInt {
                min: 0,
                max: u64::from(u32::MAX),
            },
        )
        .with_access(Access::SuperReadWrite)
        .without_persistence()
        .with_doc("Automatic binary log retention in seconds. Zero disables time-based expiry."),
        |_ctx| SysVarValue::UInt(crate::binlog::config_snapshot().retention_seconds),
        |_ctx, value| {
            let seconds = value.as_u64().ok_or_else(|| {
                crate::engine::sysvar::errors::wrong_type_for_var("binlog_expire_logs_seconds")
            })?;
            crate::binlog::set_retention_seconds(seconds)
        },
    ));

    for name in ["gtid_executed", "gtid_purged"] {
        reg.register(
            SysVar::settable(
                SysVarDef::new(
                    name,
                    Scope::Global,
                    DataType::StrictString {
                        max_len: None,
                        null_as_empty: false,
                    },
                )
                .with_access(if name == "gtid_purged" {
                    Access::SuperReadWrite
                } else {
                    Access::ReadOnly
                })
                .without_persistence()
                .with_doc("Durable executed or purged GTID history."),
                |_| SysVarValue::String(String::new()),
                move |ctx, value| {
                    let db = ctx
                        .db
                        .ok_or_else(crate::engine::sysvar::errors::persist_requires_database)?;
                    crate::binlog::set_gtid_purged(db, &value.to_display_string())
                },
            )
            .with_fallible_read(move |ctx| read_gtid(ctx, name)),
        );
    }

    // The supported value domain is independent of GLOBAL/SESSION scope.
    type Validator = fn(&str) -> Result<(), QueryError>;
    let validated: [(&str, DataType, SysVarValue, Validator); 4] = [
        (
            "binlog_format",
            DataType::Enum {
                values: &["MIXED", "STATEMENT", "ROW"],
            },
            SysVarValue::String("ROW".into()),
            crate::binlog::validate_binlog_format,
        ),
        (
            "binlog_row_image",
            DataType::Enum {
                values: &["MINIMAL", "NOBLOB", "FULL"],
            },
            SysVarValue::String("FULL".into()),
            crate::binlog::validate_binlog_row_image,
        ),
        (
            "binlog_row_value_options",
            DataType::Enum {
                values: &["", "PARTIAL_JSON"],
            },
            SysVarValue::String(String::new()),
            crate::binlog::validate_binlog_row_value_options,
        ),
        (
            "binlog_transaction_compression",
            DataType::Bool,
            SysVarValue::Bool(false),
            crate::binlog::validate_binlog_transaction_compression,
        ),
    ];
    for (name, data_type, default, validate) in validated {
        reg.register(
            SysVar::session_advisory(
                SysVarDef::new(name, Scope::Both, data_type)
                    .with_access(Access::SuperReadWrite)
                    .with_doc("Binlog compatibility setting with validated supported values."),
                default,
            )
            .with_validation(move |ctx, value| {
                validate_binlog_set_context(name, ctx)?;
                validate(&value.to_display_string())
            }),
        );
    }
    reg.register(SysVar::settable(
        SysVarDef::new(
            "binlog_row_metadata",
            Scope::Global,
            DataType::String { max_len: None },
        )
        .with_access(Access::SuperReadWrite)
        .with_doc("wodenbase always writes FULL table metadata."),
        |ctx| snapshot_value(ctx, "binlog_row_metadata"),
        |_, value| crate::binlog::validate_binlog_row_metadata(&value.to_display_string()),
    ));

    // sync_binlog — runtime-writable, real effect on the fsync cadence.
    reg.register(SysVar::settable(
        SysVarDef::new(
            "sync_binlog",
            Scope::Global,
            DataType::UInt {
                min: 0,
                max: u64::MAX,
            },
        )
        .with_access(Access::SuperReadWrite)
        .with_doc(
            "How often the binary log is synced to disk (0 = rely on OS, N = every N \
             commit groups). Runtime-writable; env WB_SYNC_BINLOG is the startup default.",
        ),
        move |ctx| snapshot_value(ctx, "sync_binlog"),
        move |_ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
            let n = v
                .as_u64()
                .ok_or_else(|| crate::engine::sysvar::errors::wrong_type_for_var("sync_binlog"))?;
            crate::binlog::set_sync_binlog(n)
        },
    ));

    reg.register(SysVar::settable(
        SysVarDef::new(
            "max_binlog_size",
            Scope::Global,
            DataType::UInt {
                min: 4096,
                max: 1_073_741_824,
            },
        )
        .with_access(Access::SuperReadWrite)
        .with_doc(
            "Soft binlog rotation threshold in bytes; transactions are never split across files.",
        ),
        move |ctx| snapshot_value(ctx, "max_binlog_size"),
        move |_ctx: &mut WriteCtx<'_>, value: SysVarValue| {
            let bytes = value.as_u64().ok_or_else(|| {
                crate::engine::sysvar::errors::wrong_type_for_var("max_binlog_size")
            })?;
            crate::binlog::set_max_binlog_size(bytes)
        },
    ));

    // log_replica_updates — runtime-writable, read live on the record path.
    reg.register(SysVar::settable(
        SysVarDef::new("log_replica_updates", Scope::Global, DataType::Bool)
            .with_access(Access::SuperReadWrite)
            .with_doc(
                "Whether changes applied by the MySQL-replica applier are re-logged to this \
                 server's binary log (chained replication). Runtime-writable.",
            ),
        move |ctx| snapshot_value(ctx, "log_replica_updates"),
        move |_ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
            crate::binlog::set_log_replica_updates(v.as_bool().unwrap_or(true))
        },
    ));

    // Semi-sync (master/source side) — real behavioural knobs wired to the
    // binlog manager. Both the 8.0.26+ `source` names and the legacy `master`
    // aliases are registered; each pair shares one setter. SuperReadWrite
    // (SYSTEM_VARIABLES_ADMIN) like any GLOBAL write.
    type BoolSetter = fn(bool) -> Result<(), QueryError>;
    let semi_sync_bools: &[(&'static str, BoolSetter)] = &[
        (
            "rpl_semi_sync_source_enabled",
            crate::binlog::set_semi_sync_source_enabled as BoolSetter,
        ),
        (
            "rpl_semi_sync_master_enabled",
            crate::binlog::set_semi_sync_source_enabled,
        ),
        (
            "rpl_semi_sync_source_wait_no_replica",
            crate::binlog::set_semi_sync_source_wait_no_replica,
        ),
        (
            "rpl_semi_sync_master_wait_no_slave",
            crate::binlog::set_semi_sync_source_wait_no_replica,
        ),
    ];
    for (name, setter) in semi_sync_bools {
        let canon: &'static str = *name;
        let setter: BoolSetter = *setter;
        reg.register(SysVar::settable(
            SysVarDef::new(canon, Scope::Global, DataType::Bool)
                .with_access(Access::SuperReadWrite)
                .with_doc("Master-side semi-sync replication toggle."),
            move |ctx| snapshot_value(ctx, canon),
            move |_ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
                setter(v.as_bool().unwrap_or(false))
            },
        ));
    }

    type U64Setter = fn(u64) -> Result<(), QueryError>;
    let semi_sync_uints: &[(&'static str, U64Setter)] = &[
        (
            "rpl_semi_sync_source_timeout",
            crate::binlog::set_semi_sync_source_timeout as U64Setter,
        ),
        (
            "rpl_semi_sync_master_timeout",
            crate::binlog::set_semi_sync_source_timeout,
        ),
        (
            "rpl_semi_sync_source_wait_for_replica_count",
            crate::binlog::set_semi_sync_source_wait_for_replica_count,
        ),
        (
            "rpl_semi_sync_master_wait_for_slave_count",
            crate::binlog::set_semi_sync_source_wait_for_replica_count,
        ),
    ];
    for (name, setter) in semi_sync_uints {
        let canon: &'static str = *name;
        let setter: U64Setter = *setter;
        reg.register(SysVar::settable(
            SysVarDef::new(
                canon,
                Scope::Global,
                DataType::UInt {
                    min: 0,
                    max: u64::MAX,
                },
            )
            .with_access(Access::SuperReadWrite)
            .with_doc("Master-side semi-sync replication tuning."),
            move |ctx| snapshot_value(ctx, canon),
            move |_ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
                let n = v
                    .as_u64()
                    .ok_or_else(|| crate::engine::sysvar::errors::wrong_type_for_var(canon))?;
                setter(n)
            },
        ));
    }

    // The IO thread negotiates semi-sync on its next connection.
    for canon in [
        "rpl_semi_sync_replica_enabled",
        "rpl_semi_sync_slave_enabled",
    ] {
        reg.register(SysVar::settable(
            SysVarDef::new(canon, Scope::Global, DataType::Bool)
                .with_access(Access::SuperReadWrite)
                .with_doc(
                    "Negotiate durable semi-sync acknowledgements on new receiver connections.",
                ),
            move |_ctx| SysVarValue::Bool(crate::binlog::semi_sync_replica_enabled()),
            move |_ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
                crate::binlog::set_semi_sync_replica_enabled(v.as_bool().unwrap_or(false))
            },
        ));
    }

    // sql_log_bin — Session only. SuperReadWrite (SYSTEM_VARIABLES_ADMIN).
    // mysqldump's default header is `SET @@SESSION.SQL_LOG_BIN=0`; honour
    // it so loading a dump back doesn't re-replicate every row through
    // any downstream replica.
    reg.register(
        SysVar::settable(
            SysVarDef::new("sql_log_bin", Scope::Session, DataType::Bool)
                .with_access(Access::SuperReadWrite)
                .with_doc(
                    "Whether this session's row changes are written to the binary log. \
                 Default ON; set to OFF for bulk loads that should not propagate.",
                ),
            |ctx| match (ctx.session, ctx.scope) {
                (Some(s), crate::engine::sysvar::meta::Scope::Session) => {
                    SysVarValue::Bool(s.sql_log_bin)
                }
                _ => SysVarValue::Bool(crate::engine::api::global_sql_log_bin()),
            },
            |ctx: &mut WriteCtx<'_>, v: SysVarValue| -> Result<(), QueryError> {
                let b = v.as_bool().unwrap_or(true);
                match ctx.scope {
                    crate::engine::sysvar::meta::Scope::Session => {
                        ctx.session.sql_log_bin = b;
                    }
                    crate::engine::sysvar::meta::Scope::Global => {
                        crate::engine::api::set_global_sql_log_bin(b);
                    }
                    crate::engine::sysvar::meta::Scope::Both => unreachable!(),
                }
                Ok(())
            },
        )
        .with_validation(|ctx, _| {
            if ctx
                .session
                .is_some_and(|s| s.in_transaction() || s.xa_branch.is_some())
            {
                return Err(
                    crate::error::catalog::ER_INSIDE_TRANSACTION_PREVENTS_SWITCH_SQL_LOG_BIN
                        .error("Cannot modify @@session.sql_log_bin inside a transaction"),
                );
            }
            Ok(())
        }),
    );
}

fn validate_binlog_set_context(name: &str, ctx: &ReadCtx<'_>) -> Result<(), QueryError> {
    use crate::error::catalog::*;
    let Some(session) = ctx.session else {
        return Ok(());
    };
    if name == "binlog_format" && ctx.scope == Scope::Session {
        if !session.temp_tables.is_empty() {
            return Err(ER_TEMP_TABLE_PREVENTS_SWITCH_SESSION_BINLOG_FORMAT
                .error("Cannot change the session binlog format with open temporary tables"));
        }
        if session.routine_atomic_depth > 0 {
            return Err(ER_STORED_FUNCTION_PREVENTS_SWITCH_BINLOG_FORMAT
                .error("Cannot change the binlog format inside a stored function or trigger"));
        }
        if session.in_transaction() {
            return Err(ER_INSIDE_TRANSACTION_PREVENTS_SWITCH_BINLOG_FORMAT
                .error("Cannot change the session binlog format inside a transaction"));
        }
    }
    if name == "binlog_row_value_options" {
        if session.routine_atomic_depth > 0 {
            return Err(ER_VARIABLE_NOT_SETTABLE_IN_SF_OR_TRIGGER.error(format!(
                "Cannot set {name} inside a stored function or trigger"
            )));
        }
        if session.routine_mdl_depth > 0 {
            return Err(ER_VARIABLE_NOT_SETTABLE_IN_SP
                .error(format!("Cannot set {name} inside a stored procedure")));
        }
    }
    if session.in_transaction()
        && (name == "binlog_row_value_options"
            || (name == "binlog_transaction_compression" && ctx.scope == Scope::Session))
    {
        return Err(ER_VARIABLE_NOT_SETTABLE_IN_TRANSACTION
            .error(format!("Cannot set {name} inside a transaction")));
    }
    Ok(())
}
