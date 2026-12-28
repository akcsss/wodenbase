# wodenbase 1.2.0

Released on December 27, 2026. See the
[official release](https://github.com/yzsind/wodenbase/releases/tag/v1.2.0)
for downloads. The `v1.2.0` tag identifies the original release source. The
corrected packages record their later packaging source revision in the build
information; the published tag is unchanged.

These notes cover changes after
[1.1.5](release-notes-1.1.5.md) through source revision `4f5136f4`, plus
the 1.2.0 product version update. The server and bundled CLI report **1.2.0**;
the MySQL compatibility baseline remains **8.0.46**.

This update adds dictionary-based Chinese FULLTEXT search, expands spatial
SQL and indexed GIS execution, and introduces an independent migration client
for parallel transfers, comparison and repair. It also improves streaming
queries, window evaluation, Zone Map maintenance, storage writes and memory
reclamation, with fixes for crash recovery and historical reads.

**Before upgrading**, review [upgrade and rollback checks](#moving-from-115-to-120).
The global physical format registry is unchanged from 1.1.5. New Jieba indexes
have their own tokenizer and dictionary versions, which older binaries must
support before they can use those indexes.

## Downloads

| Platform | GitHub | China download acceleration |
| --- | --- | --- |
| macOS Apple Silicon | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/wodenbase-1.2.0-macos-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/wodenbase-1.2.0-macos-arm64.tar.gz) |
| Linux x86_64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/wodenbase-1.2.0-linux-x86_64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/wodenbase-1.2.0-linux-x86_64.tar.gz) |
| Linux ARM64 (glibc 2.17+) | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/wodenbase-1.2.0-linux-arm64.tar.gz) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/wodenbase-1.2.0-linux-arm64.tar.gz) |
| Windows x64 | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/wodenbase-1.2.0-windows-x86_64.zip) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/wodenbase-1.2.0-windows-x86_64.zip) |
| Build information | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/wodenbase-1.2.0-build-info.json) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/wodenbase-1.2.0-build-info.json) |
| SHA-256 checksums | [Download](https://github.com/yzsind/wodenbase/releases/download/v1.2.0/SHA256SUMS) | [Download](https://yzsind-mydb.oss-cn-hangzhou.aliyuncs.com/release/v1.2.0/SHA256SUMS) |

Verify the selected archive against `SHA256SUMS` before extracting it.

## New features

### Chinese FULLTEXT search and versioned dictionaries

- **Native Jieba parser.** `WITH PARSER jieba` adds Chinese dictionary
  segmentation with a pinned, embedded dictionary. It integrates with BM25,
  BM25F, natural-language and Boolean search, token inspection, highlighting
  and query expansion. Phrase, proximity and mixed-code prefix checks verify
  the visible document rather than treating overlapping subwords as adjacent
  independent words.
- **Search policy per index.** The default `query_mode='search'` includes
  dictionary subwords in query terms. `query_mode='primary'` keeps primary
  words for more selective searches. Both use the same expanded index terms.
  Primary mode can lose matches where a document separates a compound name;
  natural-language multi-term queries still use union semantics. Store exact
  identifiers separately and use equality when identity matters.
- **Domain and user dictionaries.** An index can choose `default` or
  `industrial`, with a bounded list of custom Han words and frequencies.
  Dictionary fingerprints pin the definition used by indexing, DML, queries,
  diagnostics and recovery. `SHOW CREATE TABLE` exposes the active definition;
  `INNODB_FT_CONFIG` exposes its version and up to four previous revisions.
- **Online dictionary replacement.** `ALTER TABLE ... ALTER INDEX ... REBUILD
  WITH (...)` builds a replacement while capturing concurrent DML. Publication
  replaces the posting tree and scoring-counter identity together. A retained
  dictionary version can be rebuilt against current rows. `LOCK=NONE` permits
  DML during backfill but still needs short metadata barriers. Both dictionary
  revisions and index generations need memory and disk headroom.
- **Local dictionary helper.** `scripts/jieba_dictionary.py` converts a UTF-8
  word list into reviewable SQL. The server receives the definition through
  SQL and does not open a client-supplied file path.

See [Jieba segmentation](fulltext-search.md#jieba-chinese-segmentation),
[dictionary lifecycle](fulltext-search.md#jieba-dictionaries-and-online-rebuilds)
and [rollback requirements](changing-versions.md#jieba-fulltext-indexes).

### Spatial SQL, interchange and analysis

Spatial extensions operate on supported **XY geometries**. Function-specific
rules govern SRIDs, dimensions, empty inputs, precision and optional libraries.
They do not establish full PostGIS compatibility.

| Area | Added or expanded capabilities |
| --- | --- |
| Coordinate editing and precision | Translation, scale, affine transforms, rotation, point and line editing, snapping, precision reduction, smoothing, coordinate quantization and small-part filtering |
| Topology and shape analysis | Geometry validation and repair, unions and overlays, polygon subdivision, polygonization, triangulation, Voronoi diagrams, concave hulls, clearance and bounding-circle analysis |
| Aggregates and windows | `ST_UnionAgg`, `ST_MemUnion`, binary and aggregate `ST_MakeLine`, grouped/window `ST_Collect`, clustering, coverage analysis and minimum-spanning-tree operations |
| WGS84 measurements | Spherical and spheroidal distances, radius predicates, length, area, perimeter and related geographic extensions with their documented input limits |
| Interchange | EWKT/EWKB, encoded polylines, TWKB, Geobuf, FlatGeobuf layers and table expansion, GML/KML geometry fragments, SVG and other supported serializers |
| Maps and coordinate systems | MVT geometry preparation and layer aggregation, square/hexagonal grids, BOX text utilities, exact/estimated extents, additional CRS transforms and explicit PROJ pipelines |

GEOS enables the native topology operations that require it. PROJ enables
additional transforms; configure trusted libraries and local grids before
startup. Required missing symbols or dependencies return errors. Built-in
planar operations, WGS84 measurements and the built-in 4326/3857 transforms
remain available without those optional libraries. General geographic
`ST_Distance`, `ST_Area` and `ST_Length` retain their documented limits;
use the explicit geographic extensions where supported.

See the [spatial function guide](function/spatial/README.md),
[spatial indexes](spatial-indexes.md) and
[optional library configuration](configuration.md#optional-spatial-libraries).

### Parallel migration, live comparison and repair

The independent [`wodenbase_replication` client](../clients/wodenbase_replication/README.md)
adds offline transfer workflows over the MySQL protocol. The corrected 1.2.0
packages include this client on all four platforms. Source builds use the
independent manifest in `clients/wodenbase_replication`.

- **File-based transfers.** Parallel `dump` and `load` move selected databases
  between MySQL and wodenbase. The client handles typed values, object creation
  settings, dependency ordering and post-load verification. Native vectors
  and sequences require a wodenbase destination. Review the client guide for
  supported formats, object types and target-specific restrictions.
- **Direct copy.** `copy` streams MySQL rows to a fresh wodenbase destination
  through bounded queues and `LOAD DATA LOCAL INFILE`, with batched INSERT
  where needed. It writes no client-side data dump. It verifies row counts,
  content and definitions before reporting success. A failed copy can leave
  committed objects and has no resume file.
- **Live comparison.** Read-only `diff` compares base tables without a saved
  dump. It uses parallel table/range digests where eligible, then reads unequal
  ranges to report missing, extra and modified rows. Full SELECT and client
  hashing cover unsupported digest projections. Tables without a shared
  non-null unique identity use multiset comparison.
- **Controlled repair.** `repair` can preview or apply MySQL-authoritative
  row differences to wodenbase, including deleting target-only rows. The
  default uses one transaction and validates affected rows before commit.
  Optional `--parallel` uses independently committed workers; interrupted
  commit can leave a partial repair. Large reports and row images can spill
  to temporary files. Run a fresh `diff` after repair.
- **Server-side logical digests.** `CHECKSUM TABLE ... WB_DIGEST_V1`, including
  range buckets, computes order-independent row counts and XXH3-128 sums over
  a protected read view. Eligible heaps use parallel scans. This is a
  non-cryptographic consistency check, not an authentication mechanism, and
  does not change the existing default/QUICK/EXTENDED checksum contract.

These workflows require quiescent source and target data through verification
and cutover. Parallel connections do not share a cross-server snapshot.
They do not replay the binlog or replace the built-in ROW/FULL replication
receiver. See [migration planning](mysql-migration.md) and
[logical digest limits](statement/admin/checksum-table.md).

## Performance enhancements

### Streaming and analytical queries

- **Lateral JSON_TABLE.** Eligible deterministic INNER/CROSS/LEFT lateral
  joins expand documents on demand. Safe driving-table filters can run before
  expansion. Unordered `UNION ALL` can defer later scan producers until needed.
  Blocking operators and unsupported projections retain materialization.
  See [streaming results](json-table.md#streaming-results).
- **Window evaluation.** Computed ordering keys are evaluated once per input
  row within a window and reused for ranking and frame boundaries. Eligible
  moving COUNT, SUM and AVG frames reuse cached arguments. Deterministic
  windows can share ordering work; DISTINCT, exclusions and nonmonotone bounds
  retain the general evaluator.
- **Window spooling.** General batch windows can spool input under a soft
  memory limit. Multiple groups can share one replay of eligible fixed-width
  projections. Output slots, variable-length values and complete projected
  partitions still require memory. `EXPLAIN ANALYZE` reports actual window
  writes through `window_spill_bytes`.
- **Planning and aggregation.** Nonrecursive CTE estimates retain complete
  projected unique/grouping keys. Safe redundant grouping expressions and
  unnecessary final sorts can be removed after binding. Parallel covering
  aggregation merges repeated prefix groups and validates index sweeps before
  publishing aggregate results.

See [optimizer and execution operators](optimizer-and-operators.md).

### Spatial reads, joins and writes

- **Indexed joins and radius searches.** Eligible spatial nested-loop joins
  probe an R-tree using the driving row's geometry and radius. Batched inner
  joins group candidate heap reads by page and reuse the probe for exact
  checks. WGS84 radius paths account conservatively for curved edges,
  wrapped longitudes and polar regions, then recheck visible geometries.
- **Nearest neighbors.** Planar minimum/maximum-distance and supported WGS84
  KNN searches use conservative bounds and exact final scoring. Eligible TopK
  paths retain winning rows and reuse their distances, including across
  partitions, reducing repeat heap reads and evaluation. Ties remain eligible
  for secondary ordering; use a unique tie-breaker for reproducible pages.
- **Batch and protocol overhead.** Eligible point edits, range predicates,
  geodesic checks and geometry sorting reuse decoded inputs or buffers.
  Streamed prepared results can encode supported geometry/binary/numeric
  columns directly from batches. MVT aggregation encodes incoming features
  and merges partial dictionaries without a JSON intermediate.
- **R-tree maintenance.** Leaf edits batch updates/deletes, split selection
  reduces overlapping or elongated covers, and unchanged resident page images
  can reuse successful structural checks. A governed optional row locator
  accelerates repeated maintenance. Rollback, MVCC checks and WAL-before-data
  ordering remain part of the write path.

See [spatial access paths](spatial-indexes.md) for eligibility and diagnostics.

### Storage, Zone Maps and memory

- **Heap space after restart.** Inserts incrementally rediscover slots already
  reclaimed by purge. Batches coalesce reads and can inspect cold full-page
  ranges without filling the buffer pool. The search is bounded and can still
  extend the heap. It does not shrink the physical file.
- **B-tree leaf utilization.** Local append patterns influence split position;
  eligible interior inserts reuse sparse resident siblings before allocating
  another page. `WB_INDEX_FILLFACTOR=50` selects the previous balanced policy
  and bypasses insertion-time redistribution. Existing pages need no rebuild.
- **Batched row mutation.** Locked current reads can reuse verified direct-row
  layouts. With transaction WAL buffering, eligible fixed-size updates and
  inline deletes on one heap page share a latch while retaining per-row undo,
  redo identity and savepoint behavior.
- **Zone Map probes and rebuilds.** Long exact integer IN sets can use reverse
  fingerprint intersection; eligible runtime join keys can produce several
  narrower intervals. Partition cost samples redistribute unused observations.
  Full rebuild scanning and encoding can overlap, and eligible repeated full
  ANALYZE scans can supply the rebuild's typed batch. Coverage publication
  still validates mutations and the complete heap state.
- **Zone Map operations.** Metadata inspection batches adjacent zones and
  avoids unused buffer-pool enumeration. Optimizer traces explain candidate
  rejection or cost decisions. A fully checked no-op maintenance retry clears
  the active error while retaining error history.
- **Cache admission and reclamation.** DML/batch plans share payload
  reservations, active readers remain charged after eviction, and bounded
  cold-entry sampling avoids destructive eviction when admission cannot
  succeed. Under pressure, execution can continue uncached. Projection-cache
  limits follow pool reductions, and segmented spill files can retire when
  their readers release them.
- **Allocator and rebuild stalls.** macOS mimalloc builds use a smaller default
  arena object limit for large transient allocations, with an environment
  override. Spatial cleanup can request an idle sweep. Online FULLTEXT
  statistics construction bounds private counter transactions to reduce long
  lock-cleanup stalls during concurrent writes.

See [resource controls](configuration-resources.md),
[B-tree splits](configuration.md#btree-leaf-splits),
[heap and undo behavior](mvcc-and-locking.md) and [Zone Maps](zone-maps.md).

### Performance evidence

These are changes to eligible execution paths, not a claim of uniform
database-wide speedup over 1.1.5. No new end-to-end 1.2.0-versus-1.1.5
benchmark is attached to these notes.

The [Chinese search report](chinese-search-benchmark.md) and
[dictionary/rebuild report](jieba-dictionary-benchmark.md) identify their
source revisions, release build settings, synthetic data, hardware and
precision/recall tradeoffs. The
[100-million-row migration report](../clients/wodenbase_replication/BENCHMARK.md)
uses a server reporting **1.1.5**, build `20261225`; its client throughput
comparisons are not measurements of the 1.2.0 server. Preserve those reports'
original versions and limits when using their results.

## Correctness, recovery and compatibility

- **Concurrent heap extension.** New pages are latched before becoming visible
  to tail inserters, preventing a competing page image from overwriting a
  committed row.
- **Cross-leaf B-tree updates.** Both leaf images are prepared under ordered
  locks before publication. Recovery checks suspect redistribution separators
  against subtree minima and rebuilds a fenced index from the heap before
  it can miss moved entries.
- **FULLTEXT startup recovery.** A torn, rebuildable posting generation can be
  reconstructed from a verified heap. File-create replay verifies complete
  images and handles verified superseded generations. Unsupported formats,
  fences and explicit persistent-corruption evidence remain enforced.
- **Already-applied redo.** Heap/index changes that already require logging
  can use the bounded critical memory and disk admission path. A fallback
  that has not mutated storage still uses ordinary admission.
- **Undo and historical reads.** Volatile temporary undo has a separate
  identity space. Logical transaction-byte accounting agrees before append,
  after publication and after restart. Cold cleanup remains retryable on read
  or admission failure; detached segments stay charged and compensation
  markers remain protected until deletion and directory sync complete.
  Historical scans avoid duplicate version reconstruction. Undo warnings and
  diagnostics distinguish resource pressure, busy samples and purge failures.
- **SQL rewrites and warnings.** Constant propagation respects comparison
  domains and collation. Grouping simplification validates bindings and
  intermediate arithmetic ranges. Zone Map pruning preserves NULL,
  short-circuit, zero-date warning and residual-expression behavior.
- **Spatial results.** Fixes cover binary metadata after grouping, malformed
  internal WKB validation before SRS lookup, spatial predicate semantics,
  coordinate order, empty inputs and snapshot-aware R-tree recovery.
- **Creation settings and character sets.** Views, routines, triggers and
  events preserve applicable creation-time character/collation context and
  restore the caller's settings. Join-view UPDATE can read scalar projections
  while writing supported direct base columns. Shift-JIS punctuation mappings
  and CP932 private-use character round trips are corrected. Existing text
  rows are not rewritten.
- **Cache diagnostics and flushes.** `WB_CACHES` distinguishes resident and
  nonresident reservations, counter scope and admission outcomes. Repeated
  concurrent SQL-cache flushes can return `ER_NEED_REPREPARE` (1615), including
  for text queries, after eight failed validity checks during admission.

See [MySQL compatibility](mysql80-compatibility.md),
[character sets](character-sets.md), [undo diagnostics](mvcc-and-locking.md#undo-admission-and-diagnostics)
and [SQL cache flushing](statement/admin/alter-system-flush-sql-cache.md).

## Moving from 1.1.5 to 1.2.0

The [format registry](storage-format-versions.md) matches 1.1.5, including
catalog **80**, WAL **45**, collation-key semantics **7**, B-tree file/page
**27/18**, heap/MVCC row **15/9**, spatial R-tree page **2**, undo binary **15**,
backup bundle **4** and native replication protocol **5**. This release does
not introduce a global physical-format conversion.

1. **Rehearse and preserve rollback.** Complete pending DDL/recovery, verify a
   full backup, and keep the original binary, configuration, keys and stopped
   data copy. Test reopen, representative reads/writes, rollback, crash
   recovery, backup/restore and replicas on an isolated copy before cutover.
   Earlier versions retain their [existing upgrade checks](changing-versions.md).
2. **Plan Jieba compatibility.** A 1.1.5 binary does not implement this parser.
   Dictionary-enabled indexes persist versioned definitions; resetting the
   active dictionary also retains history. Use compatible builds on physical
   replicas and restore targets. Before a downgrade, remove incompatible
   indexes with the newer binary and verify a clean reopen on a copy, or
   transfer schema/data logically and recreate supported indexes.
3. **Provision optional libraries and resources.** Install matching trusted
   GEOS/PROJ libraries and local projection grids where needed. Allow space for
   both online FULLTEXT generations and dictionary revisions. Account for
   window/projection spill and migration repair temporary files.
4. **Revalidate SQL and clients.** Check window results, spatial coordinates
   and result descriptors, stored-object collation, Shift-JIS/CP932 transfers
   and warning handling. A streaming JSON_TABLE/UNION ALL error can arrive
   after earlier rows: clients must read through completion and discard a
   failed statement's partial result.
5. **Check persisted expressions.** If stored generated values, expression or
   partial indexes, or partition expressions use affected spatial or text
   behavior, compare them with fresh evaluation on the rehearsal copy and run
   `CHECK TABLE ... EXTENDED`. A matching format version does not recompute
   stored values. Rebuild affected objects or use logical transfer if needed,
   checking unique keys before accepting writes.
6. **Review migration and repair.** Keep both endpoints quiescent, use a fresh
   target for direct copy, and retain the original source through verification.
   File-based transfer uses client manifest version **3**; re-export earlier
   development dumps instead of assuming compatibility. Review repair deletes
   with `--dry-run`; optional parallel commits require a reconciliation plan
   after interruption. This client manifest is separate from the server's
   backup and storage formats.

After accepting writes, rollback requires a verified backup and a separately
validated data reconciliation plan. Restoring an old binary alone does not
reverse new index definitions or SQL semantic changes.

## Validation and distribution

All four platform packages use two-pass profile-guided optimization (PGO) for
the server, CLI, backup launcher, migration client and their Rust dependencies.
Builds use the pinned Rust 1.95.0 toolchain and the existing release profile. Training runs an
isolated general SQL application covering TLS, typed values, joins, aggregation,
NULLs, commits, rollbacks and backup commands. Migration training additionally
exports, loads and verifies CSV, SQL and Parquet, exercises INSERT fallback, and
checks corrupt-input rejection before DDL. Copy/diff/repair are outside the PGO
training workload.

Each archive contains one top-level directory with `wodenbase`,
`wodenbase-cli`, `wodenbase-backup`, `wodenbase_replication`, a runtime README and
license materials.
Linux archives include the systemd installer; Windows includes the native
service installer. The original 1.2.0 archives omitted the migration executable;
the packaging correction replaces all four archives and updates checksums and
build information without moving the published `v1.2.0` source tag. Build
information identifies the correction source revision and completed validation.

Linux x86_64 and ARM64 packages are built on the designated Ubuntu x86_64
server for glibc 2.17 or newer. ARM64 training and runtime verification use
QEMU user-mode emulation; this does not establish native ARM hardware
performance. macOS ARM64 and Windows x64 packages use native platform builds.

Build information records the exact source revision and fingerprint, compiler,
PGO profile and training, executable hashes, archive contents, source regression
and package validation. Package checks cover extracted file hashes, versions,
TLS, SQL types, transaction rollback, online indexes, crash recovery and
physical backup/restore, and migration dump/load/verify roundtrips in all three
formats. Linux validation also includes ELF ABI inspection and
isolated glibc 2.17 runtime checks. Cross-version acceptance uses the published
1.1.5 binary and the packaged 1.2.0 binary.

GitHub and the OSS China acceleration links provide identical files. Refer to
the downloadable build information for completed checks and their execution
scope; historical release validation does not qualify a new binary.
