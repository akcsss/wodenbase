# Startup Config File

Start wodenbase without a configuration file for a [local trial](../README.md#quick-start).
For a repeatable deployment, adapt the [sample configuration](../wodenbase.cnf.example)
and select it explicitly.

```bash
wodenbase --config /etc/wodenbase/wodenbase.cnf
```

The standalone server reads one startup file when you specify `--config`.
The [Docker image](docker.md#configuration-and-storage) and service installers
supply a path for you. The server does not scan `/etc/my.cnf`, the user's home
directory or the data directory for startup files. It rejects `!include`,
`!includedir`, `--defaults-file`, group suffixes and `print-defaults`.

The MySQL listener defaults to `0.0.0.0:8738` (all IPv4 interfaces).
Change the address with `--host`, `WB_HOST` or `host` in the file.
Change the port with `--port`, `WB_PORT` or `port` in the file.
Check [precedence](#precedence-and-when-settings-take-effect) when combining
startup options with persisted system variables.

## Startup Log

Startup output begins with the wodenbase product version, MySQL compatibility
version, build date, and Unicode text banner. The complete server version string is
also available with `wodenbase --version` or `wodenbase -V` without starting the server.

Startup reports a recovery summary followed by the MySQL listening
address, total server startup time, TLS mode, binary logging state, and slow SQL
threshold. The final startup line is `wodenbase startup complete; ready for connections`.
The total server startup time includes configuration, authentication
initialization, storage recovery, replication initialization, and TLS setup up to
the point where the MySQL accept loop is about to start.

While opening persistent storage, both `summary` and `debug` log
`wodenbase startup progress` every 10 seconds. Short opens produce no
periodic lines. `elapsed_s` measures time since storage startup began and
`phase_s` measures time in the current phase. The timer continues during
long I/O waits, so counters may repeat.

| Phase | How to read the counters |
| --- | --- |
| `wal_scan` | WAL segments scanned |
| `wal_analysis`, `undo_analysis` | WAL records examined |
| `redo_data`, `redo_indexes` | Records processed from each replay plan, including records skipped after prechecks |
| `undo` | Records visited and current log sequence number (LSN). Undo chains can skip records, so there is no percentage. |
| `heap_validation` | Files completed and pages checked across all workers |
| `index_validation` | B-tree files checked |
| `index_rebuild` | Tables repaired out of the tables requiring repair, and current table ID |

Percentages apply only to the named phase. Readiness still requires the
final startup line. An empty heap can have uninitialized local B-tree
files. Startup summarizes their initialization once after successful repair.
Missing indexes on populated tables and damaged files retain individual
diagnostics.

Set `startup_log_detail=debug` in `[wodenbase]`, or
`WB_STARTUP_LOG_DETAIL=debug`, to include WAL scan, REDO/UNDO phase, zone summary,
engine initialization, and binary log initialization diagnostics. The default is
`summary`; other values are rejected. Detailed lines carry a `[debug]` prefix.
The `engine_init` timing covers database initialization and is distinct from
the total server startup time. This option does not control runtime query logs.

On Windows, when a MySQL or HTTPS listener uses TLS, a worker initializes
the TLS provider's secure random source before the server reports readiness.
This one-time work can overlap storage recovery and replication startup. A failure
stops startup. Debug logging reports the worker time as `tls_random_init`.
Each connection still performs its own negotiated handshake.

On Unix, the single-use binlog recovery handoff checks file contents with
streaming SHA-256 fingerprints as well as file metadata. Same-size writes
within one filesystem timestamp tick cannot reuse stale validation. These
checks use a fixed buffer and read retained binlog and WAL history during
startup; their I/O grows with retained history. They do not change persistent
formats or bypass the normal recovery checks when a file changes.

Normal disk protection messages (reserve allocation/release and write resumption)
are omitted. Low disk space that pauses ordinary writes and reserve allocation
failures still produce diagnostics. Startup warnings and errors remain visible
in both modes.

## Format

The file must be UTF-8 and use MySQL-style INI syntax. The server reads the
`[mysqld]` and `[wodenbase]` groups and ignores other groups such as `[client]`. The
`[wodenbase]` result always overrides `[mysqld]`, regardless of the order in which the
two groups appear in the file; within a group, the last assignment of an option
wins.

```ini
[mysqld]
port = 8738
max_allowed_packet = 128M

[wodenbase]
data_dir = /var/lib/wodenbase
durability = strict
memory_target = 4G
memory_limit = 6G
buffer_pool_small_scan_pct = 20
general_log = OFF
```

In this example, `memory_target` sets a 4 GiB working-set target.
[`memory_limit`](configuration-resources.md#sql-memory-limit) caps ordinary
controlled memory across all sessions at 6 GiB. Less may be available when
other processes are using memory.

- Group names and option names are case-insensitive, and `-` and `_` in option
  names are equivalent.
- Blank lines, `#`/`;` comments, `key=value`, bare boolean options, and single or
  double quotes are supported.
- Boolean values accept `ON/OFF`, `TRUE/FALSE`, `YES/NO`, and `1/0`.
- Byte sizes accept the `K`, `M`, `G`, and `T` binary suffixes; plain numbers with
  explicit units such as `_ms`, `_us`, and `_mb` are still interpreted according
  to the unit in their name.
- Relative paths are resolved against the working directory where wodenbase is
  started, not the directory containing the config file.

An unknown option, or an option that cannot be set at startup, in `[wodenbase]` blocks
startup so that misspelled options are not silently ignored. An unsupported MySQL
option in `[mysqld]` only produces a warning with the file line number, which
eases incremental migration of existing configurations. Test, benchmark,
crash-injection, and debug environment switches cannot be written into the config
file.

## Logical imports

`ENGINE=MyISAM` declarations in logical SQL imports are converted to native
transactional storage by default with SQL warning 1235; no startup switch is
required. Metadata and binlog DDL report `InnoDB`. See [engine conversion and
semantic differences](statement/ddl/create-table.md#engine-conversion-for-logical-imports).

## Logical replication credentials and write protection

Configuring a MySQL replication channel enables `wb_replica_read_only` by
default, even before `START REPLICA`. This protects replica data from local
writes, including writes by root. If the channel is being staged on a writable
server, explicitly run `SET GLOBAL wb_replica_read_only = OFF`. Stopping
replication alone does not promise to clear this setting.

Channel metadata contains the source password. On Unix, wodenbase creates private
replication directories (0700) and channel files (0600), rejects symbolic-link
channel files, and refuses to load files readable by other users. Protect
backups and copies of these files with the same permissions. Channel passwords
are not encrypted at rest.

Writable startup verifies metadata directory permissions before recovery.
The server-owned data root is secured to `0700`; `system` directories have
group/other write bits removed. Private replication directories are also
secured to `0700`. New Unix server files use a process umask of at least `0077`. Permission
changes must actually take effect. Wrong ownership and unsafe credential files
remain errors. See [Running wodenbase on WSL](wsl.md) for Windows-mounted drives,
DrvFS `metadata`, and troubleshooting.

## Connection Reactors

`tokio_workers` (`WB_TOKIO_WORKERS`) sets the number of connection reactors
at startup, in the range 1..1024. It is a config/environment option, not a CLI
flag. By default, the reactor count is four times the available CPU parallelism,
with a minimum of 16 and a maximum of 64. For example, a 48-CPU server uses
64 reactors by default. Explicit settings above 64 remain valid through 1024.
On Linux, `tokio_affinity=auto` (`WB_TOKIO_AFFINITY`, the default) assigns
one allowed CPU to each reactor when the reactor count fits the calling
thread's effective CPU affinity mask and CPU quota. Sparse CPU masks and cgroup restrictions
are respected. Oversubscribed pools and other platforms retain scheduler-managed
placement. Use `tokio_affinity=off` to retain scheduler-managed placement on Linux.
Database-created compute and background threads retain the full server CPU mask.
Lazy pool sizing on bound reactors uses the server parallelism captured before
binding, including the startup CPU quota, rather than the single assigned CPU.
Both settings require a restart; they do not set query execution parallelism or
reserve CPUs exclusively for the database.

With automatic transaction admission, a prepared transaction finishing on a
blocking worker can return its execution permit after releasing its row locks.
It first reserves a completion slot from the remaining blocking worker budget.
The combined budget leaves capacity for a lock-releasing worker. An explicit
`WB_TXN_ADMISSION` limit applies through transaction completion.

## TLS

wodenbase supports TLS 1.2 and TLS 1.3. The SQL server uses rustls with the AWS-LC
crypto provider, enabling the standardized TLS 1.3 hybrid key exchange group
`X25519MLKEM768` (X25519 combined with ML-KEM-768). Classical X25519, P-256,
and P-384 key exchange remain available for existing TLS 1.2/1.3 clients. No
new server option or special certificate is needed. Hybrid key exchange does
not imply post-quantum certificate signatures, and TLS 1.3 alone does not
prove that hybrid key exchange was negotiated. REST/MCP HTTPS shares the
server TLS configuration; native replication retains its existing TLS provider.

The server defaults to `ssl_mode=auto`: it advertises TLS and generates an
ephemeral self-signed certificate when no certificate or key is configured.
Advertising TLS still allows plaintext connections unless
`require_secure_transport=ON` is set. The MySQL 8.0 client defaults to
`--ssl-mode=PREFERRED`: it negotiates TLS when the server offers it, so ordinary
connection examples omit this option. `PREFERRED` can fall back to plaintext
when TLS is unavailable. Use `--ssl-mode=REQUIRED` to require encryption without
verifying server identity.

Keep the default `caching_sha2_password` authentication plugin and use TLS for
client connections. A local MySQL Connector/J connection can use:

```text
jdbc:mysql://127.0.0.1:8738/test
```

Do not add `useSSL=false` or `sslMode=DISABLED` to this URL. Over TLS, SHA-2 full
authentication does not need RSA public-key retrieval, so
`allowPublicKeyRetrieval` can remain unset (Connector/J defaults it to `false`).
Connector/J defaults to `sslMode=PREFERRED`, which negotiates TLS when offered
and accepts the temporary self-signed certificate without verifying server
identity. It can fall back to plaintext when TLS is unavailable. To require
encryption, explicitly append `?sslMode=REQUIRED`; this mode fails if the server
does not offer TLS and also does not verify the certificate or hostname. The
[runnable client examples](../examples/README.md) use encrypted connections by
default.

For a stable server identity, install a CA-signed PEM certificate chain and its
matching PEM private key, then add these options to the server's config file:

```ini
[wodenbase]
ssl_mode = auto
ssl_cert = /etc/wodenbase/server-cert.pem
ssl_key = /etc/wodenbase/server-key.pem
require_secure_transport = ON
```

Make the key readable only by the server account and restart the server with
`--config`. Both `ssl_cert` and `ssl_key` must be supplied together; configuring
only one fails startup. CLI equivalents are `--ssl-cert` and `--ssl-key`;
environment equivalents are `WB_SSL_CERT` and `WB_SSL_KEY`.

Connect with a hostname covered by the certificate and the issuing CA:

```bash
mysql -hdb.example.com -P8738 -uapp -p \
  --ssl-mode=VERIFY_IDENTITY --ssl-ca=/path/to/ca.pem test
```

For Connector/J, use
`jdbc:mysql://db.example.com:8738/test?sslMode=VERIFY_IDENTITY` and configure the
issuing CA in the JVM trust store or with `trustCertificateKeyStoreUrl`,
`trustCertificateKeyStoreType`, and `trustCertificateKeyStorePassword`.

Connector/J delegates TLS to the JVM's JSSE provider. A provider supporting
`X25519MLKEM768`, such as SunJSSE in JDK 27, can negotiate hybrid key exchange
without changes to JDBC calls. Older JVMs continue to negotiate classical TLS.
JDK vendor backports vary; support for the standalone ML-KEM API does not by
itself imply TLS support. See the [JDK 27 release notes](https://www.oracle.com/java/technologies/javase/27all-relnotes.html).

To require hybrid key exchange with a supporting SunJSSE runtime, set
`-Djdk.tls.namedGroups=X25519MLKEM768` and use the JDBC URL
`jdbc:mysql://db.example.com:8738/test?sslMode=VERIFY_IDENTITY&tlsVersions=TLSv1.3`.
This JVM-wide restriction makes a connection fail if the peer cannot negotiate
that group. Leave the named-group restriction unset to retain classical fallback.
For verification, enable `-Djavax.net.debug=ssl:handshake` and check that the
**ServerHello** `key_share.server_share` selects `X25519MLKEM768`. An advertised
ClientHello group, `Ssl_version`, or `Ssl_cipher` alone is insufficient evidence.

If TLS is deliberately disabled, SHA-2 full authentication needs RSA encryption.
Connector/J then requires a preconfigured trusted `serverRSAPublicKeyFile` or an
explicit `allowPublicKeyRetrieval=true`. This is a client-side policy and cannot
be enabled by the server. Successful cached authentication does not remove this
requirement for subsequent full authentications, such as after a server restart.

`ssl_mode=disabled` disables server TLS and cannot be combined with certificate
or key options. The server's `auto`/`disabled` values differ from the client's
`REQUIRED`/`VERIFY_IDENTITY` values.

## Supported Options

<a id="data-file-io-modes"></a>
<a id="memory-used-by-wal-startup-recovery"></a>
<a id="zone-map-maintenance-and-diagnostics-supplement"></a>
See [Supported Options](configuration-resources.md#supported-options) for the detailed reference.

## Dynamic storage and service limits

The following GLOBAL variables can change while the server runs. SQL
and the startup file accept each name with or without `wb_`. SHOW and
persisted entries use the canonical `wb_` names. Changes to the startup
file take effect at the next restart.
SQL byte limits take integer bytes unless the name specifies MiB (`_mb`).
Timeouts and intervals take milliseconds.

| SQL variable | Default | Valid values | When a change takes effect |
| --- | ---: | --- | --- |
| `wb_checkpoint_interval_ms` | 60000 | 0 or positive | Next checkpoint poll and dirty-page age calculation |
| `wb_undo_mem_soft_limit` | 0 | 0 or positive | Next Undo pressure check |
| `wb_session_result_limit_bytes` | 0 | 0 or positive | Next materialized response reservation, including on existing connections |
| `wb_session_temp_table_limit` | 1024 | 0 or positive | New sessions |
| `wb_session_temp_storage_limit_bytes` | 1073741824 | 0 or positive | New sessions |
| `wb_session_temp_undo_limit_bytes` | 67108864 | 0 or positive | New sessions |
| `wb_http_max_calls_per_statement` | 1024 | 1–1000000 | First HTTP call of a statement |
| `wb_http_max_header_bytes` | 65536 | 1–1048576 | New outbound HTTP calls |
| `wb_http_max_request_bytes` | 4194304 | 1–67108864 | New outbound HTTP calls |
| `wb_http_max_response_bytes` | 4194304 | 1–67108864 | New outbound HTTP calls |
| `wb_rest_session_idle_timeout_ms` | 300000 | 1–1073741824 | New sessions or next ordinary activity |
| `wb_rest_transaction_idle_timeout_ms` | 60000 | 1–1073741824 | Transaction start or next transaction activity |
| `wb_rest_max_header_bytes` | 16384 | 1–1073741824 | New requests and newly negotiated transport limits |
| `wb_rest_max_request_bytes` | 8388608 | 1–1073741824 | Start of the next REST or MCP request |
| `wb_rest_memory_limit_mb` | 128 | 1–1073741824 | Next REST/MCP protocol allocation or growth |
| `wb_http_memory_limit_mb` | 128 | 1–65536 | Next outbound HTTP allocation or growth |
| `wb_ai_memory_limit_mb` | 128 | 1–65536 | Next AI allocation or growth |
| `wb_http_max_inflight` | 32 | 1–256 | Next outbound HTTP grant, including queued calls |
| `wb_http_max_queue` | 128 | 1–4096 | Next HTTP queue reservation |
| `wb_ai_max_inflight` | 32 | 1–256 | Next AI grant, including queued calls |
| `wb_ai_max_queue` | 128 | 1–4096 | Next AI queue reservation |
| `wb_backup_open_files` | 64 | 16–4096 | New tasks and shared copy permit calculations |
| `wb_backup_copy_threads` | AUTO | SQL `'AUTO'` or 1–64 | New tasks and subsequent shared permits |
| `wb_backup_chunk_memory_bytes` | 134217728 | 8388608–1073741824 | Start of a backup task |
| `wb_backup_spool_limit_bytes` | 17179869184 | 4194304–18446744073709551615 | Start of a backup or restore task |
| `wb_backup_bandwidth_bytes_per_sec` | 0 | 0 or positive | Next bulk chunk or rate-limit retry, 0 removes throttling |
| `wb_backup_foreground_commit_target_us` | 0 | 0–60000000 | Subsequent commit samples and feedback, 0 disables sampling |
| `wb_repl_apply_batch_txns` | 16 | 1–1000000 | Next logical replication apply batch |
| `wb_repl_apply_batch_bytes` | 4194304 | 1–1099511627776 | Next logical replication apply batch |
| `wb_repl_progress_sync_txns` | 64 | 1–1000000 | Next metadata group after saving outstanding progress |
| `wb_repl_progress_sync_interval_ms` | 100 | 1–60000 | Next metadata group |
| `wb_repl_relay_sync_txns` | 32 | 1–1000000 | Next group after syncing complete relay transactions |
| `wb_repl_relay_sync_interval_ms` | 100 | 1–60000 | Next relay group, with local deadline enforcement |
| `wb_parallel_threshold_rows` | 100000 | 0 or positive | Next plan or execution |
| `wb_parallel_min_pages` | 64 | 0 or positive | Next plan or execution |
| `wb_hash_join_parallelism` | AUTO | SQL `'AUTO'` or 1–64 | Next join plan and its execution |
| `wb_vectorized` | auto | off, on, auto | Next execution, including worker kernels |
| `wb_plan_cache` | ON | ON, OFF | Next compiled-plan lookup or publication |
| `wb_rest_max_connections` | 512 | 1–1073741824 | Next connection on either REST/MCP listener, subject to file descriptor capacity |
| `wb_rest_max_sessions` | 256 | 1–1073741824 | New temporary or persistent API session |
| `wb_rest_max_sessions_per_key` | AUTO | SQL `'AUTO'` or 1–1073741824 | Next session for any API key, including keys with open sessions |
| `wb_rest_max_inflight` | 64 | 1–1073741824 | Next shared session initialization or SQL execution |
| `wb_mcp_max_inflight` | 16 | 1–1073741824 | Next MCP session creation or SQL tool call |
| `wb_repl_max_connections` | 16 | 1–1024 | Next native replication connection on the source |
| `wb_repl_max_base_backups` | 1 | 1–16 | Next native base backup transfer |
| `wb_rest_default_timeout_ms` | 30000 | 1–1073741824 | New REST and MCP SQL requests |
| `wb_rest_max_timeout_ms` | 300000 | 1–1073741824 | New REST and MCP SQL requests |
| `wb_rest_max_json_response_bytes` | 16777216 | 1024–1073741824 | New REST SQL results, including the single-row limit for NDJSON |
| `wb_mcp_max_result_rows` | 1000 | 1–1073741824 | New MCP tool calls |
| `wb_mcp_max_result_bytes` | 1048576 | 8192–1073741824 | New MCP tool calls, including the envelope |
| `wb_repl_base_backup_drain_ms` | 3000 | 0–3600000 | Start of the next native base backup drain |
| `wb_slow_sql_ms` | 1000 | 0 or positive | Diagnostic check at statement completion |
| `wb_backup_freeze_budget_ms` | 1000 | 1–30000 | Entry into the next final backup barrier |
| `wb_buffer_pool_file_cache_max` | 1024 | 0 or positive | Next file open on a cache miss |
| `wb_hnsw_query_memo` | ON | ON, OFF | HNSW candidate lookup and publication |
| `wb_workload_high_cost_limit` | 100 | Finite, nonnegative, below normal | Next admission classification |
| `wb_workload_normal_cost_limit` | 10000 | Finite, above high | Next admission classification |
| `wb_hash_join_mem_limit_mb` | AUTO | SQL `'AUTO'` or whole MiB including 0 | Next query execution |
| `wb_hash_join_grace_partitions` | 128 | 2–256 | Next query execution |
| `wb_hash_join_grace_max_depth` | 4 | 1–8 | Next query execution |
| `wb_hash_join_work_area` | ON | ON, OFF | Next query execution |
| `wb_hash_join_fallback` | chunked | chunked, error | Next query execution |

Zero disables the corresponding session limit, Undo soft limit or checkpoint
time trigger. For base backup, zero allows no wait for conflicting writers.
The REST default timeout must never exceed the maximum. Raise the maximum
first when increasing both values, and lower the default first when reducing
both. The server also validates the resulting pair for the next restart.
If removing one persisted timeout would leave an invalid pair, remove the
other override first or set a compatible value before retrying.

An account with `SYSTEM_VARIABLES_ADMIN` or equivalent privileges can use
`SET GLOBAL` for a runtime change, `SET PERSIST` to also retain it after
restart or `SET PERSIST_ONLY` to stage it for the next start. These variables
do not accept `SET SESSION`. `DEFAULT` restores the built-in value, subject
to the same constraints. `RESET PERSIST` removes a stored override without
changing the running value.

```sql
SET GLOBAL wb_checkpoint_interval_ms = 30000;
SET PERSIST wb_session_temp_table_limit = 512;
SELECT @@GLOBAL.wb_checkpoint_interval_ms, @@GLOBAL.wb_session_temp_table_limit;
```

The two workload thresholds can cross their old values together. Both
the resulting live pair and the pair that would be loaded at startup
must satisfy `0 <= high < normal` when applicable. The server validates
the complete pair before publishing it. Use one PERSIST scope for the
whole list. For GLOBAL, specify the scope for each assignment.

```sql
SET PERSIST workload_high_cost_limit = 200, workload_normal_cost_limit = 5000;
SET GLOBAL hash_join_mem_limit_mb = 64, GLOBAL hash_join_grace_partitions = 32;
SELECT @@GLOBAL.wb_workload_high_cost_limit, @@GLOBAL.wb_hash_join_mem_limit_mb;
SET GLOBAL hash_join_mem_limit_mb = DEFAULT;
```

### Online resource, worker and replication policies

These 26 settings accept `SET GLOBAL`, `SET PERSIST` and `SET PERSIST_ONLY`.
Use the names below or omit the `wb_` prefix. Both forms use one persisted
key. Numeric ranges here apply to SQL. Existing startup options retain
their own validation, including CPU and shard caps. `DEFAULT` restores
the compiled choice. `RESET PERSIST` removes the saved key and keeps the
running value. The exception to GLOBAL-only scope is `wb_parallel_degree`,
which also has a session value.

| SQL variable | Default | Valid SQL values | Effective boundary |
| --- | ---: | --- | --- |
| `wb_buffer_pool_pct` | AUTO | 'AUTO' or 1–100 | After page resizing succeeds, at least 1024 pages |
| `wb_executor_memory_pct` | 30 | 1–100 | Next work-area calculation |
| `wb_query_mem_quota_pct` | 42 | 1–100 | New query budgets, as a percentage of the executor target |
| `wb_parallel_degree` | AUTO | 'AUTO' or 1–256 | New sessions and tasks, automatic planner default 4 |
| `wb_parallel_disable` | OFF | ON or OFF | New plans and maintenance work, preserving session requests |
| `wb_backup_workers` | 2 | 1–8 | New task permits and idle workers |
| `wb_backup_queue_capacity` | 64 | 1–256 | New submissions |
| `wb_event_workers` | AUTO | 'AUTO' or 1–32 | Next dispatch, automatic CPU count capped at 4 |
| `wb_lock_wait_ms` | 30000 | Unsigned milliseconds | New storage waits, session and internal deadlines still take precedence |
| `wb_repl_apply_workers` | 1 | 1–16 | Next logical apply batch, subject to CPU, ordering and memory limits |
| `wb_repl_relay_segment_bytes` | 33554432 | 4096–1099511627776 | Next complete transaction boundary, existing segments stay readable |
| `wb_repl_reconnect_ms` | 1000 | 1–60000 | Next native retry calculation, with jitter and exponential backoff |
| `wb_workload_priority_enabled` | ON | ON or OFF | New admission, with queued work still serviced |
| `wb_buffer_pool_io_threads` | AUTO | 'AUTO' or 1–16 | After reassignment of IO stripes, capped by shard count |
| `wb_repl_apply_queue_bytes` | 16777216 | 65536–1073741824 | Next native receiver negotiation |
| `wb_repl_chunk_bytes` | 1048576 | 4096–67107840 | Next native transfer, subject to local and peer limits |
| `wb_repl_heartbeat_ms` | 1000 | 1–60000 | Next native handshake |
| `wb_repl_max_inflight_bytes` | 33554432 | At least 4096 | Next sender budget check, at least one negotiated chunk |
| `wb_repl_require_secure_transport` | OFF | ON or OFF | New logical replica connections |
| `wb_default_auth_plugin` | caching_sha2_password | caching_sha2_password, mysql_native_password, sha256_password | New handshakes and accounts created without an explicit plugin |
| `wb_mcp_allowed_origins` | [] | JSON array of HTTP(S) origins | Next MCP request, replacing the whole allow-list |
| `wb_disk_write_min_free_bytes` | AUTO | 'AUTO' or at least one WAL segment plus 32 MiB | Next disk pressure check on a protected volume |
| `wb_sequence_wal_batch` | 32 | 1–9223372036854775807 | New reservation windows only |
| `wb_repl_mode` | async | async or semi_sync | Next native commit |
| `wb_repl_semi_sync_wait_count` | 1 | 1–1024 | New native confirmation waits |
| `wb_repl_semi_sync_timeout_ms` | 10000 | Positive, representable milliseconds | New native waits including remote sequence confirmation |

```sql
SET GLOBAL wb_executor_memory_pct=25, GLOBAL wb_query_mem_quota_pct=25;
SET GLOBAL wb_buffer_pool_pages='AUTO';
SET SESSION wb_parallel_degree=DEFAULT;
SET PERSIST wb_repl_max_connections=4, wb_repl_mode='semi_sync',
            wb_repl_semi_sync_wait_count=2, wb_repl_semi_sync_timeout_ms=500;
SET PERSIST_ONLY wb_mcp_allowed_origins='["https://console.example.org"]';
```

In an option file, keep the JSON quotes by enclosing the origin list in
single quotes, for example `wb_mcp_allowed_origins='["https://console.example.org"]'`.
The parser removes unprotected quote characters.

Explicit `wb_buffer_pool_pages`, `wb_executor_memory_target_mb` and
`wb_query_mem_limit_mb` take precedence. Assign `'AUTO'` to each absolute
setting to resume percentage-based sizing, including when an explicit
startup value exists. Zero remains invalid. A blocked pool shrink can
fail. Check `information_schema.WB_ENGINE_STATUS` for `buffer_pool_pages`,
`executor_memory_target_bytes`, `query_mem_limit_bytes` and the three
`*_pct_overridden` indicators. Reducing queue capacity never discards
accepted jobs. Excess workers finish their current job before retiring.
Track `event_workers_live`, `backup_workers_live`, `event_jobs_queued`,
`backup_jobs_queued` and `buffer_pool_io_threads`. Check `disk_write_floor_bytes` for the active free-space threshold. A zero value means the volume has no active reserve. Increases require enough space for both the threshold and recovery headroom. Backup workers are
created lazily. The IO automatic target is half the available CPU count,
rounded down with a minimum of one.

Global writes require the usual system-variable administration rights.
Origin changes additionally require `API_KEY_ADMIN`, plugin changes
`CREATE USER`, and transport enforcement and native confirmation changes
`REPLICATION_SLAVE_ADMIN`. Existing accounts keep their credentials.
Secure or stop running plaintext logical channels before enforcing TLS.
For semi-sync, update the wait count and connection cap together if
needed. The running and next-start combinations are checked separately.
First-time physical bootstrap precedes persisted SQL replay and still
uses startup settings.

Monitor `systems_policy_version` and `repl_next_chunk_bytes`,
`repl_next_apply_queue_bytes` and `repl_next_max_inflight_bytes` for local
targets. `repl_handshake_target_version`, `repl_handshake_oldest_version`
and `repl_links_pending_reconnect` track native attempts using older
chunk, queue or heartbeat settings. Existing connections are kept.
For an immediate change, first check replication health and ACK capacity,
then stop and start one replica at a time and verify catch-up. Logical
channel metrics include `apply_workers_target`, `segment_bytes_target`
and `last_batch_width_limit`. SQL changes do not rewrite existing relay
segments, revoke issued sequence values or recall in-flight frames.

To roll back, record the current GLOBAL values, explicit overrides and
`performance_schema.persisted_variables` before the change. Restore the
running settings, then use `SET PERSIST_ONLY` for previously saved keys and
`RESET PERSIST` only for newly created keys. Check `variables_info` for
the source and confirm the effective limits after each step.

### Recovery and retention settings

The following GLOBAL policies accept `SET GLOBAL`, `SET PERSIST`,
`SET PERSIST_ONLY` and `RESET PERSIST`. The short startup names and
canonical SQL names share one persisted key. `DEFAULT` selects the built-in
default. `'AUTO'` removes an explicit ceiling for the two settings that
support it. Use integer bytes or milliseconds in SQL, except for the
memory limit in whole MiB.

| SQL name | Built-in value | Online change |
| --- | ---: | --- |
| `wb_repl_max_retained_bytes` | 17179869184 | Nonnegative extra WAL bytes retained for native replica slots at checkpoint. Zero allows no extra history |
| `wb_repl_slot_timeout_ms` | 300000 | Positive milliseconds until an inactive slot can stop retaining WAL. Legacy startup zero resolves to 1 ms |
| `wb_binlog_retention_bytes` | AUTO | Nonnegative byte threshold for rotation and retirement, or `'AUTO'` for no byte threshold |
| `wb_memory_limit_mb` | AUTO | Positive whole MiB or `'AUTO'`, also accepted as `memory_limit` or `wb_memory_limit` |
| `wb_wal_segment_bytes` | 268435456 | At least 128 bytes, subject to file limits and available space. Affects subsequent rotation decisions |
| `wb_disk_recovery_reserve_bytes` | 1073741824 on Linux and macOS | Nonnegative bytes. Zero disables disk protection and releases both reserves. Other platforms default to zero and cannot enable it |

Assign only one group per statement. Native retention accepts both settings
together. Disk layout accepts both settings and `wb_disk_write_min_free_bytes`
together. Set the memory limit and binlog threshold separately. In addition
to global variable privileges, native retention requires
`REPLICATION_SLAVE_ADMIN`, binlog retention requires `BINLOG_ADMIN` and
changing WAL size or the recovery reserve requires `RELOAD`.

#### Check for history loss

Use a literal value in a read-only preview. The returned JSON describes
the current snapshot. A concurrent ACK, writer, reader or checkpoint may
change it before the real SET, which validates the proposal again.

```sql
EXPLAIN SET GLOBAL wb_repl_slot_timeout_ms=600000,
            GLOBAL wb_repl_max_retained_bytes=34359738368;
EXPLAIN SET GLOBAL wb_binlog_retention_bytes=8589934592;
SET PERSIST wb_repl_slot_timeout_ms=600000, wb_repl_max_retained_bytes=34359738368;
SET GLOBAL wb_binlog_retention_bytes='AUTO';
```

Check `additional_losses` and the slot lists for native replication.
A live base copy or an unexpired reconnect lease blocks changes
that reduce the byte cap or shorten the promised reconnect window
(`seed_conflict`). The existing hard byte cap continues to apply even
during seeding. A lease protects against inactivity expiry only. A slot transition is checked against concurrent progress and
persisted before it can release history. Normal backup capture, transaction
and recovery floors still apply. The byte threshold covers extra history
pinned by slots, not the size of the entire WAL directory.

For binlog, `additional_files` counts additional closed files selected by
the byte threshold, conservatively including temporarily pinned files.
The preview shows the first pin, the first and last candidate file and
their GTID sets. Review downstream positions independently, especially
for disconnected clients. Automatic retirement stops at the first pin
or active file. Time-based expiry is independent. **Zero is an active
byte limit** and can cause rotation on every write. A large transaction
and the active file can temporarily exceed the threshold.

Live changes that would immediately retire additional slots or files are
rejected. Let replicas catch up or review the normal authorized history
purge procedure first. Future writes and elapsed time can still retire
history. Changing a threshold back cannot restore deleted logs. A replica
that has lost required WAL must be seeded again.

`SET PERSIST_ONLY` stages a value without allocating space or deleting
history. Recovered policies are rechecked against the opened resources.
If an immediate reduction is unsafe, automatic purge can be held. Inspect
`repl_retention_pending` and `binlog_retention_paused` in
`information_schema.WB_ENGINE_STATUS`. The native check runs at a primary
checkpoint. For binlog, review the prefix and set a safe threshold or
`'AUTO'` to resume. An inactive binlog writer does not start because a
byte threshold was set.

#### Resize memory and storage

```sql
SET GLOBAL wb_memory_limit_mb=2048;
SET PERSIST wb_wal_segment_bytes=134217728,
            wb_disk_recovery_reserve_bytes=536870912,
            wb_disk_write_min_free_bytes='AUTO';
SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS
 WHERE METRIC_NAME IN ('memory_limit_configured_bytes','sql_memory_hard_limit_bytes',
  'process_memory_hard_limit_bytes','buffer_pool_pages','wal_segment_bytes',
  'disk_recovery_reserve_bytes','disk_write_floor_bytes');
SHOW GLOBAL STATUS LIKE 'Wb_disk_%';
```

The memory ceiling covers governed ownership. It does not set an RSS
limit. The physical pressure gate remains active. A derived buffer pool
is resized with the cap. An explicit pool that cannot fit, outstanding
reservations, pinned pages or a failed eviction can prevent a reduction.
Check actual limits and reduce workload or explicitly resize the pool
before retrying. Existing allocations remain valid. Critical work retains
the [documented compensation allowance](configuration-resources.md#sql-memory-limit).

WAL files already containing data are never truncated by a configuration
change. The next append can rotate an oversized segment. Background
preparation from a retired layout is discarded. Zero-filled segments
can still rotate at 16 MiB. Size the disk for the peak while old and new
allocations coexist. With protection enabled, the cleanup allocation
and automatic free-space floor each equal twice the segment size plus
32 MiB. An explicit floor must cover one segment plus 32 MiB. The floor
applies to space left after allocation. The recovery file and WAL must
share a supported volume.

Disk layout changes require a writable persistent instance. A busy
cleanup lease, a paused volume, an overflow, insufficient free blocks
or failed physical allocation can reject the change. Disabling the
reserve is a protection change and cannot be used to bypass an active
low-space pause. Check `Wb_disk_recovery_reserve_armed`,
`Wb_disk_cleanup_reserved_bytes` and `Wb_disk_write_limited`. Restore
the previous configuration as a group if needed. Preserve the old
persisted entries separately from the runtime settings.

### Managed file and TLS reload

On Unix, a process operator can replace the original `--config` file and
send `kill -HUP <server-pid>`. With no option file the server can still
reread configured certificate and policy files. Use a trusted directory,
write a complete replacement with the original permissions, and rename
it atomically. Original environment and command-line overrides still
win. Omitting a setting from the new file restores its startup default
unless an override applies. Keep the previous file and all referenced
materials until the new handshakes and requests have been verified.

| Group | Reloaded options | Behavior |
| --- | --- | --- |
| `ai` | `ai_local_config` | Validate the new policy and advance the generation checked by active calls |
| `http` | `http_local_config` | Replace the validated HTTP policy and invalidate old requests |
| `spool` | `backup_remote_spool_dir` | Require a writable absolute directory outside the data directory. Active captures keep their workspace |
| `object_store` | `object_store_config` | Build the bucket map before replacement. Existing store handles retain their client |
| `repl_tls` | `repl_tls_ca`, `repl_tls_cert`, `repl_tls_key`, `repl_tls_mode`, `repl_tls_server_name` | Replace both halves of the native TLS configuration for future connections. Non-loopback endpoints require mTLS |
| `backup_keys` | `backup_key_file` | Verify the configured repository and keys used by the running process before changing the source for future opens |
| `rest_previous_keys` | `rest_previous_keys_file` | Require an external REST master key and validate every stored API key envelope before replacing the previous keys |
| `listener_tls` | `ssl_ca`, `ssl_cert`, `ssl_key`, `ssl_mode`, `rest_ssl_cert`, `rest_ssl_key`, `rest_tls_mode` | Replace the MySQL and REST/MCP acceptors together. A REST-specific pair overrides inheritance |

For managed keys, install server-owned files with mode 0600. Keep old
material for backups and offline recovery. A change of key file path
or contents requires a reload. The server keeps the last validated
generation in memory. A new backup encryption identity requires a new
repository and full base. Reloading previous REST keys does not change
the active master key or rewrap stored data keys. See [backup key
management](backup-and-recovery.md) and [REST authentication](rest-api.md).

A malformed option file prevents the reload. After parsing, each group
is independent. A rejected group keeps its last active version and other
valid groups can advance. Check the server log and the metrics below.
A failed reload leaves the edited file on disk. Correct or restore it
before restarting and signal again. A successful reload cannot guarantee
trust by the remote peer. Verify a new client connection and replication
progress before retiring old keys. Existing sockets retain their
negotiated transport. A mode change keeps the same listening addresses.
Plaintext REST requires loopback and cannot replace the primary HTTPS
listener while an additional loopback HTTP listener is configured.

```sql
SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS
 WHERE METRIC_NAME LIKE 'config_reload_%';
```

`config_reload_attempts` counts completed passes. `config_reload_failures`
counts passes with errors. `config_reload_<group>_version` counts successful
publications for that group. These counters reset on process restart.
The 18 options use the startup file for persistence. SQL compatibility
variables such as `ssl_cert` do not rotate server credentials. The existing
`ALTER SYSTEM RELOAD AI CONFIG` and `ALTER SYSTEM RELOAD HTTP CONFIG`
commands reread the currently active path. Other startup-only changes
and changes on platforms without `SIGHUP` require a restart.

### Changing runtime policies

Use a grouped assignment when updating related settings. For example,
this changes the next logical replication batch without splitting an
already accepted source transaction.

```sql
SET GLOBAL wb_repl_apply_batch_txns = 8, GLOBAL wb_repl_apply_batch_bytes = 2097152;
SET PERSIST wb_parallel_min_pages = 32, wb_parallel_threshold_rows = 50000;
SET GLOBAL wb_hash_join_parallelism = 'AUTO';
SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS
WHERE METRIC_NAME IN ('tuning_version', 'planning_policy_version')
   OR METRIC_NAME LIKE 'repl_channel%';
```

Related values publish together. Already running tasks may continue using
an earlier version. Inspect the [replication group state](configuration-resources.md#mysql-replication-and-relay-logs)
before relying on new sync limits. The tuning version advances for a changed
runtime policy. The planning version advances only for the five planning
and execution settings at the end of the policy group. Changes to resource
budgets do not enable disabled services. Use raw unsigned integer sizes.
For automatic copy or join parallelism, omit the startup option or use
SQL `DEFAULT` or `'AUTO'`. Explicit values and automatic mode persist distinctly.

### Online admission limits

Raising a limit makes new capacity available immediately. Lowering it
preserves existing connections, transactions, transfers and running work.
A request needs a free slot in every applicable pool. At or above the
new ceiling the server refuses new reservations until usage falls below
the ceiling. Changing a limit does not enable a disabled service.

Use a single SET for related limits. Each admission sees one version of
the group. A grouped PERSIST writes the changes together before publishing
them. An unsuccessful write leaves the live limits unchanged.

```sql
SET GLOBAL wb_rest_max_sessions = 128,
    GLOBAL wb_rest_max_sessions_per_key = 'AUTO';
SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS
WHERE METRIC_NAME LIKE 'rest_max_sessions%';
SET PERSIST wb_rest_max_sessions = 128,
    wb_rest_max_sessions_per_key = 'AUTO';
```

For each of the seven short names above, `WB_ENGINE_STATUS` appends
`_requested`, `_effective`, `_used`, `_excess` and `_rejected`.
Excess is the positive difference between usage and effective capacity.
For the per-key quota, usage is the largest current count for any single
key. No key names are exposed. Rejections count failed reservations over
the lifetime of the corresponding pool. `admission_policy_version` changes
when a new runtime policy is published. The limits of a disabled service
can be inspected even when there are no active reservations.

For a rollback, first restore the prior runtime values. Then restore the
prior persisted overrides with `SET PERSIST_ONLY`, or use `RESET PERSIST`
for keys that originally had no override. Verify the effective settings
and `performance_schema.persisted_variables` separately.

See [storage and memory](configuration-resources.md), [outbound HTTP](http.md),
[REST](rest-api.md), [MCP](mcp.md) and [native replication](native-replication.md)
for the corresponding resource accounting rules.

## Sequence Persistence

See [Sequence Persistence](configuration-resources.md#sequence-persistence) for the detailed reference.

## Performance Schema

See [Performance Schema](configuration-resources.md#performance-schema) for the detailed reference.

## Precedence and When Settings Take Effect

The override order from lowest to highest is:

1. Built-in defaults;
2. The `[mysqld]` group of the config file;
3. The `[wodenbase]` group of the config file;
4. Existing `WB_*` process environment variables;
5. Command line arguments;
6. Supported persisted global variables in
   `<data_dir>/system/mysqld-auto.cnf`.

The config file and environment variables are never written back. When `RESTART`
executes, the new process rereads the files using the original command line, so
changes to the files take effect after the restart. Static options such as
storage layout and listening addresses require a restart. Dynamic
system variables can be changed with `SET GLOBAL` and persisted with
`SET PERSIST`. `mysqld-auto.cnf` is managed only by `SET PERSIST`,
`SET PERSIST_ONLY`, and `RESET PERSIST` and should not be edited by hand.

The config file may contain initialization passwords, replication passwords, or
private key paths. On Unix, wodenbase refuses to start if the config file allows group
or other writes; it is recommended to be owned by the service account with mode
`0600`.

For forgotten administrator credentials, see [root password recovery](password-recovery.md).
The offline command uses only its explicit data directory and the recovery contract
persisted there; it does not read this configuration file.

### Low Disk Space

Disk pressure protection is enabled by default for persistent read-write
instances on Linux and macOS. `disk_recovery_reserve_bytes`
(`WB_DISK_RECOVERY_RESERVE_BYTES`) defaults to 1 GiB (`1073741824` bytes).
Use [online disk layout settings](#resize-memory-and-storage) or the
startup option to override the reserve size. Zero disables protection
and releases existing reserves. The data and
WAL directories must share a filesystem that supports physical file allocation.
While protection is enabled, also budget **two WAL segments plus 32 MiB**
(544 MiB with the default 256 MiB segments) for online cleanup. This additional
allocation is held in an anonymous file on the data volume. It counts toward
filesystem usage but does not appear in directory listings. Process exit
releases it automatically.

`disk_write_min_free_bytes` (`WB_DISK_WRITE_MIN_FREE_BYTES`) defaults to
two WAL segments plus 32 MiB. An explicit value must cover at least one
WAL segment plus 32 MiB. This watermark applies to free space **after**
both physical allocations.

The write gate considers free blocks, free inodes, and pending dirty pages.
Ordinary writes receive a disk pressure error before admission. Consistent
table reads and completion of admitted transactions remain available while
storage is healthy. On-volume query spills respect the write headroom.
Writing resumes above the low watermark by an additional one eighth
of the watermark, with a minimum gap of 4 MiB.
Both reserves must be in place before ordinary writes resume. With default
settings and no pending pages, resuming requires 612 MiB free if both reserves
are present, 1156 MiB if only the cleanup reserve is missing, or 2180 MiB if
both must be rebuilt.

An idle administrator session can purge a single recycle-bin entry or
permanently drop a single table with `SET SESSION wb_recyclebin = OFF`.
Existing privileges and locks apply.
The cleanup must fit in the available space after accounting for dirty pages.
Wait for active writers to finish before retrying a rejected cleanup.
Permanent drops with foreign keys, triggers, or vector directory cleanup
require ordinary write headroom. Check the file system after asynchronous
cleanup to confirm how much space was returned.

If the available blocks cannot cover an eligible cleanup, the server can
release the online cleanup allocation under the exclusive cleanup lock. It
checks actual free space again before proceeding. This leaves the startup
recovery reserve untouched. The budget allows for WAL rotation during the
purge decision and again during asynchronous file retirement. Large manifests,
pending data pages, inode exhaustion, separate binlog volumes and competing
allocations can still require additional space. If cleanup is rejected, stop
competing writes and free space outside the data directory or extend the
volume. Never remove database files manually.

```sql
SHOW GLOBAL STATUS LIKE 'Wb_disk_%';
SHOW RECYCLEBIN;
-- After confirming the entry can be permanently deleted, use its RECYCLE_NAME.
PURGE RECYCLEBIN r_12345;
```

For a binlogged DROP, the cleanup budget also covers the event, possible
rotation, and binary log index and manifest staging on their filesystem.
The server synchronizes this statement's binlog before committing the WAL
record that references it. It publishes the catalog change and then
retires the table's files. Binlogged cleanup requires persistent WAL. At
startup, the durable binlog index determines whether to finish or roll back an
interrupted rotation before WAL-based binlog recovery. Rotation for this cleanup
leaves time- and size-based binlog retention to the background worker.

The recovery reserve is a physical allocation in
`system/disk-recovery.reserve`. When opening an initialized writable database,
the server checks whether to release it under the data directory lock before
writing the pending administrator recovery record and starting WAL recovery.
On filesystems that report inode counts, fewer
than 32 available inodes also trigger this release. A failed filesystem probe
leaves a valid recovery reserve intact. Online cleanup preserves its own
reserve when inodes are scarce or the probe fails.
Size the recovery reserve for extra space needed during REDO, UNDO, log rotation,
and index rebuilding. Concurrent external writes, filesystem quotas that the
available-space probe cannot observe, and allocations that outgrow the
configured headroom can still exhaust the disk. Existing fail-stop and WAL
recovery rules apply to storage failures. Inspect
`Wb_disk_write_limited`, `Wb_disk_available_bytes`,
`Wb_disk_recovery_reserve_armed` and `Wb_disk_cleanup_reserved_bytes` with
`SHOW GLOBAL STATUS`. The last counter reports the online allocation held
by the running server and drops to zero when it is released.

### Shutdown, Corruption Recovery, and Replication Initialization

`KILL CONNECTION` closes a connection even while it is waiting for LOCAL INFILE
data. Canceling a LOCAL upload also rolls back the incomplete statement; an
interrupted upload may close the connection because a partially received frame
cannot safely become the next SQL command. During result transmission,
`KILL QUERY` completes the current frame before reporting interruption. If the
client stops reading, `net_write_timeout` bounds that wait; `KILL CONNECTION`
can close immediately.

- `SIGINT`, `SIGTERM`, SQL `SHUTDOWN`, and `RESTART` all perform a controlled
  shutdown. `SIGHUP` requests a [managed reload](#managed-file-and-tls-reload) and does not
  trigger shutdown. A failed final checkpoint cancels the restart and causes a
  non-zero exit. An SQL OK acknowledges the request. Check the process status
  and logs for the outcome.
- A fail-stopped instance continues to accept authorized `KILL`, `SHUTDOWN`,
  and `RESTART` commands. Once connections and writers have drained, it skips
  the final checkpoint and leaves the existing recovery point intact. A halt
  exits non-zero to report that startup recovery is required. `RESTART`
  relaunches the server and runs normal WAL recovery. After a disk-full failure,
  make enough space available for recovery before requesting `RESTART`.
- After shutdown begins, `SIGINT`/`SIGTERM` keep being listened on: repeated
  signals only log a single "shutting down" notice and do not interrupt
  connection draining or the final checkpoint. If these signals arrive after SQL
  `SHUTDOWN` / `RESTART` initiated the shutdown, they neither force an exit nor
  change the planned operation.
- On Unix, `SIGUSR1` and `SIGUSR2` retain their default terminating behavior;
  they are not log-reopen commands. Do not copy another daemon's
  logrotate signal recipe; use `SIGTERM` or SQL `SHUTDOWN` for a controlled stop.
- `WB_SHUTDOWN_TIMEOUT_MS` controls the foreground connection drain wait
  (default 60000 ms, i.e. 60 seconds; 0 skips it). On expiry, sessions are
  canceled and the same duration (at least 1000 ms) is waited for rollback to
  finish; if still unfinished, the process force-exits non-zero, cancels the
  RESTART, and runs no checkpoint concurrent with active writes. Event and
  replication writer threads must be joined before the final checkpoint; when
  something blocks for a long time and an emergency stop is truly needed, the
  administrator explicitly uses `SIGKILL` (`kill -9`); this skips the normal
  shutdown and the next startup requires crash recovery.
- The absolute path of the executable for RESTART is cached at startup; when the
  current program path cannot be obtained, it is resolved against the working
  directory or PATH at startup. If the path cannot be determined, error 3707 is
  returned before accepting the shutdown request.
- `RESTART` does not inherit the one-shot environment variables
  `WB_WAL_FORCE_RECOVER`, `WB_UNDO_FORCE_RECOVER`, or `WB_REPAIR_ROLE`.
  Regular configuration environment variables are still inherited.
- On Windows, foreground `RESTART` launches the same executable with the same
  arguments, working directory, environment, and standard streams after the
  graceful shutdown sequence. The replacement has a new PID and waits for the
  old process to release the data-directory lock. Set `WB_RESTART_DISABLE=1`
  when an external supervisor owns process replacement. The [Windows service](windows-service.md)
  leaves restart to SCM. SQL `RESTART` returns error 3707 in service mode.
- Startup rejects corrupt sealed WAL segments even with
  `WB_WAL_FORCE_RECOVER=1`. On the active segment, a complete header with
  bad magic, a length beyond EOF, a checksum mismatch, or nonzero data after
  a zero header also prevents normal startup. See [WAL recovery checks](wal-durability.md).
  Explicitly setting `WB_WAL_FORCE_RECOVER=1` allows lossy salvage of some
  active-segment errors. Before trimming damaged bytes the server saves
  `*.log.force-recover-<pid>-<offset>.bak` in the same directory and logs the
  discarded range. This option cannot reconstruct transactions and is
  unsuitable for permanent configuration.
  During crash recovery it also permits a missing undo predecessor to terminate
  that transaction's undo chain after the retained suffix has been undone. A
  warning identifies the transaction and missing LSN; changes in missing history
  cannot be verified or undone. Transaction mismatches and non-backward undo
  links remain fatal. Backup restore does not permit this undo salvage mode.
- A corrupted `role.json` refuses startup by default and reports the path.
  Restoring a trusted backup is preferred; explicitly setting
  `WB_REPAIR_ROLE=replica` backs up the corrupted metadata and atomically writes
  an unconfigured read-only replica role. After startup, configure the source
  with `CHANGE WB MASTER TO`. If the existing `WB_ROLE` conflicts with the
  read-only replica role, change it to `auto` or `replica`; the repair does not
  automatically restore the original primary identity.
- An existing, seeded native replica can start without a source for read-only
  access and administration. An unseeded replica needs a source before it can
  accept SQL. After `RESET WB REPLICATION`, remove the startup source if the
  replica should stay detached. Otherwise startup can install a new base backup.
  See [native replication administration](native-replication.md#status-and-administration).
- Set `skip_replica_start=ON` (alias `skip_slave_start`) in the option file,
  pass `--skip-replica-start`, or set `WB_SKIP_REPLICA_START=1` to load
  persisted MySQL channels without automatically starting their threads.
  Both SQL names are read-only globals. The legacy environment flag
  `WB_REPL_NO_AUTOSTART=1` also suppresses automatic startup. Leave
  `WB_REPL_START` unset to avoid explicitly starting the default channel.
- Environment variables for source connection details initialize the
  channel the first time. Persisted configuration takes precedence; `RESET
  REPLICA ALL` stores a deletion marker so a restart does not recreate the
  channel from the same environment variables. An explicit
  `CHANGE REPLICATION SOURCE TO` can recreate the channel and clear the marker.
- `FLUSH LOGS` flushes the query logs and rotates the enabled binlogs at the same
  time. The binlog index is written atomically; when corrupted or inconsistent
  with the manifest, startup is explicitly refused without rolling back the
  active position.
  After successful history reconciliation, startup removes abandoned regular
  index staging files matching that index's atomic-write PID/sequence names.
  Unpublished staging files never replace a missing or invalid recovery proof.

### BTREE Leaf Splits

By default, an overflowing BTREE leaf uses the insertion position to choose a
split point. Inserts near the end of a local key range can leave room for
further growth even when other ranges follow it. For interior inserts, the
engine can redistribute entries across a sparse, resident sibling under the
same parent before allocating another page. The engine checks the encoded
size of each resulting page. Existing pages need no conversion or rebuild.

Set `WB_INDEX_FILLFACTOR` to a percentage to request a fixed target for the
bytes retained on the left side of a split. The engine reads this environment
variable once per process at the first split decision. Values that parse as
an unsigned byte are clamped to 10–95. A value of `50` selects the previous
balanced policy and bypasses insert-time redistribution. The target does
not guarantee a minimum occupancy or change bulk loading.

### Online BTREE Index Diagnostics

`information_schema.WB_ENGINE_STATUS` exposes `online_index_prepare_us`,
`online_index_replay_us`, `online_index_validation_us`,
`online_index_publish_us`, and `online_index_barrier_wait_us`, accumulating
preparation, incremental replay, initial constraint validation, publication, and
metadata lock wait durations respectively. The replay duration includes the final
increment inside publication, so these times cannot simply be added together.
`online_index_tail_entries_peak` and `online_index_tail_bytes_peak` are the peaks
of increments admitted into the publication window, bounded by 4096 entries and
1 MiB respectively; `online_index_log_bytes_peak` is the per-index memory peak
while the incremental log is being consumed. These metrics are process-cumulative
and are used together with the `index_build_*` scan, sort, tree-build, fsync, and
spill metrics.

### OPTIMIZE TABLE Online Defragmentation

`OPTIMIZE TABLE` reuses the online COPY memory budget, change log, cancellation,
and progress mechanisms. `WB_DDL_COPY_MAX_FINAL_MS` (default 5000 ms, at most
60000 ms) bounds the tail replay time inside the final exclusive barrier.
Online COPY allows up to 100,000 change-log entries and 16 MiB of row values
in the final replay. Expensive index maintenance can trigger an earlier
catch-up pass below those limits. After three unsuccessful catch-up passes it blocks new
writes to drain the backlog before exclusive publication. This also applies
to `ALTER TABLE ... LOCK=NONE`. The drain, file syncs and metadata commits
can extend total lock time beyond the replay budget. `WB_LOB_SHRINK_DISABLE` /
`WB_LOB_SHRINK_MIN_FREE_PAGES` only control the extra shrink of free LOB tail
pages after replay and do not disable OPTIMIZE's full physical rebuild.

Progress/cancellation: `information_schema.WB_DDL_JOBS`,
`CANCEL DDL JOB <job_id>`. In `information_schema.WB_ENGINE_STATUS`,
`ddl_copy_barrier_wait_us`, `ddl_copy_lock_hold_us`, `ddl_copy_lock_hold_max_us`,
and `ddl_copy_final_tail_rows` are the shared online COPY cumulative metrics; the
lock-hold metrics include any write drain and the final publication barrier.
Only persistent storage is supported. See the compatibility document for details.

### System Variable Scope and Persistence Protection

`SET GLOBAL` changes the global value; for GLOBAL/SESSION dual-scope variables,
new connections inherit that default while existing connections keep their
session values. `SET SESSION ... = DEFAULT` takes the current global value, and
`SET GLOBAL ... = DEFAULT` restores the built-in default. The SESSION values of
`max_allowed_packet`, `net_buffer_length`, and `max_user_connections` are
read-only, preventing session writes from polluting the globals.

After login, `wait_timeout` covers the wait for the first command byte.
Once that byte arrives, `net_read_timeout` bounds reads of the remaining
header and payload, including compressed frames. The connection uses its
session values for `net_read_timeout` and `net_write_timeout` from the next
command. Global settings supply defaults for new and reset connections.

`wb_cursor_per_session_max` and `wb_cursor_global_max` count SQL and binary
protocol cursors together. Earlier versions counted each kind separately.
When upgrading a workload that mixes both kinds, size each limit for their
combined peak.

The MySQL command loop enforces `@@SESSION.max_allowed_packet` for incoming
commands and accumulated prepared statement long data. Existing sessions keep
their limit after `SET GLOBAL max_allowed_packet`. New connections inherit the
new default. A successful `COM_RESET_CONNECTION` or `COM_CHANGE_USER` also
refreshes the limit, so connection pools can pick up a change on reset.

`back_log` and `open_files_limit` are read-only startup settings and report the
effective listener backlog and operating-system file limit. `lc_messages`
currently accepts only `en_US`; other message locales return an unsupported
feature error rather than changing only the reported value.

An unknown system variable returns 1193 by default. When compatibility with
lenient clients is genuinely needed, `WB_SYSVAR_UNKNOWN=warn` can be set
explicitly; persistence operations always reject unknown variables.
`require_secure_transport=ON` rejects new plaintext TCP connections during the
handshake (3159); TLS connections remain usable.

The default `sql_mode` is
`ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION`.
SET GLOBAL changes the inherited default for new sessions; use SET SESSION for
the current connection. An explicitly empty mode enables non-strict behavior.
See [type conversion](data-types.md#12-type-conversion-and-sql_mode) before
changing data validation. `schema_definition_cache` is read-only `0`: catalog
descriptors are governed automatically. `optimizer_trace_features` reports the
fixed supported category string; independent category toggles are unsupported
and assignments are rejected rather than reported as an effective tuning change.

`innodb_deadlock_detect` (alias `wb_deadlock_detect`) is a dynamic GLOBAL
boolean with default `ON`. `SET GLOBAL` takes effect for existing sessions and
transactions as well as new ones; `SET SESSION` and bare `SET` are rejected.
Writes require the usual global system-variable administration privilege.
`SET GLOBAL ... = DEFAULT` restores `ON`. Both names accept `ON`/`OFF`,
`TRUE`/`FALSE`, or `1`/`0` and share one persisted setting through `SET PERSIST`
and `SET PERSIST_ONLY`. `SHOW VARIABLES` and persisted-variable views use the
canonical name `innodb_deadlock_detect`.

For example, disable transaction deadlock detection at runtime and across
restarts with `SET PERSIST wb_deadlock_detect = OFF`. The option file also
accepts `innodb_deadlock_detect=OFF` or `wb_deadlock_detect=OFF` in `[mysqld]`
or `[wodenbase]`. Disabling detection leaves lock enforcement, wait diagnostics,
timeouts, and MDL detection active. Existing wait cycles are checked on the
next lock-acquisition retry after detection is re-enabled. See
[MVCC and locking](mvcc-and-locking.md#locking-reads-wait-strategies-and-deadlocks)
for timeout and transaction rollback semantics.

SHA-2 authentication accepts plaintext passwords only over TLS. Without TLS,
`sha256_password` and the full-authentication path of `caching_sha2_password`
require RSA-encrypted credentials; the same contract applies to COM_CHANGE_USER.
Empty-password credentials remain supported. TLS uses rustls; RSA private-key
operations use the vendored OpenSSL EVP backend, with OAEP-SHA1 preferred over
PKCS#1 v1.5 and implicit rejection of invalid legacy padding.

`WB_AUTH_RSA_PRIVATE_KEY` selects a PKCS#1 or PKCS#8 PEM key file;
`WB_AUTH_RSA_PRIVATE_KEY_INLINE` takes precedence and accepts the PEM text
directly. Without either setting, startup generates an ephemeral RSA-2048 key.
Configured RSA keys must be 2048–8192 bits. Invalid/non-RSA/weak keys or keys
requiring a passphrase fail startup without an interactive prompt. OpenSSL
must be 3.2 or newer and the selected provider must pass the implicit-rejection
self-check before listeners start. Keep private keys readable only by the
server account and distribute a trusted TLS certificate for remote use.

If `system/mysqld-auto.cnf` is corrupted, empty, or has an invalid version,
startup warns explicitly and forbids `SET PERSIST`, `SET PERSIST_ONLY`, and
`RESET PERSIST` from overwriting the original file. Preserve and repair the
original file first, then restart; modifying only the in-memory GLOBAL value
remains possible. Persistence names uniformly use the canonical name, and RESET
supports case and aliases.

On Windows, an open reader can block replacement of a configuration file.
If a sharing conflict prevents publication, close the reader and retry the
statement. A rejected replacement preserves the old configuration across
restart. If the server reports a recovery requirement, release the file and
restart before checking the effective settings.

`auto_increment_increment` and `auto_increment_offset` support GLOBAL/SESSION and
persistence, with a range of 1..65535, and affect real auto-increment value
allocation; when the offset is greater than the increment, allocation uses offset
1.

### MySQL variable aliases

Both spellings below are visible to `SHOW VARIABLES`, `SELECT @@` and
Performance Schema. A pair shares one value, default, privilege check and
configuration source. For writable settings, `SET PERSIST`, `SET PERSIST_ONLY`
and `RESET PERSIST` use the current name as the key. When loading an older
file containing both names, the newer timestamp wins. A tie favors the
current name.

| Current name | Legacy name | Effect |
| --- | --- | --- |
| `log_replica_updates` | `log_slave_updates` | Log applied MySQL events to the local binlog when enabled |
| `replica_exec_mode` | `slave_exec_mode` | Choose STRICT or IDEMPOTENT row execution |
| `replica_transaction_retries` | `slave_transaction_retries` | Set the retry count for transient apply errors |
| `source_verify_checksum` | `master_verify_checksum` | Compatibility value |
| `sync_source_info` | `sync_master_info` | Compatibility counter |
| `replica_net_timeout` | `slave_net_timeout` | Compatibility timeout in seconds |
| `rpl_stop_replica_timeout` | `rpl_stop_slave_timeout` | Compatibility timeout in seconds |
| `replica_load_tmpdir` | `slave_load_tmpdir` | Startup-only compatibility path |
| `max_delayed_threads` | `max_insert_delayed_threads` | Global and session compatibility value |

Compatibility values retain the configured settings without changing
replication transport timeouts, checksum enforcement, disk synchronization,
or worker scheduling. The unsigned counters `sync_source_info`,
`sync_relay_log` and `sync_relay_log_info` default to 10000 and accept
0 through 4294967295. Older persisted ON and OFF values load as 1 and 0.

### Parallel MySQL replication

Use `repl_apply_workers` in the startup file or `WB_REPL_APPLY_WORKERS`
to set the per-channel worker limit from 1 to 16. Use `SET GLOBAL wb_repl_apply_workers` for live changes. The default is 1. With
multiple workers, independent GTID row transactions can execute concurrently
and commit in source order. The read-only global variables `replica_parallel_workers`
and `slave_parallel_workers` report the configured limit.

```sql
SELECT @@GLOBAL.replica_parallel_workers;
SHOW RELAYLOG STATUS;
```

Check `Parallel_transactions` and `Max_parallel_width` during catch-up.
[Relay status](statement/replication/show-relaylog-events.md#relay-backlog)
also reports pending work. See [parallel apply](configuration-resources.md#parallel-apply)
for eligibility, resource limits and serial execution.

MySQL settings such as `replica_parallel_type`, `replica_checkpoint_group` and
`replica_checkpoint_period` retain their configured values for compatibility.
They do not select the scheduler or control checkpoint timing. These variables
and the worker limit cannot be changed with `SET PERSIST`.

### Connection Initialization SQL: init_connect

`init_connect` is a dynamic GLOBAL string, defaulting to the empty string
(disabled), and can be set at startup:

```ini
[wodenbase]
init_connect = "SET SESSION sql_select_limit=1000; SET @connected=1"
```

It can also be set with `--init-connect='SET @connected=1'` or
`WB_INIT_CONNECT`, with the existing precedence CLI > environment variable >
`[wodenbase]` > `[mysqld]`. Runtime support:

```sql
SET GLOBAL init_connect = 'SET @connected=1; SELECT @connected';
SHOW GLOBAL VARIABLES LIKE 'init_connect';
SET PERSIST init_connect = 'SET @connected=1';
SET GLOBAL init_connect = DEFAULT;
```

Changes affect only subsequent new connections and do not alter existing
sessions; `SET GLOBAL` / persistence follow the system variable administration
privilege requirements. `NULL`, the empty string, or GLOBAL `DEFAULT` clears the
runtime configuration; numeric or boolean assignment returns a type error. `SET
SESSION` and a scope-less `SET init_connect` return 1229.

Read it with `@@init_connect` or `@@global.init_connect`; explicit
`@@session.init_connect` / `@@local.init_connect` return 1238. `SHOW SESSION
VARIABLES` still displays the global value.

After a new connection completes authentication and the default database check,
the initialization SQL runs with the privileges of the logged-in user, without
requiring the client to enable multi-statement capability; the supported SQL
surface is the same as the ordinary wodenbase executor. Statements run sequentially,
result sets are fully consumed and then discarded, and session settings,
transactions, and SQL side effects are preserved. Accounts holding
`CONNECTION_ADMIN` (including activated roles) or `SUPER` privileges, as well as
accounts with expired passwords, skip execution.

Assignment does not validate the SQL in advance. During execution the process
list shows `Init Connect`. On failure the server logs the cause, rolls back
uncommitted work and releases session locks and cursors before waiting for
a command. Earlier committed changes remain visible. The first command
receives 1184 / 08S01 (`init_connect command failed`) and the connection
closes. The connection counts against its account limit until it closes.
Administrators can still log in to correct the configuration. `COM_RESET_CONNECTION`
and `COM_CHANGE_USER` do not rerun the initialization SQL.

See the [compatibility reference](mysql80-compatibility.md) for connection initialization semantics.

### Session Configuration and Persistence Boundaries

- `connect_timeout` controls the handshake deadline for new connections, and
  `SET GLOBAL connect_timeout=N` takes effect immediately for subsequent
  handshakes. `WB_HANDSHAKE_TIMEOUT` provides the startup initial value; `0`
  for the environment variable remains reserved for disabling the handshake
  timeout, and writes while refusing a connection still have a 10-second
  fallback deadline.
- Concurrent TLS connection bursts can require a longer handshake deadline.
  Some clients initialize their TLS context and load system CA certificates
  after sending the MySQL SSLRequest; contention during this work can delay
  their TLS ClientHello beyond the default 10 seconds. A server-side handshake
  timeout can therefore appear as an SSL unexpected EOF on the client. Look
  for `closed with error: TimedOut` in the server log and compare the elapsed
  handshake time with `connect_timeout`. Other network timeouts can produce
  the same log entry. For connection bursts that need more time, try
  `SET PERSIST connect_timeout=60`. This takes effect for new connections and
  survives restart. For a new data directory, the equivalent startup option is
  `handshake_timeout=60` in `[wodenbase]` (`WB_HANDSHAKE_TIMEOUT=60` in the
  environment). There is no `--handshake-timeout` CLI option. TLS remains enabled;
  the query execution path is unaffected.
- `SET PERSIST` applies the runtime value after the file write succeeds; a failed
  file write does not change the runtime configuration first. When the runtime
  application is rejected, the original persisted file is restored; if
  restoration also fails, both errors are reported.
- Read-only variables with no post-startup runtime backend (such as `log_bin`)
  cannot use `SET PERSIST_ONLY` and return an error immediately; use startup
  configuration instead. Dynamically settable GLOBAL variables still support
  `SET PERSIST_ONLY`.
- `sql_log_bin` supports the SESSION scope only; GLOBAL writes are explicitly
  rejected.
- During server shutdown, the drain wait timeout interrupts connections, but the
  final checkpoint must still wait for connection rollbacks and resource cleanup
  to finish, so a large rollback can push total shutdown time beyond the drain
  deadline.

### Per-Session Explicit Temporary Table Quota

`CREATE TEMPORARY TABLE` uses a dedicated per-session resource budget. The
following options set the initial defaults. Change them online using the
[corresponding GLOBAL variables](#dynamic-storage-and-service-limits).
Existing sessions retain their quotas and charges. Zero disables the
corresponding cap for new sessions.
Each connection is billed independently, renaming a temporary table does not
create new quota, and CTAS, LOAD DATA, and prepared writes use the same storage
allocation checks. Exceeding a limit returns 1114 and rolls back the failing
statement.

| Option | Environment variable | Default |
|---|---|---|
| `session_temp_table_limit` | `WB_SESSION_TEMP_TABLE_LIMIT` | 1024 tables |
| `session_temp_storage_limit_bytes` | `WB_SESSION_TEMP_STORAGE_LIMIT` | 1073741824 (1 GiB) |
| `session_temp_undo_limit_bytes` | `WB_SESSION_TEMP_UNDO_LIMIT` | 67108864 (64 MiB) |

The storage quota counts allocated heap, LOB, and B-tree page capacity (including
index pages still resident in the cache), plus the rollback snapshot copies of
ALTERs; ALTERs therefore need extra snapshot space. The quota is checked before
allocation/copy. DELETE and transaction rollback do not shrink existing files,
and allocated space can be reused; TRUNCATE, DROP, and normal session closure
release the corresponding capacity. When file cleanup fails, the charge for
undropped capacity is conservatively retained to avoid overstating what was
released. The undo quota is released over the lifetime of the records and their
readers' references rather than simply dropping to zero at COMMIT. These caps
apply jointly with the global buffer pool, the unified memory budget, and the
temporary spill disk budget.

`tmp_table_size` and `max_heap_table_size` do not serve as quotas for user
explicit temporary tables.

## WAL write buffer

See [WAL write buffer](configuration-resources.md#wal-write-buffer) for settings and behavior.

## Server-side file access

See [Server-side file access](configuration-operations.md#server-side-file-access) for settings and behavior.

## Backup Resource Budgets

See [Backup Resource Budgets](configuration-operations.md#backup-resource-budgets) for settings and behavior.

## External AI calls

See [External AI calls](configuration-services.md#external-ai-calls) for settings and behavior.

## HTTP SQL calls

See [HTTP SQL calls](configuration-services.md#http-sql-calls) for settings and behavior.

## Date name locales

See [date name locales](configuration-services.md#date-name-locales) for the
values of `lc_time_names` and their effect on date formatting.

## REST SQL listener

[REST SQL and MCP](configuration-services.md#rest-sql-listener) share listener
settings. Enable each interface independently with `rest_enabled` or `mcp_enabled`.

## Recycle Bin

See [Recycle Bin](configuration-operations.md#recycle-bin) for settings and behavior.


## Interface stability

This reference describes the source revision containing it. Release users should
read documentation from the matching tag; see [changing versions](changing-versions.md).

| Interface | Support boundary |
| --- | --- |
| Registered option-file and help options | Public startup input; see [generated registry](configuration-registry.md) |
| Registered writable GLOBAL sysvars | Public SQL/config input subject to variable scope and persistence metadata |
| Documented diagnostic switches | Troubleshooting tools that may change across releases and require a restart when process-scoped |
| Other source-only WB names | Internal implementation, benchmark or test controls; not a supported configuration contract |

Never infer product configuration from a grep of environment names. The registry
contains validators, not a promise of a dynamic SQL variable. Find defaults and
units in this reference and the subsystem guides; hardware-derived defaults depend
on effective memory/CPU. Inspect SHOW GLOBAL VARIABLES for registered SQL values.

## Configuration map

- [Connection reactors](#connection-reactors) and [TLS](#tls)
- [Startup names and validators](configuration-registry.md)
- [Resource settings](configuration-resources.md)
- [Operations and backup settings](configuration-operations.md)
- [AI HTTP and REST settings](configuration-services.md)
- [Precedence](#precedence-and-when-settings-take-effect) and [persistence](#system-variable-scope-and-persistence-protection)

## MySQL 8.0 expression compatibility

Set `mysql80_expression_compat=ON` in the startup configuration or use
`WB_MYSQL80_EXPRESSION_COMPAT=ON` before starting the server. The default is
OFF. The setting is process-wide and requires a restart. It changes the
following expression results to follow MySQL 8.0.46 on 64-bit platforms.

* `UNIX_TIMESTAMP(value)` returns zero beyond 3001-01-18 23:59:59 UTC (epoch second 32536771199). The default supports timestamps through year 9999.
* A JSON text cast converts integer tokens beyond signed and unsigned 64-bit range to double precision. This can round large integers. The default preserves the digits.
* An integer branch of a decimal conditional can display without fractional padding.
* In non-strict floating-point arithmetic, a VARCHAR field with exactly two unparsed bytes after its numeric prefix can convert without warning 1292. Literal and strict conversion diagnostics are unchanged.

The option does not change the storage format or rewrite existing rows. Keep
it consistent across nodes. Before switching, check generated columns,
expression indexes and materialized values for dependencies on these rules.

## Optional spatial libraries

Set server environment variables before startup. Use absolute paths to
trusted, platform-compatible shared libraries installed by the administrator.
Keep the same versions and projection grids on replicas and after failover.
Restart the server to pick up changes. SQL cannot select library paths.

| Variable | Purpose |
| --- | --- |
| `WB_GEOS_LIBRARY` | GEOS C library with the reentrant MakeValid API, for example `/usr/lib/x86_64-linux-gnu/libgeos_c.so.1`. Enables repair, unary and grouped unions, polygon subdivision and GEOS planar overlays. Additional operations such as nearest points, line merging, precision overlays, precision unary union, offset curves, polygon hulls, full buffer coverage, geometry cleaning, flagged validation, structure repair diagnostic details, noding, splitting, coverage analysis, triangulation, Voronoi diagrams, concave hulls, minimum clearance, maximum inscribed and largest empty circles, shared paths, normalization, DBSCAN and vector tile clipping load their own reentrant symbols on demand. For the full set of these APIs use a build with the corresponding GEOS 3.15 C symbols. Missing symbols affect only the corresponding calls. |
| `WB_PROJ_LIBRARY` | PROJ library with CRS normalization and generic transformation APIs, for example `/usr/lib/x86_64-linux-gnu/libproj.so`. Enables additional registered EPSG conversions. Text CRS and explicit pipeline functions also require the PROJ 7 or later network control and coordinate operation APIs. |
| `PROJ_DATA` | Matching PROJ data directory containing `proj.db` and any required local grids. |

Text CRS and pipeline calls use a private PROJ context with networking
disabled. Install required grids locally. SQL accepts PROJ parameter tokens,
CRS identifiers and operation URNs. Grid references must use local names.
Paths, URLs, init files and external model definitions are unsupported.
Each definition is limited to 16 KiB, 1,024 tokens and 128 pipeline steps.

Identity transforms, EPSG:4326 to/from EPSG:3857, built-in planar operations
and WGS84 measurements work without these libraries. Missing dependencies
raise errors when required. Native calls are synchronous. Cancellation is
checked at operation boundaries. The server charges estimated workspace,
but native libraries manage their own internal allocations.
