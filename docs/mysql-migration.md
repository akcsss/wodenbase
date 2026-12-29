# Migrating from MySQL 8.0

Keep your MySQL client libraries and migrate in stages. Start with the
[driver examples](../examples/README.md), then run representative queries and
transactions from your application against a test instance. Use the
[compatibility reference](mysql80-compatibility.md) to check results,
metadata, warnings and concurrency behavior.

To evaluate query latency after verifying data, use
[`wodenbase_replication compare-sql`](../clients/wodenbase_replication/README.md#compare-query-performance)
from the current source tree. Preview table-reading queries from a SQL file,
the MySQL slow log or Performance Schema. Review the selection before using
`--execute` on static copies. The report separates result mismatches and
execution errors from paired performance measurements.

Choose a transfer method based on how long the source can pause writes.

- **Planned downtime.** Stop source writes, DDL and scheduled jobs, drain
  active transactions and keep the source frozen through validation and cutover.
  [`wodenbase_replication copy`](../clients/wodenbase_replication/README.md#direct-copy-from-mysql)
  streams one or more databases directly to a fresh Wodenbase destination
  and verifies them without client-side transfer files. Compatible targets
  scan plain tables using [parallel row digests](statement/admin/checksum-table.md#logical-digest-for-direct-migration).
  Other tables use full client-side readback.
  [Direct copy commits in batches](../clients/wodenbase_replication/README.md#commit-boundaries-during-copy)
  of up to one million rows or 256 MiB by default. A failed table may
  retain committed batches. Use `--commit-rows 0 --commit-bytes 0` to
  request whole-table transactions.
  After loading, the client
  rereads MySQL and reports any differing rows and fields. Run
  [`wodenbase_replication diff`](../clients/wodenbase_replication/README.md#compare-live-databases)
  to repeat the live data check without restoring anything. For row differences,
  preview [`repair`](../clients/wodenbase_replication/README.md#repair-wodenbase-rows)
  with `--input changes.json --dry-run` using a complete diff report. Applying
  the plan rereads MySQL and can delete target-only rows. The default is one
  transaction. [Parallel repair](../clients/wodenbase_replication/README.md#parallel-repair-and-large-reports)
  uses separate commits and may require a new comparison after interruption.
  Live checks discover JSON scalar paths on both endpoints. Regenerate older
  reports before repairing JSON tables so target-only values carry their types.
  Keep both endpoints
  quiescent and repeat the full diff before cutover. To retain a reusable
  export, use `dump` and `load` with CSV, Parquet or SQL files. Spatial columns
  retain the SRID and WKB. JSON columns transfer as text by default.
  For JSON dates, exact decimals and binary types, use `--json-mode typed`
  for copying, dumping and subsequent comparisons or repairs. See
  [JSON transfer modes](../clients/wodenbase_replication/README.md#json-scalar-types).
  By default, `copy` and `load` disable foreign key checks on target
  sessions. Use [`--foreign-key-checks on`](../clients/wodenbase_replication/README.md#foreign-key-checks)
  to reject orphan rows during import. Matching row digests alone cannot
  establish referential integrity.
  For non-UTF-8 text, check [character bytes and Unicode text](../clients/wodenbase_replication/README.md#character-bytes-and-unicode-text)
  and provide temporary table privileges before loading.
  For cross-database foreign keys, restore external
  parents first or transfer the related databases together. A grouped
  restore can bootstrap cyclic relationships in an empty destination.
  When restoring to MySQL, the loader checks effective text collations
  against external or retained parent keys before replacing child tables.
  On MySQL with `lower_case_table_names=2`, match the spelling of existing
  databases, tables and views exactly, even with `drop` or `skip`.
  Check [identifier case and collisions](../clients/wodenbase_replication/README.md#identifier-case-and-collisions)
  before transferring schemas between servers with different name rules.
  See [transferring related databases](../clients/wodenbase_replication/README.md#transferring-related-databases-together). Wodenbase native vectors and sequences
  require a Wodenbase destination. If the snapshot includes all final
  changes, skip the replication channel and its shutdown commands.
- **Shorter cutover.** Load a consistent snapshot and use the built-in
  MySQL receiver to replay later ROW/FULL changes. [Parallel apply](configuration.md#parallel-mysql-replication)
  can help independent transactions catch up. Freeze source writes again for
  final validation and cutover.

wodenbase stores data in its native heap format. Export schema and typed data
from MySQL into a fresh wodenbase directory. InnoDB directories and MySQL
physical backups require their original engine for reading. READ COMMITTED is
the default isolation level. REPEATABLE READ uses snapshot isolation, with
the concurrency rules described in [MVCC and locking](mvcc-and-locking.md).

## Preflight

SQL exports can contain line breaks inside quoted identifiers. Use the
client to read complete statements. It checks generated INSERT headers,
statement boundaries and JSON helper ordering during file verification.

Inventory tables, partitions, generated columns, character sets, collations,
constraints, routines, triggers, events, accounts and grants. Reject or adapt
unsupported TABLESPACE, RESOURCE GROUP, plugin and engine features before import.
Check unsigned/DECIMAL precision, zero dates, TIMESTAMP ranges, JSON semantics and
case-sensitive application assumptions. When migrating FLOAT, use a current
exporter and preserve the original source. Older text dumps may have lost
precision even if their original verification passed. Re-export and compare
against the unchanged original before cutover. See [FLOAT precision and earlier
dumps](../clients/wodenbase_replication/README.md#float-precision-and-earlier-dumps). Disable destination scheduled events
while loading and ensure no independent destination writers are active.

For geometry columns, inventory [spatial reference systems](../clients/wodenbase_replication/README.md#spatial-reference-systems).
Freeze changes to the SRS catalog and compare coordinate axes on each
target. Wodenbase requires matching built-in definitions. MySQL can
create missing definitions with explicit `--create-missing-srs` permission.
Conflicting definitions always stop the restore. Check application
predicates against [spatial function limits](function/spatial/README.md).

Review [calendar dates and timestamps](../clients/wodenbase_replication/README.md#calendar-dates-and-timestamps)
before restoring date defaults or moving Wodenbase TIMESTAMP values to
MySQL. The loader uses UTC and checks target support with temporary
tables. Include existing tables in other selected schemas when planning
for the extra staging space and readback.

Use a current `wodenbase_replication` build at both ends. The client
requires manifest version 3. Re-export earlier development dumps from the
original database. The current format preserves creation settings and
[ENUM ordinals and SET masks](../clients/wodenbase_replication/README.md#enum-ordinals-and-set-masks).
For SET columns with empty members and for unique keys on ENUM columns
with empty members, the Wodenbase loader needs permission to create
temporary tables to check target behavior. A target that conflates
distinct keys with identical display values fails this check.
Confirm that the destination engine honors creation
settings by executing representative queries as well as checking metadata.
When replacing or appending to existing data, allow temporary tables for
[generated column checks](../clients/wodenbase_replication/README.md#generated-columns).
A stored expression can reflect a different historical SQL mode even
when the current schema and writable fields match. Check the computed
values before cutover.

If an object's recorded database collation differs from today's schema
default, the loader stops before replacement. An offline target can opt in
to [restoring historical defaults](../clients/wodenbase_replication/README.md#restoring-historical-defaults)
with `--restore-database-collations`. This requires ALTER and temporarily
changes the default for the entire database. Keep the recovery SQL until
the final default and object behavior have been checked.
See [stored object settings and manifest versions](../clients/wodenbase_replication/README.md#stored-object-settings-and-manifest-versions).

For [cross-database views](../clients/wodenbase_replication/README.md#cross-database-view-dependencies),
include referenced databases in the same restore or install matching
dependencies beforehand. The loader checks table layouts, view definitions
and stored function signatures before replacing objects. Verify external
data separately. Test DML through each view the application updates.

Review [stored program dependencies](../clients/wodenbase_replication/README.md#stored-program-dependencies).
A routine may be created successfully even if its external dependencies are
unavailable. Restore the referenced schemas together, or install the external
tables, views and routines first. Check dynamically constructed SQL with the
application, and test event bodies before enabling schedules.

By default, `copy` and `dump` include [related accounts, grants and password hashes](../clients/wodenbase_replication/README.md#users-and-privileges).
Stop account changes during migration. Protect `auth/*.sql` as credential
material and use verified TLS. For grants with locked new users, pass
`--skip-password-hashes`. For data and objects only, pass `--users none`.
Missing definers are still created locked. Existing accounts retain their
target credentials. Test original application passwords, TLS requirements
and login restrictions before switching traffic.

Review [database grant patterns](../clients/wodenbase_replication/README.md#database-grant-patterns)
and default roles before restoring identities. The default `related`
scope narrows database grants to the selected schema. Full grants can
have different effects across engines, especially for underscores in
multibyte database names, overlapping patterns and different
`partial_revokes` settings. Test both permitted and denied operations
with a dedicated user before cutover.

## Consistent initial data

For an offline migration, stop all source writers, including jobs, scheduled
events and DDL. Keep them stopped until the target passes validation.

For replication, first configure `binlog_format=ROW` and `binlog_row_image=FULL`
on MySQL. Existing sessions must also use those settings. Pause all writers,
take the snapshot and record `SHOW MASTER STATUS` and GTID state at the same
boundary. Retain all subsequent logs until the receiver has applied them.

Export SHOW CREATE definitions and typed table data with a driver, then apply
reviewed definitions and parameterized INSERTs on wodenbase. Keep exact numerics and
binary values lossless. Load referenced tables before dependent ones. Import
stored programs with whole-statement API requests (DELIMITER is a client command).
For procedures using [prepared statements](../clients/wodenbase_replication/README.md#prepared-statements),
include the referenced databases and check unresolved runtime SQL before cutover.
Prevent trigger side effects from duplicating already-exported rows: install
triggers after loading data. Check each table's trigger membership, timing
and execution order before resuming writes. For partial restores see
[trigger ownership and execution order](../clients/wodenbase_replication/README.md#trigger-ownership-and-execution-order).
Install routines, events, users/grants and RLS only
with reviewed semantics. Native features require separate handling.

If you use `mysqldump`, inspect its GTID, lock, tablespace, definer and
session-setting statements. Test the exact file on a disposable target and
resolve any import errors before cutover.

For an online snapshot, use tooling that establishes a consistent snapshot and
matching binlog/GTID coordinate, including DDL coordination. Separate SELECTs
under wodenbase's RC or arbitrary source queries plus a later status read do not form
such a snapshot. If that coordination is unavailable, use the stopped-writer path.

## Continue from the captured coordinate

For an offline migration, go directly to [validation](#validate-and-switch).

After loading the complete snapshot, configure a dedicated source replication
account and secure transport. Use the real captured file and position:

```sql
CHANGE REPLICATION SOURCE TO
  SOURCE_HOST='mysql.example', SOURCE_PORT=3306,
  SOURCE_USER='repl', SOURCE_PASSWORD='replace-with-protected-credential',
  SOURCE_LOG_FILE='binlog.000123', SOURCE_LOG_POS=456,
  SOURCE_SSL_MODE='VERIFY_IDENTITY', SOURCE_SSL_CA='/etc/wodenbase/source-ca.pem'
FOR CHANNEL 'migration';
START REPLICA FOR CHANNEL 'migration';
SHOW REPLICA STATUS FOR CHANNEL 'migration';
```

The filename/position are illustrative; never use them or the first available log
as a substitute for the snapshot boundary. GTID auto-position also requires the
correct imported executed state, not just SOURCE_AUTO_POSITION=1. See
[receiver configuration](statement/replication/change-replication-source.md).
Configuring the channel enables `wb_replica_read_only` by default, before
START; finish local snapshot loading before this step. This guard also affects
root. Treat its saved source password as plaintext credential material: keep
channel paths and backup copies private to the server account, as described in
the [security guide](security-deployment.md).
Resume source writes only after its subsequent history is retained and the
snapshot boundary is fixed. Inspect both receiver and applier errors. Replication
SQL success alone does not mean data is caught up.

## Validate and switch

For a replicated migration, stop source writers again, capture the final source
coordinate and wait until wodenbase applies it. For an offline migration, keep
the source frozen. Compare counts, key ranges and canonical ordered content digests
at this common boundary. Include multilingual text, bytes, exact DECIMAL, temporal
precision, JSON, foreign keys and application transactions. Test imported
routines, triggers and events separately during rehearsal. Run events on only
one writer. For an offline migration, switch application connections after
validation and retain the source for [rollback](#rollback).

### Finish a replicated cutover

Stop the receiver at the validated boundary. While the read-only guard is
active, `CALL` is available for procedures the server can verify as read-only.
The guard blocks writes and dynamic SQL inside routines. Check that all
receiver IO and SQL threads have stopped before disabling the guard.

```sql
STOP REPLICA FOR CHANNEL 'migration';
SHOW REPLICA STATUS FOR CHANNEL 'migration';
SET GLOBAL wb_replica_read_only = OFF;
```

`STOP REPLICA` alone can leave `@@GLOBAL.wb_replica_read_only` enabled.
`START REPLICA` enables it again by default. Finish or roll back local write
transactions before resuming replication.

Preserve the final status. Before allowing independent destination writes,
set `skip_replica_start=ON` in the wodenbase option file if retaining the
channel, or remove the channel after recording recovery coordinates. Leave
`WB_REPL_START` unset. On older releases without this option, use
`WB_SKIP_REPLICA_START=1` in the service environment. This keeps a
restart from replaying source changes over local writes. Switch application
connections only after validation.

### Rollback

Keep the frozen source until acceptance. Before destination writes, rollback can
return clients to that unchanged source. After destination writes, it requires
reconciliation or a separately validated reverse replication plan. Never assume
native features, RLS or vector values can flow to stock MySQL. See
[version changes](changing-versions.md) and [replication boundaries](mysql80-compatibility.md#10-replication).
