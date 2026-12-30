# wodenbase 1.2.1

[Official release](https://github.com/yzsind/wodenbase/releases/tag/v1.2.1) ·
[Downloads](#downloads) · [New features](#new-features) ·
[Performance improvements](#performance-improvements) · [Fixes](#fixes)

Compared with [1.2.0](release-notes-1.2.0.md), this release lets operators
change more settings online, reduces repeated work in joins and large JSON
updates, and adds a way to compare read-only queries before migration.
The MySQL compatibility baseline remains **8.0.46**.

> **Back up before starting 1.2.1 on a 1.2.0 data directory.** The first
> writable startup can perform a one-way storage upgrade. Keep the original
> binary, a verified backup and its keys. Switching binaries alone cannot
> roll back the upgrade.

## Moving from 1.2.0 to 1.2.1

| Physical format | 1.2.0 | 1.2.1 |
| --- | --- | --- |
| MVCC row | 9 | 13 |
| Undo binary | 15 | 19 |
| Catalog / WAL | 80 / 45 | 80 / 45 |
| Heap page / overflow / JSONB | 15 / 4 / 1 | 15 / 4 / 1 |

1. **Rehearse on a copy.** Check the [format registry](storage-format-versions.md).
   An initialized directory with v9 rows and v15 undo qualifies only when all
   other core formats match. Otherwise use a logical export and import into
   a fresh directory. The intermediate v10/v16 through v12/v18 development
   formats do not qualify.
2. **Stop the old server.** Start 1.2.1 in normal writable mode with WAL
   durability. Memory mode, read-only opens and offline backup preparation
   cannot initiate the upgrade. The server records the upgrade before WAL
   replay and keeps the storage UUID. If interrupted, restart with 1.2.1.
   Never replace the control file or clear its flags.
3. **Verify the result.** Wait for the MySQL listener, check critical queries,
   indexes and historical reads, then test a restart. Old and new rows can
   share a page. New writes convert legacy rows as needed, avoiding a full
   rewrite at startup. Old undo remains readable until purged or compacted.
4. **Create a new full backup and reseed native replicas** with the same
   build. The directory upgrade does not authorize cross-version physical
   restore or rolling native replication upgrades.
5. **To roll back**, restore the pre-upgrade backup with 1.2.0 into a separate
   directory and reconcile later writes, or transfer current data logically
   to a fresh 1.2.0 instance. The mixed-format requirement survives checkpoints.
   Review [stored name casing](changing-versions.md#stored-object-name-casing)
   before moving routines, triggers or events back to 1.2.0.

See the [in-place upgrade guide](changing-versions.md#upgrading-a-v9-row-and-v15-undo-directory-in-place)
for recovery details and [migration defaults](#migration-defaults) before
running existing transfer scripts.

## Downloads

| Platform | GitHub | China download acceleration |
| --- | --- | --- |
| macOS Apple Silicon | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-macos-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/wodenbase-1.2.1-macos-arm64.tar.gz) |
| Linux x86_64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-linux-x86_64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/wodenbase-1.2.1-linux-x86_64.tar.gz) |
| Linux ARM64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-linux-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/wodenbase-1.2.1-linux-arm64.tar.gz) |
| Windows x64 | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-windows-x86_64.zip) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/wodenbase-1.2.1-windows-x86_64.zip) |
| Build information | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-build-info.json) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/wodenbase-1.2.1-build-info.json) |
| SHA-256 checksums | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/SHA256SUMS) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.1/SHA256SUMS) |

Verify the downloaded archive against `SHA256SUMS`. Each package includes
`wodenbase`, `wodenbase-cli`, `wodenbase-backup`, `wodenbase_replication`,
a runtime README and licenses. Linux packages include the systemd installer.
Windows includes the native service installer.

## New features

### Online configuration and startup progress

- The [dynamic settings tables](configuration.md#dynamic-storage-and-service-limits)
  document 94 controls covering memory, session limits, query planning,
  Hash Join spill, workers, backups, service quotas, replication and recovery.
  Use `SET GLOBAL` for live changes and `SET PERSIST` to retain them across
  restarts. Check when each setting applies. For example, new sessions inherit
  temporary table limits, while each Hash Join query keeps its own budget.
- [Preview retention changes](configuration.md#check-for-history-loss) with
  `EXPLAIN SET GLOBAL`. Review affected native replication slots and binlog
  files before changing limits. Live changes that would immediately lose
  additional history are rejected. Future writes and elapsed time can still
  retire logs. A zero binlog byte limit is active. Use `'AUTO'` to remove it.
- On Unix, [SIGHUP reloads](configuration.md#managed-file-and-tls-reload)
  TLS material, AI and HTTP policies, object storage configuration, the
  backup spool path, backup keys and previous REST keys. Each validated
  group can advance independently. Existing connections keep their negotiated
  transport. Check `config_reload_%` metrics in `information_schema.WB_ENGINE_STATUS`.
- [Startup logs](configuration.md#startup-log) report WAL scan, analysis,
  redo, undo, heap validation, index validation and rebuild progress.
  Percentages refer to individual phases. The listening message signals readiness.

### SQL and MySQL compatibility

- [Locking joins](mvcc-and-locking.md) can take literal or parameter batches
  from a tableless `SELECT` or `UNION ALL`. Repeated keys preserve duplicate
  results. Only matching physical rows are locked, with support for
  `FOR UPDATE OF ... SKIP LOCKED`.
- [Joined UPDATE](statement/dml/update.md) supports a correlated `EXISTS`
  or `NOT EXISTS` condition in a top-level conjunction for eligible single-table
  subqueries. The executor rechecks the condition after locking.
- [Geographic ST_Length](function/spatial/st_length.md) measures LineString
  and MultiLineString values in metres by default and supports unit conversion.
  It uses the SRS axes, angular units and spheroid. For higher accuracy on
  WGS84 use `ST_LengthSpheroid`. Geographic `ST_Area` and `ST_Distance`
  remain unsupported.
- [latin1_general_cs](character-sets.md) uses case- and accent-sensitive
  MySQL weights and PAD SPACE semantics for comparisons, ordering and indexes.
- `SHOW` and `information_schema` preserve the spelling of newly created
  procedures, functions, triggers and events. Lookup remains ASCII
  case-insensitive. Existing lowercase names keep their stored spelling.

### Migration and query comparison

The [migration client](../clients/wodenbase_replication/README.md) adds
[`compare-sql`](../clients/wodenbase_replication/README.md#compare-query-performance).
Preview candidate queries from files, slow logs or MySQL Performance Schema.
Only `--execute` runs them on both endpoints. The report compares results and
paired timings so you can investigate mismatches and slower queries before
cutover. Use quiescent copies because the two servers have independent snapshots.

#### Migration defaults

| Operation | 1.2.1 behavior | What to check |
| --- | --- | --- |
| Direct `copy` | Commits each table in batches of up to 1,000,000 rows or 256 MiB of source row data. An oversized row commits alone. | A failed transfer can leave committed batches. Use `--commit-rows 0 --commit-bytes 0` for whole-table transactions. |
| JSON transfer and comparison | `copy`, `dump`, `diff` and `repair` default to text. Identical text can hide type or precision changes. | Use `--json-mode typed` throughout for exact decimals, dates and binary values. Older v3 manifests without a mode use typed JSON. |
| Foreign keys | `copy` and `load` disable target foreign key checks by default. | Use `--foreign-key-checks on` to reject orphans during import. Matching row digests alone cannot prove referential integrity. |
| Accounts | `copy` and `dump` include related accounts, supported password hashes and login restrictions by default. Existing target credentials are preserved. | Protect `auth/*.sql` and use verified TLS. Choose `--skip-password-hashes` to omit hashes or `--users none` for data and objects only. Missing definers can still be created locked. |

## Performance improvements

- **Large JSON updates.** Eligible external documents of at least 64 KiB can
  reuse an immutable overflow chain and record multiple edits, including
  changes of different lengths. Edit streams can reach 1 MiB. Replacements
  that exceed the budget or offer little reuse can write a new chain.
  This reduces page allocation and WAL traffic for localized changes.
- **JSON reads and joins.** [JSON_TABLE](optimizer-and-operators.md) can stream
  nested paths and evaluate eligible correlated `COUNT`, `SUM` and `AVG`
  in one pass. Index reads can project just the required members and skip
  unused ranges of contiguous, uncompressed documents. Wide object merges
  reuse encoded subtrees. Wildcard searches can stop after enough matches.
- **Lookups and grouping.** Eligible scalar string lookups use unique indexes.
  Filtered extrema, anti joins and ordered lookups can avoid repeated scans
  or defer fetching payloads. Covering scans reuse validated text prefixes,
  and grouping reuses adjacent identical keys. Derived and lateral queries
  can stream projections and avoid computing unused columns.
- **Writes and concurrency.** Point updates reuse validated plans. Exact
  non-NULL unique keys take precedence over longer ordinary prefixes.
  Correlated writes can reuse probes while rechecking current rows.
  SQL priority classes share worker capacity. Eligible lock waiters lend
  their class slot and contested parallel scans can continue with one worker.
- **Replication and large values.** GTID reporting shares interval snapshots.
  Large-value reads can stream eligible projections and compressed slices
  under memory limits. Direct migration bounds concurrent table copies
  and reports committed batches.

The [JSON measurements](json-audit.md) compare intermediate implementations
under specific workloads. They include cases where contention increased
latency. They do not establish an overall speedup from 1.2.0 to 1.2.1.

## Fixes

- **SQL results and metadata.** Prepared CTEs preserve parameter bindings
  across executions. Column pruning retains dependencies used only by
  `JSON_TABLE`, including inputs from `UNION ALL`. Joined writes preserve
  unmatched left rows and recheck residual predicates. Prepared expressions
  and folded system strings retain their result collations. Truncated
  duplicate-key errors still identify the conflicting index.
- **JSON compatibility.** Object comparison uses bytewise lexical key order
  while `JSON_KEYS` retains its output order. `JSON_VALUE` validates typed
  defaults. `JSON_TABLE` handles numeric rounding, trailing spaces, defaults
  and typed `EXISTS PATH` columns consistently. `JSON_SEARCH` preserves
  distinct rendered paths, and JSON Schema validation distinguishes instance
  field names from schema keywords.
- **Transactions and recovery.** Prepared range updates release newly acquired
  locks on rejected rows and keep earlier locks. Graph writes recheck locked
  targets for newer commits. Rollback preserves large-value storage and
  validates overflow links. Empty local indexes are initialized correctly.
  WAL now records their initial B-tree pages so recovery can restore a torn
  header. Clean shutdown completes outstanding checkpoint work.
- **Settings and replication.** [MySQL variable aliases](configuration.md#mysql-variable-aliases)
  share a value and persisted key. The newest timestamp wins for older
  duplicate settings. Binlog startup uses the replayed configuration.
  Per-channel workers flush completed relay groups on deadline and retry
  progress writes even when no heartbeat arrives.
- **Migration safety.** Restore checks case-sensitive spelling requirements,
  foreign key collations and SQL statement boundaries before replacing
  tables. Typed JSON checks discover paths on both endpoints and reject
  stale repair data. Regenerate old JSON comparison reports before repair.

## Build and validation scope

Release builds use Rust 1.95.0 and profile-guided optimization (PGO) for
all four executables. Training covers SQL, TLS, transactions, backup commands
and migration dump, load and verification in CSV, SQL and Parquet. Direct
copy, diff and repair are outside the training workload.

Linux x86_64 and ARM64 target glibc 2.17 or newer. ARM64 training and runtime
checks use QEMU on x86_64. Native ARM performance is outside that validation.
See the [build information](https://github.com/yzsind/wodenbase/releases/download/v1.2.1/wodenbase-1.2.1-build-info.json)
for source identity, profile hashes, archive contents and completed checks.
