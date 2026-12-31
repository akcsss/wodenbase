# Operations Configuration

These settings describe the current source checkout. See [startup configuration](configuration.md)
for option syntax, precedence and persistence, and the [option registry](configuration-registry.md)
for accepted startup names and validators.

## Server-side file access

`secure_file_priv` defaults to `NULL`: server-side `LOAD DATA INFILE`,
`SELECT ... INTO OUTFILE` / `DUMPFILE`, and `LOAD_FILE()` cannot access server
files until an administrator explicitly configures a policy. To permit an
import/export directory, run `SET GLOBAL secure_file_priv='/absolute/directory'`.
An empty value explicitly permits unrestricted paths; prefer a dedicated
directory. The existing `FILE` privilege checks still apply. `LOAD DATA LOCAL`
uses client-supplied data and is controlled separately by `local_infile`.

## Failed SQL diagnostics

Automatic failed-statement detail logging is disabled by default. Set the
process environment variable `WB_FAILED_SQL_LOG=1` to enable it for diagnosis.
It admits at most eight failures per one-second window across all connections
and SQL shapes, summarizes suppressed failures on the next active window, and
limits SQL/error text to 4096 UTF-8 bytes each. Failed statements' automatic
DDL/slow diagnostic lines share this gate. Client errors and statement/error
counters remain available; explicitly enabled audit, general, and slow query
logs keep their own settings and destinations.

The error log separately records bounded `[memory-rejection]` summaries
for statements that finish with a tracked memory admission error (1037).
Each line includes the connection ID, the Performance Schema digest hash
when available, the failed reservation's category, boundary and byte
counts, and the source location when known. The controlled memory,
ordinary SQL limit and host pressure fields describe the sample at logging
time. A dash indicates an unavailable digest or source location.
The summaries contain no SQL text, parameters or client error messages.
They are independent of `WB_FAILED_SQL_LOG` and limited to eight per
one-second window across the process. The first line in the next active
window reports the suppressed count. Recovered spill attempts, user-defined
conditions and errors without admission information do not produce a line.

## Backup Resource Budgets

The following startup options also accept the corresponding `WB_` environment
variable (uppercase option name, for example `WB_BACKUP_COPY_THREADS`). All accept [online GLOBAL changes](configuration.md#dynamic-storage-and-service-limits). Use `SET GLOBAL wb_backup_freeze_budget_ms`
to change the final barrier budget, including for backups still in pre-copy.
A barrier already in progress retains its budget through handoff. The initial
drain and native replication drain use separate timeouts. Startup options accept unsigned decimal integers. Use raw byte counts for byte limits.

| Config option | Default | Accepted values / scope |
| --- | --- | --- |
| `backup_workers` | 2 | 1–8; bounded workers per database, with process-wide task admission |
| `backup_queue_capacity` | 64 | 1–256; queued tasks per database; a full queue returns an error |
| `backup_copy_threads` | Half of available CPUs, rounded up, at most 64 | 1–64, additionally capped at `backup_open_files / 4`; shared copy/hash/sync bulk slots |
| `backup_open_files` | 64 | 16–4096; backup data-handle budget, excluding database, WAL and control handles |
| `backup_bandwidth_bytes_per_sec` | 0 | 0 means unlimited; positive values throttle aggregate backup bulk bytes per process |
| `backup_chunk_memory_bytes` | 134217728 | 8388608–1073741824; aggregate copy/hash scratch, also subject to unified memory admission |
| `backup_spool_limit_bytes` | 17179869184 | At least 4194304; operation temporary-space admission, including restore plan/cache estimates |
| `backup_freeze_budget_ms` | 1000 | 1–30000; final capture gate budget, checked again after durable handoff |
| `backup_foreground_commit_target_us` | 0 | 0 disables feedback; 1–60000000 enables bounded bulk delays when recent commit EWMA exceeds the target |

Queued work captures its file, thread, scratch and spool settings when
the worker starts. Existing tasks retain their budgets. Subsequent shared
copy reservations must also fit the current process ceiling. Reducing it
does not revoke existing permits. `wb_backup_copy_threads` reports the
requested value or `AUTO`. The latter derives half the available CPUs,
rounded up and capped at 64. `SHOW WB BACKUP STATUS` reports effective
`copy_threads` in `Backup_Resources` after the file cap. Actual grants can
be smaller because of contention, scratch limits or foreground pressure.

Bulk transfers recheck bandwidth at chunk and retry boundaries. A whole
file already being copied without throttling can finish first. Each
running seal subprocess keeps the settings supplied at launch. A new
child receives the parent task's effective budgets and granted thread
count. Independent command-line tools read their own configuration.
Changing the foreground target starts a fresh sampling period.

The seal child receives effective memory/cache/temp configuration, including
config-file overlays, and only the copy slots reserved by its parent. The parent
releases these grants before its final sync. Bulk tasks use lower scheduling
priority where supported. Queued WAL tasks retain immutable identity/LSN tokens;
file generations are acquired when execution begins. Cancellation interrupts
resource and bandwidth waits. Rollback, WAL retention and management operations
have a separate control path; raising `MAX_PENDING_WAL_BYTES` remains possible
while an archive worker is blocked.

These limits are admission controls, not an OS-wide file descriptor or RSS cap.
`memory_target` is advisory; `backup_chunk_memory_bytes` does not bound every
metadata allocation or the whole restore process. Parent and child have separate
process-local counters and bandwidth limiters; their copy concurrency is jointly
reserved. Synchronous filesystem operations cannot always be interrupted at the
freeze deadline; an over-budget operation fails and reports the measured phases.
See [backup procedures](backup-and-recovery.md) for diagnostics and recovery.

## Recycle Bin

The [recycle bin](recycle-bin.md) is enabled by default for persistent DROP TABLE, TRUNCATE TABLE and tables removed by DROP DATABASE. It has a seven-day retention target and permits early reclamation under disk pressure. See its configuration table for GLOBAL/SESSION variables, startup option names, defaults and bounds.
