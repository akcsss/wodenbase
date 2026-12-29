# wodenbase_replication

The corrected [wodenbase 1.2.0 release packages](https://github.com/yzsind/wodenbase/releases/tag/v1.2.0)
include this PGO-optimized executable for macOS ARM64, Linux x86_64, Linux ARM64
and Windows x64. On Windows, use `wodenbase_replication.exe`. Source builds and
standalone tests continue to use this directory's independent Cargo manifest.


`wodenbase_replication` transfers one or more databases between MySQL and
Wodenbase over the MySQL protocol. Use `copy` to stream directly from
MySQL to Wodenbase, `diff` to compare live databases and `repair` to apply
row differences to Wodenbase. For file transfers in either direction,
`dump` and `load` can run on different machines.

## Offline migration

Stop source writes, DDL and scheduled jobs and drain in-flight transactions
before starting. Keep the source frozen through verification and cutover.
Keep other writers and scheduled events off the target. The client does not
lock the whole server, coordinate online snapshots or replay the binlog.

Build the client from this directory. Release packages strip symbols from
the migration executable. Omit the `--config` option to retain symbols
for profiling or crash diagnosis.

```sh
cargo build --release --locked --config 'profile.release.strip="symbols"'
WR=./target/release/wodenbase_replication
```

### Direct copy from MySQL

Run the client on a machine that can reach both servers. This example
creates `app` on Wodenbase and verifies it before returning success.

```sh
"$WR" copy -h 127.0.0.1 -P 3306 -u reader -D app \
  --target-host 127.0.0.1 --target-port 8738 --target-user writer -p
```

JSON columns use [text mode](#json-scalar-types) by default. For JSON values
created with SQL types such as DATE or DECIMAL, pass `--json-mode typed`
to preserve their types and precision.

`copy` and `load` default to [`--foreign-key-checks off`](#foreign-key-checks).
Use `--foreign-key-checks on` to reject rows with missing parents during import.

The source uses `-h`, `-P`, `-u` and `--ssl-ca`. The target uses
`--target-host`, `--target-port`, `--target-user` and `--target-ssl-ca`.
The default ports are 3306 and 8738. Use both CA options to verify each
server's identity. With `-p` the client prompts for the source password
first, then the target password. For automation set
`WB_REPLICATION_SOURCE_PASSWORD` and `WB_REPLICATION_TARGET_PASSWORD`
separately. Copy ignores `WB_REPLICATION_PASSWORD`.

Repeat `-D` for related databases. Alternatively, run
`"$WR" copy --config copy.toml -p` with the following settings.

```toml
threads = 8

[source]
host = "127.0.0.1"
port = 3306
user = "reader"
database = "app"

[target]
host = "127.0.0.1"
port = 8738
user = "writer"
```

The existing `[dump]` and `[load]` sections also work as source and target.
Use one section per endpoint. File paths and output formats in the TOML
file are unused. Omit `--dir`, `--chunk-rows` and `--format` on the command
line. `--threads` sets a shared worker budget for the group. For copy,
each active worker may use a connection on each server, in addition to
the coordinator.

During direct copy, tables with at least 250,000 estimated rows share
two writer slots across the group. At most two databases run concurrently.
Within each dependency level, smaller tables have their own queue. When
both queues have work and at least two workers are available, one or more
workers can start smaller tables immediately. Large-table workers can
take smaller tables once the large queue empties. The same two-slot limit
applies to deferred index builds during copy.

An eligible large table with an integer primary key prefix can use up to
two source readers feeding one target writer through a bounded queue. These
readers count toward the thread budget. Row estimates affect scheduling
only. The client still reads and verifies all rows.

Source sessions for `copy`, `dump`, `diff` and `repair` raise a positive
`net_write_timeout` below 3,600 seconds to 3,600 seconds. A longer timeout
or a disabled timeout stays unchanged. This gives the source more time
to send rows when the target is slow. Target and global settings stay
unchanged.

Workers report failures to stderr immediately. For a failed batch of
INSERTs, the client reports the error before requesting rollback. The
coordinator still waits for in-flight work and cleanup before returning
the final error. Do not start another copy into the same destination
while the first process is running.

The client keeps definitions in memory and streams rows through a
`LOAD DATA LOCAL INFILE` callback. It uses batched INSERT for types that
need SQL expressions, when the target disables LOCAL, or with
`--no-local-infile`. No client-side data, DDL or manifest files are written.
Database servers still use their own storage, logs and temporary space.

- Copy and dump default to [related accounts and their password hashes](#users-and-privileges).
  Use `--skip-password-hashes` for grants with locked logins or `--users none`
  to skip account selection. Missing definers can still require locked accounts.
- Use a fresh destination. Only `--on-existing error` is supported. A table
  or object conflict stops the group before target changes. Database names
  follow the target's identifier case rules.
- Copy checks actual row counts and content digests against a full target
  scan, then verifies definitions and selected grants. A failed copy
  can leave committed batches, incomplete tables and other objects. Inspect the target before
  retrying. There is no resume file or standalone `verify` input.

#### Commit boundaries during copy

By default, each table commits every **1,000,000 rows or 268,435,456 bytes
(256 MiB)**, whichever comes first. Set one limit to zero to disable it.
Set both to zero for one transaction per nonempty table.

```sh
# Row limit only
"$WR" copy --config copy.toml --commit-rows 100000 --commit-bytes 0 -p
# Whole-table transactions
"$WR" copy --config copy.toml --commit-rows 0 --commit-bytes 0 -p
```

Both paths count the source text-protocol row bytes, including field lengths
and any extra projected fields, before SQL quoting or LOAD escaping. This
does not measure WAL or disk usage. A row that would exceed the remaining
byte budget starts the next batch. A single oversized row commits alone.
The final partial batch commits at the end of the stream.

Each LOAD batch uses a separate autocommit `LOAD DATA LOCAL INFILE`
statement. The target writer applies the limits across all source ranges.
The INSERT path groups multiple SQL statements into a transaction and
flushes pending rows before COMMIT. Both paths check affected rows per
batch and retain the whole-table digest for verification.

Look for `batch committed` on stderr for the batch number, rows, bytes
and cumulative confirmed rows. The `committed db.table` line still marks
the end of the table. Earlier batches remain visible if a later batch
fails. A lost acknowledgement or a warning after an autocommit LOAD
can leave additional rows on the target. Inspect the target before retrying.
Parallel ranges can arrive out of order, so the cumulative row count
cannot be used as a restart offset.

#### Full verification during copy

After data and indexes are ready, `copy` runs the same live comparison as
[`diff`](#compare-live-databases) on the copied tables. It reads MySQL
again while Wodenbase scans the target. The digest accumulated during
transfer is an additional check. Each endpoint may use up to `--threads`
workers plus a metadata connection. Allow time for the second MySQL scan.

When a range differs, `copy` automatically rereads the affected rows on both
sides and emits a JSON report. It exits with status 2 and does not repair
the differences. The data check precedes late object restoration. A write
error, a connection failure or a failed DDL check is an operational error
and may prevent a data comparison. Use `diff` on the available tables to
inspect a partial migration. A matching data report alone does not establish
that object restoration succeeded.

The verifier shares the `--threads` budget across concurrent tables and
page-range workers. It schedules the largest tables first using actual
source row counts. When a scan finishes, its slots become available to
the remaining tables. To divide the free slots, the scheduler considers
large tables individually and smaller tables as a group. It assigns each
extra slot to the group or table with the most rows per worker. A table's
degree stays fixed during its statement, so it keeps a single read snapshot.
The log shows actual workers and elapsed time for each table assigned
multiple slots. The server can use fewer workers for small heaps.

Older Wodenbase releases and tables needing a different projection use
a full SELECT with client-side hashing. This includes generated columns,
JSON, spatial data, non-UTF-8 text, binary data, ENUM, SET and FLOAT. The
verification log reports how many tables used each path and the maximum
workers used for a single table. The `readback` timer covers target
metadata checks and data verification for both paths.

Use `--client-verify` on `copy` or `diff` to force the full SELECT path.
Both modes verify all rows. File-based `load` and standalone `verify`
continue to use their existing manifest-based checks.

### Compare live databases

`diff` is read-only. It compares base tables from MySQL and Wodenbase
without a dump directory, a previous copy, or a saved checksum. Use the
same endpoint options, prompts and environment variables as `copy`. Both
accounts need SELECT and metadata visibility on the entire selected scope.

```sh
"$WR" diff --config copy.toml -p
"$WR" diff -h 127.0.0.1 -P 3306 -u reader -D app \
  --target-host 127.0.0.1 --target-port 8738 --target-user reader -p \
  --threads 8 --table orders --table items --output changes.json
```

- Repeat `-D` for multiple databases. A repeated `-t` or `--table` restricts
  each selected database to those names. By default all visible base tables
  on both sides participate. Views, programs, grants and index definitions
  are outside the standalone data comparison.
- `diff` writes one JSON document to stdout. `copy` writes it on data
  differences. With `--output PATH`, either command writes the data report
  to a **new** file, even if the data matches. A report may contain sensitive
  values. Only use a complete report from exit status 0 or 2. Diagnostics
  and timings go to stderr.
- `--max-diffs N` limits detail objects while still counting all differences.
  Use zero for a summary only. The default includes all differences.
- Exit status 0 means success, 2 means differences, 1 means an operational
  failure. Keep both endpoints quiescent through all comparison passes.
  Parallel reads do not share a cross-server snapshot. If a detail scan
  disagrees with its first-pass digest, comparison fails rather than
  presenting an inconsistent result as complete.

The JSON contains `differences` and a `summary` with row and range counts,
numbers of missing, extra and modified rows, changed fields, other issues,
reported detail objects and a truncation flag.

| Kind | Detail |
| --- | --- |
| `MISSING` | Only in MySQL. Includes the source row and excess count. |
| `EXTRA` | Only in Wodenbase. Includes the target row and excess count. |
| `MODIFIED` | Equal key. Each entry in `changes` gives `column`, `source` and `target`. |
| `MISSING_TABLE`, `EXTRA_TABLE`, `COLUMN_MISMATCH` | Missing table or incompatible column layout. The table is excluded from compared row totals. |
| `SOURCE_TABLE_DISAPPEARED`, `CHANGED_SINCE_COPY` | A copied table disappeared, or both live sides agree but differ from the transferred rows. |

The preferred identity is a common primary key, followed by a common
unique index with non-null columns. Composite keys use every component.
Matching uses exact projected bytes, including case. A key change appears
as a missing row and an extra row. Without a reliable shared key, rows are
compared as a multiset. Repeated differences have a `count` and a null
`key`. A changed unkeyed row cannot be paired unambiguously.

SQL NULL is JSON null. Numeric and temporal values are strings to preserve
precision. Binary values use `hex`, non-UTF-8 text includes its native hex
and decoded text, ENUM/SET use ordinals or masks, geometry uses SRID/WKB,
and JSON columns use the server's text in the default mode. With
`--json-mode typed`, they use canonical text and scalar type tags.
In typed mode, live comparison and repair discover candidate JSON paths on both endpoints.
This can add a target read of the JSON columns. Target-only dates, decimals
and unsigned values retain their type tags even when MySQL has no rows.
Regenerate older difference reports before repairing tables with JSON.

#### Range comparison

The verifier uses the [versioned Wodenbase digest](../../docs/statement/admin/checksum-table.md)
for compatible tables. Large tables with a leading integer key are divided
into up to 4096 disjoint ranges. Source statistics size the ranges. Open
ends catch target keys outside the source bounds. The server accumulates
the range counts and order-independent XXH3-128 sums in one parallel scan.
MySQL readers stream disjoint groups of ranges. Small tables and other
key types start with a table-wide comparison.

Only unequal ranges require a detail pass. Oversized groups are split by
successive bits of the key hash, or the full row hash without a key.
The detail map targets about 96 MiB plus buffers and individual large
rows. Hash subdivision can reread an entire range. Many differences or
a highly skewed key can cost more than a sparse comparison. This is a
non-cryptographic consistency check, and hash collisions are possible.

### Compare query performance

Build this checkout to use `compare-sql`. Start with a preview. The file
preview runs offline. Online previews read the selected MySQL instrumentation
tables without sending candidate queries to either server. Only the CLI
flag `--execute` starts a paired run. Use one database, specified with
`-D app` or `[source].database`, and the same endpoint and password options
as `copy`. The aliases `[dump]` and `[load]` also work. File settings and
migration worker counts have no effect on comparison.

Use dedicated accounts with SELECT on the required base tables and metadata
visibility. Give the collecting account SELECT on the relevant log or
Performance Schema tables. Use a trusted CA on each endpoint. A connection
without a CA does not verify server identity. Prefer collecting on the
original server, reviewing a private export, and timing on two isolated
copies. Freeze writes and DDL and check the data with `diff` first.
Even read-only queries consume resources and can enter the logs again.
There is no shared snapshot between servers.

```sh
# Preview the most expensive templates by cumulative statement time.
"$WR" compare-sql --config pair.toml -p --from pfs --top 20

# Collect concrete statements from recent events.
"$WR" compare-sql --config pair.toml -p --from pfs --pfs-mode history-long \
  --rank count --samples-per-template 2 --export-sql selected.sql --output preview.json

# Read the source log table or a complete, local slow log copy.
"$WR" compare-sql --config pair.toml -p --from slow-table --min-ms 100
"$WR" compare-sql -D app --from slow-file --slow-log-file mysql-slow.log \
  --since 2026-12-01T00:00:00Z --until 2026-12-02T00:00:00Z

# Preview a reviewed SQL file, then measure against both servers.
"$WR" compare-sql -D app --from file --sql-file selected.sql
"$WR" compare-sql --config pair.toml -p --from file --sql-file selected.sql \
  --execute --runs 40 --output comparison.json
```

**Inputs and selection**

- `file` accepts UTF-8 SQL, an optional BOM, MySQL comments, quoted
  semicolons and multiline statements. Semicolons separate statements.
  The last terminator is optional. Repeated statements retain separate
  positions. Only read-only SELECT queries referencing business tables are
  candidates. For example, a file with the following three statements yields
  one candidate.

  ```sql
  SHOW TABLES;
  SELECT 1;
  SELECT id, total FROM orders WHERE id = 7;
  ```

- `slow-table` reads `mysql.slow_log` over the last hour by default.
  Historical rows can be previewed when TABLE logging is inactive. Check
  the producer time zone and use explicit bounds if necessary. The collector
  reads timestamps in UTC. A CSV log may require a full scan even with filters.
  `slow-file` reads a local, stable MySQL 8.0 log copy with time, user,
  timing, schema and timestamp records. Entries without a known database
  require every base table to be explicitly qualified with the selected schema. Both support an inclusive `--since`, exclusive `--until`
  (RFC3339 with offset), and `--min-ms`. File input defaults to the entire log.
- `pfs` uses `--pfs-mode digest` by default. Each cumulative digest bucket
  supplies at most one actual `QUERY_SAMPLE_TEXT`. Its count is a proxy
  for the template's frequency. `--pfs-mode history-long` samples concrete
  `SQL_TEXT` from the bounded recent event history. The client skips missing
  or potentially truncated text and never replaces placeholders in
  `DIGEST_TEXT`. Enable the corresponding consumers separately. The client
  never changes global collection settings or switches input sources.
- Automatic inputs rank templates by `--rank total-time`, `count` or
  `max-time`. Defaults are `--top 20` and up to three distinct statements
  per template outside digest mode. The client takes the most frequent
  statement, the slowest remaining one and then seeded samples. A preview
  can save sensitive original SQL with `--export-sql`. Review this private
  file before use. The exported SQL retains literals and loses historical
  weights. Repeating live collection can select different events.

The client skips DDL, DML, SET, SHOW, DESC, EXPLAIN, HELP and table-free
queries, including DUAL and constant-only CTEs or derived tables.
Only a conservative subset of MySQL query syntax is eligible. It checks
nested expressions, joins, nonrecursive CTEs and set operations. It rejects
cross-schema references, unbound parameters, variables, locking reads,
INTO, executable comments, optimizer hints and functions outside the
deterministic allowlist. Only simple single-table pagination with an
ORDER BY covering a non-null unique key can run. A file containing
client commands, USE, compound routine definitions or ambiguous framing
can fail as a whole. Provide independent queries in one database.
Execution checks the catalogs on both endpoints and rejects views, unknown
objects and unsupported engines. Preview cannot confirm catalog eligibility.

**Timing and validation**

Each endpoint uses a persistent text-protocol connection, utf8mb4 with
utf8mb4_bin, UTC, strict SQL mode and READ COMMITTED. Every candidate runs
in its own read-only transaction followed by ROLLBACK. The client alternates
which endpoint goes first and shuffles the query order every round. The
elapsed time includes sending the query, waiting for results, transferring
rows and decoding the last packet. It excludes connection setup, transaction
control and rate limiting. Historical log times only affect selection.
This serial measurement includes network latency and cache effects.

Before warmup and after measurement, the client checks metadata, row counts,
NULLs and BLAKE3 digests of text-protocol values. It preserves duplicates
and sorts row digests for unordered results. Use a total ORDER BY to avoid
differences between tied rows. Different encodings or metadata can prevent
a match even when logical values agree. Timed rounds check result shape,
row counts, NULL counts, bytes and warnings. An error or failed validation
excludes the sample from performance conclusions.

The optional `[compare-sql]` section in [replication.example.toml](replication.example.toml)
shows the defaults. CLI values override the section. Each sample gets two
validation pairs, two warmup pairs and 20 measured pairs by default. The
default maximum rate is five candidate queries per second across both
servers. `--timeout-ms` defaults to 5000 and `--max-duration-s` to 1800.
Cancellation requests KILL QUERY on the active connection when possible and
interrupts the TCP stream. A disconnected client cannot guarantee immediate
server termination. Check the cancellation field and server activity.

Limits include 50,000 records, 64 MiB of SQL, 256 KiB per statement,
100 selected samples and 10,000 candidate executions including validation
and warmup. A slow log file can be up to 256 MiB. Results are capped at
100,000 rows, 64 MiB of field bytes, 1024 columns and 16 MiB per packet.
Reduce the input or scope if the client reports a limit.

**Reports and exit status**

Stdout contains one versioned JSON document. Use `--output` for a new file.
Diagnostics go to stderr. The report omits raw SQL and returned values.
Find each sample by location or export position. Inspect `complete`,
`mode`, `collection.skipped`, `summary.coverage` and the per-sample verdicts.
Raw timings use nanoseconds and list source then target regardless of
`source_first`. The report cannot be used as a repair plan.

`paired_ratio` is the median of target/source latency ratios.
`paired_delta_ms` is the median of paired target minus source times.
Regression requires a ratio of at least 1.20, a delta of at least 1 ms,
at least 80% slower pairs and a positive median delta in both orderings.
Improvement uses the reciprocal ratio and opposite direction. Conflicting
directions are inconclusive. At least 20 pairs are needed for a decision
and p95, and 100 for p99. `impact_ms` multiplies the median delta by the
observed count. Treat it as a prioritization estimate within the covered
input. `--min-coverage` sets a fraction from 0 to 1, default 0.

- **0** means a complete nonempty preview or a run meeting the configured gates.
- **2** means a completed comparison found a regression, a result or
  capability difference, a failed coverage gate or unresolved samples
  alongside conclusive results.
- **1** means invalid configuration, no samples, an operational failure,
  cancellation or no conclusive measurement and no clear endpoint difference.
  A run with fewer than 20 pairs can still provide exploratory timings.

### Repair Wodenbase rows

**Pause writes, DDL and scheduled jobs on both servers.** MySQL is authoritative.
`repair` inserts missing rows, updates rows with matching keys and **deletes
rows found only on Wodenbase**. Check the endpoint names and back up the
target first. Use the same connection options as `diff`. Both accounts need
complete data and metadata visibility, including target triggers and foreign
keys. The target account also needs the corresponding DML privileges and
temporary table privileges for some typed JSON values.

Run each step separately. Inspect the differences and preview before applying.
A completed `diff` with differences exits with status 2.

```sh
"$WR" diff --config copy.toml -p --output changes.json
"$WR" repair --config copy.toml -p --input changes.json --dry-run
"$WR" repair --config copy.toml -p --input changes.json --output applied.json
"$WR" diff --config copy.toml -p
```

Without `--input`, the command runs a fresh live comparison and repairs its
results in the same invocation. Use `--dry-run` to preview this mode too.

```sh
"$WR" repair --config copy.toml -p --table orders --table items
```

- A complete data report from `diff` or `copy` restricts work to its listed
  identities. Only use reports from the intended endpoints. The JSON has no
  server identity. If `--table` is specified, all reported tables must be
  selected. Unlisted changes are outside this repair. Run a separate full
  `diff` to check for them.
- Each worker reads MySQL in a read-only consistent snapshot and checks
  the current Wodenbase rows before writing. Values come from MySQL.
  Already equal entries are skipped. Changed differences, truncated reports,
  schema or transfer issues and inconsistent totals stop the operation.
  Schema, grants and remaining copy phases require separate handling.
- Common keys permit targeted reads. Tables without a reliable key require
  full scans to compare duplicate counts. Deletions use freshly locked
  Wodenbase `ROWID` values. A real column shadowing `ROWID` prevents these
  deletions. Generated fields are compared and recomputed by Wodenbase.
- By default the client uses one Wodenbase transaction, keeps foreign keys enabled,
  deletes children first, writes parents first and verifies the affected
  identities and multiplicities before commit. It rejects target triggers,
  potentially cascading actions and cycles between affected tables. An
  immediate constraint conflict, ambiguous key or verification failure
  rolls back the transaction. If commit confirmation is lost, rerun `diff`
  before retrying. A preview issues no DML and cannot predict every SQL error.
- Success exits with status 0 and writes a JSON summary to stdout or a new
  `--output` file. `planned` and `applied` count rows by operation.
  `already_equal` counts skipped report entries. `workers` and `batches`
  report the writer count and initial batch count. Timings separate discovery,
  preflight, writes and verification. Errors exit with status 1. A failure
  writing the summary after commit does not undo the changes.

#### Parallel repair and large reports

```sh
"$WR" repair --config copy.toml -p --input changes.json --parallel --threads 8 --dry-run
"$WR" repair --config copy.toml -p --input changes.json --parallel --threads 8
"$WR" diff --config copy.toml -p
```

`--parallel` enables concurrent writers for both saved reports and fresh
comparisons. `--threads` bounds concurrency. Each worker needs one connection
per endpoint. Independent batches of the same table can run concurrently.
The command uses one worker if the plan includes a table without a common
key, a self-reference or a foreign key linking two selected repair tables.

**Parallel workers commit separately.** All workers must finish preflight
before any writes, and all must verify their changes before the first commit.
A failure before commit rolls back all workers. An interrupted commit can
leave some transactions committed. Keep other writers and readers that need
an atomic view offline, run a fresh `diff` and repair any remaining differences.
Omit `--parallel` to keep a single atomic commit. MySQL snapshots on different
connections are independent, so both endpoints must stay quiescent.

The client streams events and groups keyed changes into batches of up to
512 entries or about 2 MiB. Wide live rows can split a batch further.
Target reads, updates and deletes share network packets while retaining
per-statement row counts and warning checks. There is no fixed total row
or report size limit. Large plans and preflight row images spill to private
temporary files in the system temporary directory, removed when closed.
These may contain sensitive data. Choose a secure temporary volume with free
space for the report and the affected rows. Memory use includes per-identity
fingerprints, batch offsets, active workers and individual large values.
Server packet, lock, transaction and storage limits still apply. Each batch
on a keyless table requires full scans to compare multiplicities.

### Transfer through files

Use an empty or new output directory for each database.

```sh
"$WR" dump -h 127.0.0.1 -P 3306 -u migrator -p -D app --dir ./dump
"$WR" load -h 127.0.0.1 -P 8738 -u migrator -p --dir ./dump
```

To switch engines, change the endpoint. The destination stores the original database name according to its identifier case rules.
For Parquet or SQL add `--format parquet` or `--format sql` to dump.
Load reads the format from the manifest. To recheck an already restored
database without changing it, use the same directory with the target endpoint.

```sh
"$WR" verify -h 127.0.0.1 -P 8738 -u migrator -p --dir ./dump
```

This read-only check compares each exported table's row count and content
digest. It checks database, table and text column collations, writable
column declarations, generated column positions, expressions and computed
values, CHECKs, table comments, the
next AUTO_INCREMENT value, partition and subpartition definitions, index
key parts and options, and named foreign keys including ordered columns,
referenced schemas and update/delete actions. It also checks object definitions,
definers, trigger membership and order on each exported table, SQL modes,
creation settings and native sequence counters. The verifier
normalizes common differences between SHOW CREATE renderings, including
implicit routine characteristics and local qualifiers in simple views.
Review differences in complex SQL manually. This comparison cannot establish
arbitrary SQL semantic equivalence.

For manifests with account data, the verifier needs access to grant metadata.
It compares the selected accounts, grants, memberships, ADMIN OPTION and
default roles. Standalone `verify` does not compare passwords. It reads
the files without executing their SQL, uses the connection settings from
`[load]` and assumes a full restore. Additional rows from an append cause
a mismatch. It also works after a third-party restore of the same frozen
source with equivalent metadata. If a full-table read runs
out of server memory (1037), the client retains finished tables and retries
only the failed reads with half as many workers after a brief pause. A
failure at one worker stops verification. Writes and digest mismatches
never enter this retry loop.

The files must come from this tool.
Only load trusted, immutable directories. A dump contains executable SQL and
potentially sensitive data. File checksums detect corruption. Verify the source separately.

### FLOAT precision and earlier dumps

When exporting or checking a FLOAT column the client reads
`CAST(column AS DOUBLE)`. This preserves the value stored in the original
single-precision field. The destination retains its FLOAT declaration.
Direct text output of FLOAT can round distinct values to the same string.

Earlier development dumps may already have rounded FLOAT values.
Re-export from the original database with the current client. Use
`verify` against the same frozen source before release.

### Transferring related databases together

Freeze all participating databases together. Pair each source with a distinct
empty directory in argument order. Load and verify read database names from
the manifests. No group-level file is required.

```sh
"$WR" dump -P 3306 -u migrator -p -D catalog -D sales --dir ./catalog --dir ./sales
"$WR" load -P 8738 -u migrator -p --dir ./catalog --dir ./sales
"$WR" verify -P 8738 -u migrator -p --dir ./sales --dir ./catalog
```

The same configuration can use arrays. Scalar settings remain valid.

```toml
dir = ["./catalog", "./sales"]
threads = 8

[dump]
database = ["catalog", "sales"]
port = 3306
user = "migrator"

[load]
port = 8738
user = "migrator"
```

Each directory has its own manifest. The group can combine different data
formats from the same frozen source. All manifests must be version 3.
The loader checks every manifest, dependency, existing account and object
conflict before changing the destination. It merges shared grants and
restores identities once. Conflicting definitions and default role sets
stop the restore. Verify the whole group when a role spans databases.

A single worker pool interleaves export jobs across the databases. MySQL
file workers take ready parts from any independent database, releasing
child tables only when their own active parents commit. Wodenbase divides
the connection budget among independent schemas, retaining at least three
file worker slots per concurrent schema. Retained tables with cross-schema
references are loaded in parent order. With fresh tables, or
when replacing tables, the loader can defer cyclic keys until all referenced
data and indexes exist. The same foreign key setting applies when the
coordinator adds these constraints. Stored programs and views are then
restored across schemas.
Neither directory publication nor a grouped restore is atomic across schemas.
After a failure inspect each directory and the state of all selected schemas.

### Configuration

Edit [replication.example.toml](replication.example.toml) to use your endpoints.

```sh
"$WR" dump --config replication.example.toml -p
"$WR" load --config replication.example.toml -p
```

For file transfers, the current command reads its own section. Command-line values override
section values, then shared `dir` and `threads`, then defaults. TOML keys
use flag names without the leading dashes. Unknown fields are rejected.
Run `--help` to list the options.

| Option | Default | Behavior |
| --- | --- | --- |
| `-h`, `-P`, `-u` | `127.0.0.1`, `3306`, `root` | TCP connection. Set the Wodenbase port explicitly. |
| `-p` | off | Prompt for password. Otherwise read `WB_REPLICATION_PASSWORD` if set. |
| `--ssl-ca` | unset | Enable CA and hostname validation. Without it the client requires TLS but accepts a self-signed peer without verifying its identity. Set this on untrusted networks. |
| `--no-tls` | off | Explicit plaintext transport for isolated local tests. |
| `--threads` | CPU count capped at 16 | Limit worker connections to 1–256, plus a coordinator connection. |
| `--commit-rows` | 1000000 | Per-table row limit per transaction for `copy`. Zero disables this limit. |
| `--commit-bytes` | 268435456 | Per-table byte limit per transaction for `copy`. Zero disables this limit. |
| `--json-mode` | `text` | Use `typed` to preserve JSON scalar types. Load and verify follow the manifest. |
| `--foreign-key-checks` | `off` | Use `on` to enforce foreign keys in copy and load target sessions. |
| `--chunk-rows` | 250000 | Upper bound on rows per data file. |
| `--format` | `csv` | Dump data as `csv`, `parquet` or `sql`. DDL is always SQL. |
| `--users` | `related` | Select identities and grants for dump or copy. |
| `--include-password-hashes[=BOOL]` | `true` | Transfer supported password hashes for selected users. |
| `--skip-password-hashes` | off | Same as `--include-password-hashes=false`. |
| `--on-existing` | `error` | Choose a target conflict policy at load time. |
| `--no-local-infile` | off | Force batched INSERT for CSV. |
| `--create-missing-srs` | off | Allow creation of missing server-wide spatial reference systems on MySQL during load. |
| `--restore-database-collations` | off | Allow temporary ALTER DATABASE for historical object defaults on an offline target. |

## Dump directory and formats

- `schema/database.sql`, `schema/tables/*.sql` and per-kind files hold one
  complete SHOW CREATE statement each. Routine bodies may contain semicolons.
- Wodenbase `schema/SEQUENCE/*.sql` files also contain the explicit SETVAL
  statement. The loader creates sequences before tables, then attaches
  ownership and restores the allocated cache boundary after loading rows.
  Quiesce sequence callers as well as table writers. Gaps from unused caches
  are possible. Session-local currval and lastval are not transferred.
- `schema/spatial.sql` records the referenced nonzero spatial reference
  systems as CREATE statements. The file is omitted if none are required.
- `auth/*.sql` stores identities, grants, restrictions, memberships and default
  roles separately. **Identity files contain sensitive password hashes by default.**
  Protect the entire directory, including incomplete exports and backups.
- `data/<hex database>/<table ordinal>/part-<range>-<sequence>.*` contains
  data files. Look up table names and column order in `manifest.json`.
- `manifest.json` is published last. It includes column metadata,
  foreign-key dependencies, index key parts, row counts, content digests and
  BLAKE3 checksums. Transfer the entire directory unchanged.

CSV uses UTF-8, commas, optional double quotes and LF records without a header.
Backslash escapes quotes, backslashes, NUL, LF and CR. Unquoted `\N` means
SQL NULL. Empty strings and literal `NULL` are quoted. BLOB, binary and BIT
values travel as hex. Spatial fields contain the decimal SRID, a colon and
the hex WKB from ST_AsWKB. Restoration uses ST_GeomFromWKB with that SRID.
Wodenbase vector fields contain hex native bytes from VECTOR_TO_BINARY,
including FLOAT16, BFLOAT16, INT8 and packed BINARY values. The table
declaration carries the dimension and storage type. For CSV tables containing
spatial, vector or typed JSON values the client uses INSERT with constructors.
Parquet stores nullable BYTE_ARRAY columns with Snappy
compression, using the same lossless text or hex representation and the SQL
types in the manifest. Readers should use the manifest to reconstruct SQL types.
SQL data files contain complete INSERT statements. Quoted table and column
names can span physical lines. Load and verify check the generated headers,
statement boundaries and JSON helper order while checksumming each SQL part.
These checks do not execute the SQL or validate arbitrary SQL syntax.

Each database worker owns a connection. The first primary key column in
index order can split reads into disjoint integer ranges, including for a
composite key. All rows sharing a leading value stay in one range. Table
statistics size the composite ranges. MIN and MAX define coverage. A skewed
prefix can limit parallelism. Tables without a suitable leading key or with
only one range use one reader and can still produce multiple files. Workers
rotate across a bounded group of tables before returning to the next range.

For short plain fields, CSV export scans the whole text-protocol packet once
and rewrites the one-byte lengths as separators. On x86-64 the client detects
AVX2 at runtime and uses two nibble lookup tables for inputs of at least 32
bytes. For rows with at least six columns on CPUs with AVX2 and POPCNT,
the scanner counts special bytes and excludes matching length prefixes.
AArch64 builds with NEON use a two-register lookup table and byte
comparisons. Other inputs use memchr or a short scalar scan.
The field encoder handles ambiguous packets, escaping, JSON, empty fields,
NULLs and multi-byte lengths. Both paths generate the same file format.

Each worker accumulates complete CSV rows in a reusable buffer and writes
and hashes a block at about 1 MiB. A part becomes visible only after the
write succeeds. A single row can be larger than the buffer threshold. Large
values must fit the client and server packet limits. The target computes
generated columns.

### Character bytes and Unicode text

For CHAR, VARCHAR and TEXT-family columns, the v3 manifest records the
declared character set. UTF-8 text travels directly. Other character sets
travel as hexadecimal octets from HEX(column), with their UTF-8 rendering
also included in the row digest. The check covers writable and generated
columns. This catches different encodings of one character as well as
different interpretations of identical bytes. Binary columns keep their
existing hex representation. ENUM and SET use their numeric identities.

A Unicode-backed Wodenbase source can have different characters with the
same native encoding. When decoding the native bytes would change the
stored character, a CSV or Parquet cell contains `!native_hex:utf8_hex`.
The client checks the two representations and uses the Unicode spelling
when writing this value. SQL files contain the corresponding literal.
A CSV part marked `text_aliases` uses batched INSERT. Other eligible parts
can use LOCAL INFILE with UNHEX assignments. The `text_checksum` covers
the column character sets and the marked parts.

Grant CREATE TEMPORARY TABLES for restores involving non-UTF-8 character
columns. Before replacing tables or writing incoming rows, the loader
stages those tables one part at a time, even in a new destination.
A byte or character mismatch stops the load. Newly created empty databases
may remain. For example, MySQL cp932 values 0xEEEF and 0xFA40 can display
as the same character. Wodenbase stores Unicode internally and may be
unable to retain the original choice of bytes. The tool refuses a lossy
transfer. It never changes the declared type to a binary column on its own.

Re-export development dumps missing character metadata. Text already
transcoded by an older client cannot recover lost byte distinctions.
Support for an encoding does not establish equal collation behavior.
Review ordering and uniqueness before cutover.

### JSON scalar types

`copy`, `dump`, `diff` and `repair` default to `--json-mode text`. The
client transfers the UTF-8 JSON document returned by the server directly.
It skips path discovery and type queries during transfer and comparison.
Eligible tables can use LOCAL INFILE. Full readback still compares the JSON
text, so a change in the displayed value or formatting can fail verification.
SQL NULL and JSON null remain distinct.

Text mode can turn a JSON DATE into a string or a JSON DECIMAL into a
DOUBLE, which can lose precision. Identical text can conceal a type change.
Use `--json-mode typed` when these distinctions matter. This option has
no effect on ordinary SQL DECIMAL columns.

Use the same mode for subsequent comparisons and repairs.

```sh
"$WR" copy --config copy.toml -p --json-mode typed
"$WR" diff --config copy.toml -p --json-mode typed
```

The command-line option overrides `json-mode` in TOML.
The dump records `json_mode` in the v3 manifest. `load` and `verify`
follow it automatically and reject a conflicting explicit mode. Older v3
manifests without this field use typed mode and need no conversion.
Older clients require JSON path metadata and reject text-mode dumps
containing JSON columns. For rollback, keep the original dump or export
again from the source with `--json-mode typed`.

#### Typed JSON

JSON text can hide type differences. A JSON DATE and a string can both
display as `"2020-02-29"`. The exporter reads the JSON columns once to
collect candidate numeric, temporal and binary paths. Each row read then
projects the document and its scalar types together. This also covers
generated JSON columns, duplicate rows and tables without primary keys.
The digest includes the scalar types, decimal scale and binary type tags.
JSON null remains distinct from SQL NULL.

The typed v3 table record contains `json_paths` and `json_checksum` for JSON
columns. Re-export JSON tables from the source if the dump predates this
metadata. CSV and Parquet store ordinary JSON as UTF-8 text. A typed cell
starts with `!`, a JSON list of path and type pairs, one LF and the JSON
text. CSV escapes the LF and quotes using its normal field rules. SQL
files use JSON_REPLACE with typed arguments. TIMESTAMP, BIT and some
binary values also require session-local temporary tables. Keep all
statements for one SQL file on the same connection.

Grant CREATE TEMPORARY TABLES when loading these types or replacing tables
with JSON. Before changing existing data, the loader stages each incoming
JSON part in a temporary table and compares the readback digest. Use a
Wodenbase build that preserves TINYBLOB, MEDIUMBLOB and LONGBLOB tags in
JSON constructors. Previously lost source types cannot be reconstructed
from display text alone.

Columns with a small set of paths use a fixed list. When another path
would exceed 128 entries in that column or 64 KiB of fixed paths across
the table, the exporter switches the affected column to `per_row`. These
are planning thresholds. The switch releases that column's fixed paths.
The v3 manifest records the selected mode in `json_paths` and includes it
in the checksum. Re-export older development dumps rejected by this build.

In `per_row` mode a correlated recursive query traverses each document
with JSON_TABLE. JSON object keys are quoted and array indices come from
FOR ORDINALITY. Types and values travel together, including duplicate
rows without a unique key. The client checks for missing or duplicate
type records, sorts the tags by path, and verifies the same digest as
the fixed mode. Dense cells use a single JSON_REPLACE operation.
For many TIMESTAMP, BIT or binary values the loader groups helper columns
by SQL type and addresses each value by its ordinal and column.

The document nesting limit is 100. Server packet limits, recursive-query
limits, temporary storage and memory still apply. The server must support
correlated recursive CTEs and JSON_TABLE for `per_row`. Extra inspection
and staging add work for JSON tables. Measure the actual migration
workload separately.

### Spatial reference systems

A spatial reference identifier (SRID) can denote different coordinate
systems on different servers. Two points with identical SRIDs and WKB
can therefore have different longitudes and latitudes. Freeze SRS changes
as well as data and schema changes for the transfer.

The exporter collects SRIDs while streaming spatial columns, including
generated results. It records column restrictions even for empty tables.
It also scans table expressions and stored object SQL for literal SRIDs in
geometry constructors, ST_SRID and ST_Transform. Check computed SRIDs,
dynamic SQL and application-supplied identifiers separately. Re-export
spatial databases if an earlier development dump lacks this metadata.

Load and verify compare names, definitions, organizations, organization
identifiers and descriptions against
`information_schema.ST_SPATIAL_REFERENCE_SYSTEMS`. A different definition
stops the entire group before existing tables are changed. This includes
`--on-existing drop`. Skipped tables do not require their row-level
systems during loading. Standalone verification checks all dependencies.

If MySQL lacks a required SRS, review the SQL and provision it separately
or allow the loader to create missing definitions with an account that
has SRS administration privileges. For example, after reviewing the dump,
run the following command on a quiescent target.

```sh
"$WR" load --dir ./dump -P 3306 --create-missing-srs -p
```

The equivalent TOML setting is `create-missing-srs = true` in `[load]`.
The option never replaces an existing definition. SRS objects are shared
by all schemas and created outside data transactions. If a later step
fails, any newly created definitions can remain. The loader reads the
created definitions back before replacing tables. SRID 0 is reserved.
Wodenbase uses its built-in catalog and rejects missing systems even
when the option is enabled. Review the target's
[spatial operation limits](../../docs/function/spatial/README.md) before
cutover. For example, Wodenbase rejects geographic MBRContains with error
3618 even when the point data and index definition have transferred.

For a spatial index on a column without a fixed SRID, MySQL can issue
warning 3674. The loader prints this optimizer notice and preserves the
index and the original column definition. MySQL will not use this index
for spatial lookups until the column has an explicit SRID restriction.
Check for mixed SRIDs and review the query plan before changing the
schema. Conversion and truncation warnings still stop the load.

### Calendar dates and timestamps

Dump, load and verify use UTC. A TIMESTAMP is transferred as an instant,
including its fractional seconds. Two instants can have the same local
display during a daylight-saving transition. Compare them in UTC or
compare Unix timestamps. DATETIME retains the original clock fields.

For tables with DATE or DATETIME columns the loader temporarily adds
`ALLOW_INVALID_DATES` to its strict session mode during table creation,
data loading and related ALTER statements. This preserves values such as
`2023-02-29` and date defaults accepted by the source. The loader restores
its normal mode before reusing the connection. Conversion warnings still
fail the load. No change to the global SQL mode is needed. For a DATETIME
such as `0000-00-00 00:00:00.000001`, use a Wodenbase build that supports
a zero calendar date with a nonzero clock.

MySQL 8.0 can reject a Wodenbase TIMESTAMP later than
`2038-01-19 03:14:07.999999` UTC. Before loading into MySQL, the client
tests incoming TIMESTAMP tables on the actual target. When replacing or
appending to existing tables or dropping existing objects, the check
covers DATE, DATETIME and TIMESTAMP tables across the restore group.
Skipped tables are excluded. The loader tests defaults even on empty
tables. It needs permission to create temporary tables and additional
time and space to insert and read back one part at a time. If the check
fails, existing objects are preserved, but newly created empty schemas
can remain. Resolve the incompatible values or change the schema at the
source and re-export. A successful preflight does not make the complete
restore atomic.

### Generated columns

The `columns` array lists writable fields in file order. Each `generated`
entry identifies a calculated column and its one-based position in the
original table. Virtual and stored results are read after the writable
fields and included in the same per-row digest. This detects a different
calculation even if the input columns, row count and SHOW CREATE match.
Ordinary data records include only the writable fields.

For a table made up entirely of generated columns, CSV stores one
`DEFAULT` marker per row. Parquet stores the same bytes in a single
`__wr_default` field. SQL uses empty value tuples. Restoration uses
batched INSERTs without explicit column values. The target evaluates all
expressions, including for duplicate rows.

When a load will replace or append to existing tables or drop existing
objects, it first tests each incoming generated table in the group.
A session-local temporary table evaluates one part at a time using the
destination SQL settings. Allow temporary table creation for this check
and budget extra reads and temporary storage for one part. If a row digest
differs, loading stops before replacing existing objects. Newly created
empty databases may remain. A fresh restore validates the computed values
during readback and may already have committed rows at that point.

Values stored under different historical SQL modes can be impossible to
reproduce from the writable fields alone. Review the original values and
expressions before switching databases. Re-export generated tables from
the frozen source if a previous development build omitted the `generated`
metadata.

## Stored object settings and manifest versions

This development client reads and writes a single format, `manifest.json`
version **3**. Use the same build for export, load and verification.
Earlier experimental manifests are rejected before target changes.
Create a fresh dump from the original database. Changing a version number
cannot restore missing values or metadata.

Every view, routine, trigger and event has a `creation` record with its
original client character set and connection collation. Routines, triggers
and events also include their creation-time database collation. Sequences
do not have session settings. DDL files use UTF-8.

The loader checks the target session settings and lossless encoding of
each statement before replacing objects. By default, the loader stops if a
routine, trigger or event records a different database collation from the
dump's database definition. See [restoring historical defaults](#restoring-historical-defaults).
During creation the client sends
SQL in the original client encoding and sets the connection collation
separately. `verify` compares the saved settings with SHOW CREATE. Test
the actual results of calls, trigger actions and view queries as well.
Earlier Wodenbase builds can report the right metadata while evaluating
expressions under the caller's collation.

### ENUM ordinals and SET masks

All three data formats store ENUM ordinals and unsigned 64-bit SET masks.
SQL NULL stays distinct. CSV and Parquet use decimal text and SQL uses
unquoted integers. A display string can represent multiple values. For
example, both mask 2 and mask 3 of `SET('','x')` display as `x`. Export and
verification read the numeric identity with `CAST(column AS UNSIGNED)`.
Keep the original member lists, order and collations in the DDL.

Tables containing these types use batched INSERT even for CSV. A row
containing the ENUM error value (ordinal zero) gets its own INSERT IGNORE.
The loader requires one inserted row and exactly one matching 1265 warning
per zero ordinal. It rejects duplicate keys, unrelated warnings and missing
diagnostics.

When a SET declares an empty member, the Wodenbase loader checks masks
0 through 3 in a temporary table before replacing existing objects. For
a primary or unique index containing an ENUM or SET with an empty member,
it also checks whether distinct numeric values with identical display text
can coexist under a unique key. Allow temporary tables for these checks.
A failed check stops the restore even if the current rows happen to avoid
a collision. The loader preserves the original index definition. Keep the
source data if the destination fails the check. An earlier server that
already lost a mask cannot reconstruct it from the displayed text.

### Cross-database view dependencies

The v3 manifest records ordered output names, security mode, CHECK OPTION,
IS_UPDATABLE and the tables, views and stored functions each view depends
on. It follows nested views and augments the server's routine usage list with
schema-qualified function calls in SHOW CREATE. The client stores a digest
of each dependency's definition or column layout, including text collations.
It stores no executable definition or data for a dependency outside the selected
databases. The view metadata checksum helps detect accidental edits.

For references to `information_schema`, the client checks that the system
view exists on both servers and compares its ordered column names and
types. It does not copy catalog rows or compare server-inferred nullability.
Queries against those views reflect the destination's own catalog.

For a grouped load, include each referenced database in the same command or
restore it first. Before replacing existing objects the client compares
dependencies with the other dumps in the group and with objects already
present outside the group. With `skip`, it checks retained tables against
the view requirements. It also checks retained stored object definitions
before appending or truncating. A missing object, insufficient metadata
visibility or a different definition can block the operation. A definition
check can reject changes to an unused column in a referenced table.

Give the exporter and verifier access to SHOW CREATE and metadata for the
referenced objects. Verification compares metadata without executing user
functions or scanning data in other databases. It cannot establish equality
of external rows, all computed column types, or arbitrary routine behavior.
Include related databases in verification and test representative reads and
writes before cutover. Re-export earlier development dumps that contain
views but lack view dependency metadata.

### Stored program dependencies

The client reads routine, trigger and event bodies from `SHOW CREATE`
and records static dependencies in the manifest's
`programs` array. It follows calls to procedures and stored functions,
relations in supported SELECT, INSERT, REPLACE, UPDATE, DELETE and TRUNCATE
statements, trigger owners and nested view dependencies. Repeated calls
and recursive procedures share the same dependency traversal. A checksum
covers these records. Export and verification require access to the
program definitions and referenced metadata.

Include related databases in the same load, or restore external dependencies
first. The loader checks selected objects against their dumps and external
dependencies against the destination. A missing dependency or changed
signature stops the load before existing tables are replaced. Verification
also checks these links when only the calling database is selected.
This check does not copy or validate rows outside the chosen databases.

#### Prepared statements

The client inspects the SQL text in a literal `PREPARE ... FROM` and in
user variables built by consecutive `SET` statements from known strings.
Supported inputs include adjacent literals, parentheses, nested `CONCAT`
and references to user variables in the same sequence of assignments.
The scanner respects the recorded SQL mode, including `ANSI_QUOTES` and
`NO_BACKSLASH_ESCAPES`. It can identify references even when values are
supplied later by `EXECUTE ... USING`.

For programs with `runtime_sql`, the v3 manifest includes a `prepared`
record. The `fixed` count describes PREPARE statements with known text.
The `unresolved` count describes those whose text could not be established.
These counts include reachable programs once each. They count statements,
not executions or the number of validated objects. A fixed text still
requires review for unsupported syntax. The record contains no bound
parameter values. Re-export development dumps missing the record.

Input-dependent expressions, intervening calls, control flow and executable
comments can prevent discovery. The scanner limits expression nesting to 32
levels and cumulative string expansion to 4 MiB per stored body. Unknown
texts remain warnings. Temporary tables and certain system references can
also set `runtime_sql`. Review the warnings, include all required databases
and exercise representative calls on a disposable destination. Discovery
never executes user SQL. Restored events stay disabled.

### Restoring historical defaults

`ALTER DATABASE` affects future declarations. For example, the character
parameters of a function created under `utf8mb4_0900_ai_ci` can remain
case-insensitive after the database changes to `utf8mb4_bin`. Restoring it
using the current default alone can change its results. Re-export from the original database if
a previous development build omitted the recorded settings.

Review the recorded settings in a trusted dump. Stop all target users,
jobs, DDL and concurrent loaders for these databases. Confirm that any
existing destination has the dump's final database collation. Grant ALTER
on each affected database and enable the option for this offline restore.

```sh
"$WR" load -h 127.0.0.1 -P 8738 -u migrator -p --dir ./dump --restore-database-collations
"$WR" verify -h 127.0.0.1 -P 8738 -u migrator -p --dir ./dump
```

The equivalent TOML setting is `restore-database-collations = true` under
`[load]`. Verification is always read-only. The loader checks ALTER permission
by reapplying the current default before dropping objects. It switches the
database default for each historical object it needs to create, then resets
and verifies the original default before continuing. Retained objects do
not trigger a switch. The option never changes a conflicting destination
default to make it match a dump.

These changes are persistent DDL. The loader prints recovery SQL before
each switch. On object creation failure it attempts to restore the database
default. If the reset fails, it checks the default on a fresh connection,
tries recovery if still needed and stops the load. A crash or outage can
leave the historical default in effect. Keep users offline, inspect
`SHOW CREATE DATABASE`, and apply the logged recovery SQL if the database
still has that historical default. Check the partially loaded objects
and rerun verification before cutover. Resetting the default does not
undo previously committed DDL or data.

## Restore semantics

### Foreign key checks

`copy` and `load` set `foreign_key_checks` on each target session, including
parallel workers and the connection that adds deferred constraints.

- `--foreign-key-checks off` (default) copies rows even when the referenced
  parent row is missing. The client still restores foreign key definitions
  and verifies table definitions and row contents. A successful comparison
  can include orphan rows present on both sides.
- `--foreign-key-checks on` enforces foreign keys during writes and validates
  rows when adding deferred constraints. A missing parent can stop the
  operation with error 1452 after other tables have committed.

The option also accepts `foreign-key-checks = "on"` in TOML at the top level
or in `[load]` (alias `[target]`). Command-line settings take precedence.
The dedicated connections close at the end of the operation. Source and
global settings stay unchanged. Enabling checks in another session does
not retroactively validate imported rows. `repair` keeps checks enabled.

### Table and dependency checks

The client checks artifacts and existing objects before destructive operations.
The target database must have the source default collation if it already exists.
It creates missing databases and normally restores tables in parent-first
order. For a new Wodenbase database with concurrent CSV LOCAL loads, the
client can extract supported foreign key definitions, load the independent
tables, then add the constraints with the selected session setting. If extraction fails,
it retains parent-first ordering. A failed ALTER can leave tables populated
without all constraints. Cycles and self references in canonical SHOW CREATE
output use the same deferred creation on both engines for new tables and
the drop policy. A cycle that cannot be separated safely fails before writes.
Skipped tables count as already available to their children.

Cross-database foreign keys retain their schema qualifiers in the table SQL.
Include the parent in the same command or restore it first. A dump
never copies tables from another database implicitly. The loader checks for
the external parent, compatible key types and a matching leading index before
replacing the child. On MySQL it also compares the effective collations of
text key columns, including inherited defaults. A parent retained by
`skip` is checked against the live catalog. With checks enabled, the target engine validates
actual data and remaining engine-specific rules. Keep the external
parents unchanged through verification. Incoming references from unrelated
tables block destructive replacement. To bootstrap a cycle, pass every
participating directory together. Append cannot break a cycle when keeping
both existing constraints. Use new tables for that case.

MySQL 8.0 has no native equivalent for Wodenbase VECTOR or SEQUENCE.
The loader rejects those targets before writes. Wodenbase default FULLTEXT
index options translate to MySQL engine defaults. Compare tokenization and
search results for the application. Custom index options require review.
The client logs recognized deprecation and descending index notices.
It also reports the Wodenbase notice that `ROW_FORMAT=DYNAMIC` is retained
as metadata because the database uses its own physical row layout.
Unexpected data or conversion warnings fail the load.
Review engine-specific DDL and cross-schema views before importing. A server can
hide metadata from a restricted account, so give the exporter visibility into
all selected objects, including routines, events, views and triggers.

| Policy | Existing tables |
| --- | --- |
| `error` | Abort before modifying the destination on matching tables or stored objects. An empty database is allowed. |
| `drop` | Drop and recreate matching objects. Unrelated objects are retained. |
| `truncate` | Check writable columns and indexes, then clear matching tables. Referenced tables and existing triggers block this operation. |
| `append` | Compare writable columns and indexes, then insert additional rows. Duplicate keys and existing triggers cause errors. |
| `skip` | Leave existing tables and their data untouched. |

### Identifier case and collisions

The exporter uses the database name resolved by the source session. For
example, a Wodenbase database created as `Sales` is normally listed as
`sales`. Use that spelling when querying a case-sensitive destination.

For a Wodenbase target with `lower_case_table_names=1`, the client maps
ASCII uppercase letters in database, table and view names to lowercase
in the restore plan. It applies the same mapping to foreign keys and
stored object dependencies. The SQL files keep the source spelling.
The loader checks SQL INSERT headers against the source table before
substituting the target table. Column names, index names and data strings
retain their original spelling.

Wodenbase can list procedures, functions and events with their original
capitalization. The exporter preserves that spelling. When restoring to
Wodenbase, preflight and verification apply the same ASCII case folding
to the manifest and the destination catalog. Object type, definer and
definition checks still apply.

The preflight checks the entire group and identified external dependencies
before changing any database. For example, a MySQL schema containing both
`Item` and `item` cannot be restored into one folded namespace, even with
`drop` or `skip`. Rename conflicting source objects and update references
before exporting again. MySQL with `lower_case_table_names=0` can keep both.
MySQL with `lower_case_table_names=2` preserves catalog spelling but resolves
case variants to the same object. If a selected database, table or view
differs from an existing name only by case, load stops before any changes
under every conflict policy. Align the spellings before retrying.
The current v3 manifest records whether the source folds names and, when
needed, a second view dependency signature for folded identifiers. Re-export
development dumps missing these details if case-dependent verification fails.

For `--users related`, account selection follows the source name rules
even when a stored table, column or routine grant uses different casing.
Object scopes follow the target catalog. The original spelling of
grantees and the distinction between literal names and database
patterns are preserved.

Review dynamic SQL, application queries and grants when changing server
case rules. The client cannot rewrite SQL assembled at runtime. Test
non-ASCII naming rules on the actual destination. The cross-engine test
suite uses a Linux MySQL 8.0 instance with case-sensitive table names and
Wodenbase with ASCII folding.

### Trigger ownership and execution order

The loader and verifier group triggers by table, timing and operation. They
check every selected table, including tables that had no triggers at export.
An extra action can change future writes even if the restored rows still match.
Triggers on tables outside the dump are left alone. A name that resolves to
a trigger on an unrelated table blocks replacement. The loader also checks
for names that would collide on the destination, including accent differences
when restoring to MySQL 8.0. Grant the migration account visibility into all
triggers on both servers.

With `skip`, retained triggers must have matching definitions and preserve
their relative order in each group. The client creates missing actions before
the next retained action using `PRECEDES`, or appends them at the end of the
group. Conflicting order and unexpected actions block the entire group of
databases before data loading. A standalone `verify` requires the complete
ordered set. Exercise writes on a disposable target before cutover.

### Counters and retries

A truncate resets AUTO_INCREMENT. The client reapplies the exported counter
before inserting the rows, including for empty tables and gaps above the
largest key. Append retains the destination counter and allows it to advance
as rows are added. Standalone verification checks the original counter.

The last three policies retain existing same-name stored objects. They do not
replace users. Take a backup before using `drop` or `truncate`. Neither DDL nor
a complete migration is atomic. On failure inspect committed parts and affected
DDL before retrying. A failed commit can have an unknown outcome. There is no
automatic replay of committed or uncertain writes.

Eligible CSV tables use LOCAL INFILE when enabled. The handler only sends the planned file
for the exact request token once. For eligible new Wodenbase tables without
binary columns, a worker streams all parts in manifest order into one
autocommit statement using the server's parallel parser. It converts quoted
fields to backslash escapes in memory. The CSV files and checksums stay
unchanged. Up to four parser lanes per quoted stream process blocks split
on record boundaries. Oversized rows use a streaming decoder. Parser threads
use no extra database connections. A warning or count mismatch on that path is
reported after the statement and may require rebuilding the table. Other
loads use one transaction per file. If LOCAL is off, CSV uses batched INSERT.
Parquet is decoded in bounded row groups. SQL is executed by complete statement.

The scheduler starts large tables first and interleaves file transactions
across ready tables. MySQL file workers release a child after the last part
of each of its own parents commits. Unrelated tables can continue loading.
When a part fails, waiting workers wake and stop scheduling new work.
Ten equal independent Wodenbase tables with
eight worker connections can run in two waves of five. The other three slots
can read back newly committed tables while the next wave loads. This overlap
during writes is limited to independent fresh tables loaded with one statement.
During balanced MySQL index builds, spare connections can verify tables whose
indexes have already completed. The client joins reads before dependent DDL
and checks all loaded table definitions after index construction.
Failed memory-limited early Wodenbase scans
return to the regular verification queue. The timing for the write phase
includes any overlapping scans. The final readback time covers the remainder.

On eligible Wodenbase tables with an integer primary key, the client requests
at least three server-side workers per LOAD when the client concurrency budget
is at least three. This allows an ordered index feed inside Wodenbase. The
server decides actual parallelism. The client connection limit is unchanged.
Secondary keys on eligible large tables are added together after loading.
For MySQL servers exposing innodb_ddl_buffer_size the client raises small
session defaults during deferred index construction. It requests at most
64 MiB per builder and 256 MiB across sessions, leaving larger defaults
untouched. No global setting changes. On MySQL, integer-leading primary
keys allow parallel verification of million-row tables. The first and last
ranges have open ends so unexpected target rows count towards the digest.
The client checks index key parts and reads back writable and generated columns, comparing
counts and order-independent sums of XXH3-128 row digests. Append includes
the initial target contents. Stored routines and views precede triggers and
events. Triggers follow ACTION_ORDER. Events are left disabled. Inspect the
recorded time zone, state and DEFINER and explicitly re-enable the required
events after cutover. Check application queries and grants before switching
traffic as described in the [migration guide](../../docs/mysql-migration.md).

### Users and privileges

Both `copy` and `dump` default to `--users related`. Choose the scope with
`--users` or `users` in `[dump]` (alias `[source]`). Freeze account changes
along with data and DDL. The source needs read access to grant metadata
including `mysql.user`. The target needs account and grant administration
privileges and read access to verify new accounts.

| Scope | Result |
| --- | --- |
| `related` (default) | Select matching database grants, direct table, column and routine grants, role relationships and default roles. Exclude global privileges, restrictions on those global privileges and grants on other schemas. |
| `all` | Include non-system accounts and their grants, excluding the local bootstrap administrator `root@localhost`. |
| `user@host,user2@host` | Include the named accounts with their full grants and role dependencies. Other referenced schemas may need to exist on the destination. |
| `none` | Skip grant export. Objects still retain their DEFINER. |

Selected users keep their authentication plugin and password hash by default.
The supported plugins are `caching_sha2_password`, `mysql_native_password`
and `sha256_password`. The client never requests the users' plaintext passwords.
Use `--skip-password-hashes` or set `include-password-hashes = false` in
`[dump]` to create locked identities without login settings. This choice is
made at export time. Older dumps with locked identities keep that behavior.

- The loader creates new users locked, reads back the credentials and login
  restrictions, and unlocks eligible users after data, object and grant checks.
  Existing users keep their target credentials and login policies. A failed
  restore can leave accounts behind. Inspect them before retrying.
- Explicit locks, expired passwords and TLS requirements are preserved.
  Password age starts over on the target for unexpired credentials. Review
  server defaults, password rotation, failed-login policies and resource limits
  separately. Temporary lockouts and password history are not transferred.
- Roles, accounts with empty authentication strings and missing definers
  stay locked. This also applies to definers created with `--users none`.
  MySQL accounts used as roles are restored as roles. Check whether definers
  need additional privileges before enabling workloads.
- Unsupported authentication plugins and MySQL dual-password or multi-factor
  metadata stop credential export. Use `--skip-password-hashes` to provision
  those logins separately. Unsupported proxy grants and incompatible
  privilege semantics can also block a restore.

Treat the export as credential material. Restrict access to the dump and
use verified TLS (`--ssl-ca` and, for copy, `--target-ssl-ca`). Use the
current loader to enforce staged activation. Test application logins and
denied operations before cutover.

### Database grant patterns

When database wildcards are enabled, an underscore in a database-level
grant can match another character. For example, a grant on `sales_eu`
can cover `salesXeu`. For a dump of `sales_eu`, `related` exports only
the selected schema's permissions and escapes the name for the destination's
`partial_revokes` mode. Table, column and routine names use literal matching.
To migrate several schemas, dump them together and supply all corresponding
directories to load and verify.

The client accounts for byte-based MySQL and character-based Wodenbase
underscore matching. It uses MySQL's more specific matching database grant
and combines matching Wodenbase privileges. An ambiguous MySQL tie or
incompatible Wodenbase delegation options stop the export. With `all` or
a named list, original patterns are retained. The loader rejects conflicting
overlaps between engines and scope differences it can detect on visible or
planned databases. Review future database names, case sensitivity and server
settings before using unrestricted grants. The client does not change
global server settings.

The loader checks existing accounts before replacing data. For a related
user it compares direct privileges in the selected schemas, role memberships,
ADMIN OPTION and default roles, including an empty default set. A wider
matching pattern can cause a mismatch even if it currently grants the same
rights on the selected schema. It checks the full grant set for roles and
for accounts in unrestricted exports. It does not silently grant missing
rights to existing accounts. If two directories disagree about default
roles, export both again at the same stopped-writer boundary.

A v3 development dump with account statements must include its grant
policy. Re-export older directories without this metadata. Inspect the
auth SQL before restoring and test access with a dedicated account.

## Verification

```sh
cargo nextest run --locked --release --no-fail-fast
cargo clippy --locked --release --all-targets --no-deps -- -D warnings
```

Use two **disposable** local servers for the Python suites. They create and
remove randomly named databases, users and roles. Set `WR_MYSQL_PASSWORD`
and `WR_WB_PASSWORD` for their local root accounts and `MYSQL` for the mysql
client path. Enable LOCAL INFILE on Wodenbase for the direct copy suite.
It interrupts a SELECT on its own MySQL fixture to check that a failed
stream exits promptly and leaves no rows from the aborted LOAD.
For the temporal suite, both servers must resolve the named
time zone `America/New_York`. Run the spatial suite with clean matching
SRS catalogs on disposable instances. It creates and drops temporary test
definitions in the server-wide MySQL catalog. The benchmark also requires mydumper and myloader on PATH.

```sh
python3 tests/direct_copy.py --mysql 3306 --wb 8738
python3 tests/transfer_guards.py --mysql 3306 --wb 8738
python3 tests/commit_batches.py --mysql 3306 --wb 8738
python3 tests/server_digest.py --mysql 3306 --wb 8738
python3 tests/live_diff.py --mysql 3306 --wb 8738
python3 tests/compare_sql.py --mysql 3306 --wb 8738
python3 tests/compare_sql_faults.py --mysql 3306 --wb 8738
# On disposable MySQL enable slow_query_log, TABLE output, long_query_time=0
# and the events_statements_history_long and statements_digest consumers.
python3 tests/compare_sql_sources.py --mysql 3306 --wb 8738
python3 tests/repair.py --mysql 3306 --wb 8738
python3 tests/parallel_repair.py --mysql 3306 --wb 8738 --large
python3 tests/roundtrip.py --mysql 3306 --wb 8738
python3 tests/coverage.py --mysql 3306 --wb 8738
python3 tests/temporal.py --mysql 3306 --wb 8738
python3 tests/spatial.py --mysql 3306 --wb 8738
python3 tests/charsets.py --mysql 3306 --wb 8738
python3 tests/text_identity.py --mysql 3306 --wb 8738
python3 tests/json_mode.py --mysql 3306 --wb 8738
python3 tests/foreign_key_checks.py --mysql 3306 --wb 8738
python3 tests/json_types.py --mysql 3306 --wb 8738
python3 tests/json_wide.py --mysql 3306 --wb 8738
python3 tests/dependencies.py --mysql 3306 --wb 8738
python3 tests/group_restore.py --mysql 3306 --wb 8738
python3 tests/program_context.py --mysql 3306 --wb 8738
python3 tests/database_context.py --mysql 3306 --wb 8738
python3 tests/domains.py --mysql 3306 --wb 8738
python3 tests/generated.py --mysql 3306 --wb 8738
python3 tests/views.py --mysql 3306 --wb 8738
python3 tests/routine_links.py --mysql 3306 --wb 8738
python3 tests/prepared_links.py --mysql 3306 --wb 8738
python3 tests/trigger_order.py --mysql 3306 --wb 8738
python3 tests/names.py --mysql 3306 --wb 8738
python3 tests/name_grants.py --mysql 3306 --wb 8738
python3 tests/grant_scope.py --mysql 3306 --wb 8738
python3 tests/password_hashes.py --mysql 3306 --wb 8738
python3 tests/benchmark.py --mysql 3306 --wb 8738 --threads 8 --rows 1000000 --repeats 3
```

The coverage suite includes precise FLOAT readback, generated ID allocation,
partition and subpartition drift, joins, UNION, nested views, CHECK OPTION,
compound routines and trigger errors. The suite creates independent fixtures on each engine, exports all
three formats and tests CSV with and without LOCAL. It checks ordered query
results, binary payloads, generated values, object behavior and detection of
metadata drift. Native-only cases include MySQL preflight rejection tests.
Pass case names after the options to run a subset. The dependency suite
also checks destructive-operation preflight, cross-schema referential actions,
same-name definition drift and multi-role authorization drift.

The benchmark compares CSV in one table and ten tables. It alternates tool
order, includes process startup and index construction and measures elapsed
time until each command exits. The migration client also performs its built-in
verification within that time. Both results are independently checked against
the source using ordered rows and index metadata outside the timed region.
Speedup is baseline median time divided by client median time. Dump and load
must each exceed 2.00 for the new 100-million-row target. See [local benchmark results](BENCHMARK.md) for data shape, conditions and timings.

### 100-million-row test

Use [large_benchmark.py](tests/large_benchmark.py) to run one phase at a
time. It uses the fixed schema name `wr_100m`. The optional `prepare` phase
creates a new source database and fails if it exists. It can take a long
time. Each dump pair occupies about 39 GB with the default fixture, in
addition to database storage, logs, temporary files and index builds.
The script leaves both databases and all files in place.

```sh
run_stage() {
    python3 tests/large_benchmark.py --mysql 39441 --wb 39442 \
      --threads 8 --dir "$1" "$2"
}
run_stage round1 prepare
run_stage round1 dump
run_stage round1 mydumper
run_stage round1 load
```

Start a fresh target instance at the same port with identical settings
before measuring the other loader. Use an isolated server data directory
for every run. The load steps refuse an existing database.

```sh
run_stage round1 myloader
run_stage round1 verify
```

The read-only verification checks the myloader result against the frozen
source's `wr/manifest.json`. It also checks all files in the corresponding
`wr` directory. Do not modify or discard the paired dump before this step.
Preserve standard output from each command as JSON lines. For later rounds,
use a new directory, keep the same frozen source, omit `prepare` and
alternate which tool runs first. Keep `myloader` and its `verify` together.

### Isolating source reads

To measure the source path separately, the [source scan probe](examples/source_scan.rs)
uses the fixed ten-table, 100-million-row fixture, eight connections and 250,000-row
ranges. It reads from the disposable frozen MySQL server on loopback with TLS,
checks each table's count and row digest against the client manifest and writes
no CSV files. Use the same port and dump directory as the comparison. Keep
`WR_MYSQL_PASSWORD` in the test environment if required.

```sh
cargo build --locked --release --example source_scan
./target/release/examples/source_scan 39441 round1/wr/manifest.json
```

This is a diagnostic control. It excludes schema extraction, CSV encoding,
file checksumming and output writes. Do not count its time as a dump.

### Changing only the destination

The benchmark accepts `--target` for the local destination port. The older
`--wb` spelling is an alias. The default password variable is
`WR_TARGET_PASSWORD`, with `WR_WB_PASSWORD` as a fallback. Supply the
already measured dump pair in a fresh directory alongside new logs. For
example, on Unix, link the two read-only input directories rather than
copying them. The destination server must be disposable and the selected
schema must not exist.

```sh
mkdir mysql-round1
ln -s "$PWD/round1/wr" mysql-round1/wr
ln -s "$PWD/round1/md" mysql-round1/md
python3 tests/large_benchmark.py load --mysql 39441 --target 39443 --dir mysql-round1
```

After that command finishes, replace the test destination with a new empty
instance using the same configuration and port. Keep the dump pair unchanged.

```sh
python3 tests/large_benchmark.py myloader --mysql 39441 --target 39443 --dir mysql-round1
python3 tests/large_benchmark.py verify --mysql 39441 --target 39443 --dir mysql-round1
```

The `load` command includes full content checks. Retain the two timings for
`myloader` and `verify` separately. For a comparison including verification,
add those times within each trial before taking the median.
