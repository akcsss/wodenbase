//! Built-in system variable registrations, split by topic.
//!
//! Each submodule's `register` function pushes its variables into the
//! shared registry. Order of registration only matters for `SHOW VARIABLES`
//! iteration if we relied on insertion order — we don't, the registry
//! sorts by name at finalize time.

use super::registry::Registry;

pub(crate) mod admission;
pub mod binlog;
pub mod cbo;
pub mod charset;
pub mod connection;
pub(crate) mod execution;
pub(crate) mod limits;
pub mod logging;
pub mod orm_stubs;
pub mod performance_schema;
pub mod query;
pub mod replication;
pub mod server;
pub(crate) mod systems;
pub mod transaction;
pub(crate) mod tuning;
pub mod tz;
pub mod wb_storage;

/// Both spellings are listed by MySQL. Unlike lookup-only aliases, these
/// names can also occur independently in older persisted configurations.
pub(crate) const VISIBLE_ALIASES: &[(&str, &str)] = &[
    ("log_slave_updates", "log_replica_updates"),
    ("master_verify_checksum", "source_verify_checksum"),
    ("sync_master_info", "sync_source_info"),
    ("slave_skip_errors", "replica_skip_errors"),
    ("slave_parallel_workers", "replica_parallel_workers"),
    (
        "slave_pending_jobs_size_max",
        "replica_pending_jobs_size_max",
    ),
    ("slave_max_allowed_packet", "replica_max_allowed_packet"),
    ("slave_parallel_type", "replica_parallel_type"),
    (
        "slave_preserve_commit_order",
        "replica_preserve_commit_order",
    ),
    ("slave_checkpoint_period", "replica_checkpoint_period"),
    ("slave_checkpoint_group", "replica_checkpoint_group"),
    ("slave_exec_mode", "replica_exec_mode"),
    ("slave_net_timeout", "replica_net_timeout"),
    ("rpl_stop_slave_timeout", "rpl_stop_replica_timeout"),
    ("slave_load_tmpdir", "replica_load_tmpdir"),
    ("skip_slave_start", "skip_replica_start"),
    ("slave_transaction_retries", "replica_transaction_retries"),
    ("max_insert_delayed_threads", "max_delayed_threads"),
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

pub(crate) fn register_all(reg: &mut Registry) {
    systems::register(reg);
    server::register(reg);
    performance_schema::register(reg);
    connection::register(reg);
    transaction::register(reg);
    charset::register(reg);
    query::register(reg);
    tz::register(reg);
    replication::register(reg);
    execution::register(reg);
    admission::register(reg);
    tuning::register(reg);
    limits::register(reg);
    logging::register(reg);
    binlog::register(reg);
    cbo::register(reg);
    wb_storage::register(reg);
    orm_stubs::register(reg);
}
