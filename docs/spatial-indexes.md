# Spatial indexes

A SPATIAL index is a persistent, page-backed R-tree over geometry minimum bounding
rectangles (MBRs). It is stored in an independent `.rtree` object file. There is no
secondary MBR B-tree and no in-memory tree to rebuild after restart.

```sql
CREATE TABLE places (
    id BIGINT PRIMARY KEY,
    location POINT NOT NULL SRID 0,
    SPATIAL KEY location_idx (location)
);
INSERT INTO places VALUES (1, ST_GeomFromText('POINT(5 5)', 0));
EXPLAIN SELECT id FROM places
WHERE MBRIntersects(location,
    ST_GeomFromText('POLYGON((0 0,10 0,10 10,0 10,0 0))', 0));
```

A spatial index requires one non-null geometry column. Unique, expression, prefix,
and descending spatial key parts are rejected. Ordinary nonunique geometry keys
also create SPATIAL indexes; primary and unique geometry keys retain byte-equality
B-tree semantics. An explicit column SRID is required
for spatial range access. `CREATE SPATIAL INDEX` and `ALTER TABLE ... ADD SPATIAL INDEX`
both use the existing index DDL lifecycle; unsupported online lock modes return errors.

SPATIAL indexes support [partial membership](partial-indexes.md) through a
trailing `WHERE` predicate. The query must imply that predicate before the
optimizer uses the tree; spatial candidate and residual checks still apply.

## Porting two-dimensional PostGIS queries

For a planar column with a fixed SRID, use the following forms. Keep
the indexed column bare and put constant edits on the probe. The two
queries below use the `places` table defined above.

```sql
SELECT id FROM places
WHERE MBRIntersects(location, ST_Expand(ST_MakePoint(5, 5), 2));

SELECT id FROM places
ORDER BY ST_Distance(location, ST_Translate(ST_MakePoint(3, 5), 2, 0)), id
LIMIT 10;
```

- Replace a geometry `&&` comparison with `MBRIntersects`. In wodenbase
  `&&` is logical AND and can silently produce a different result.
  For exact intersection use `ST_Intersects`.
- Replace planar geometry `ORDER BY location <-> probe` with
  `ORDER BY ST_Distance(location, probe)`. Add a unique secondary key
  for reproducible ties. The vector distance operator has different
  operand types. Inspect `EXPLAIN ANALYZE FORMAT=TREE` for the actual
  work performed. A small table can use a scan.
- Transfer supported XY geometries with [ST_AsEWKB](function/spatial/st_asewkb.md)
  and [ST_GeomFromEWKB](function/spatial/st_geomfromewkb.md). Check
  dimensions, SRIDs, empty geometries and nullability before loading.
  For WGS84 longitude-first text, use
  `ST_GeomFromText('POINT(120 30)', 4326, 'axis-order=long-lat')`.
  A geographic SRID requires a separate choice of distance metric.
  See [WGS84 searches](#wgs84-radius-searches) before porting geography
  queries. Spherical and ellipsoidal order can differ.

## Queries and transactions

The optimizer recognizes supported MBR and exact spatial predicates over an indexed
column and a constant or execution-time geometry. The R-tree returns candidates;
MVCC heap reads and the complete WHERE predicate determine the result. Prepared probes
are rebound on each execution. For eligible AND predicates the optimizer
compares constant windows using the root and up to four additional pages per estimate. It keeps one window
and rechecks the predicates because one geometry can span disjoint windows.
Empty geometries use an origin key, so exact equality still requires a
residual check. Invalid geometry bytes and unresolved SRIDs fail key creation. Geometry arguments and column assignments accept
validated internal SRID+WKB bytes carried as a binary or character parameter;
UTF-8 validity does not change geometry decoding. MBR overlaps also handles
degenerate boxes (lines), while boundary-only touches remain distinct. Partition pruning selects the physical indexes to probe,
and each candidate retains its partition identity during heap access. A single
deterministic spatial predicate can use vectorized batches. The executor
binds the exact probe per scan, sorts and deduplicates candidate row IDs per
partition, and rechecks visible geometries after page-ordered heap reads.
An independent range scan can skip decoding unreferenced payload columns.
It keeps the columns required by the exact filter and by later operators.
When sorting a dense batch that carries geometry values, the vectorized
executor can retain the geometry buffers and sort row positions with the
keys. It gathers values for output or spill, preserving the input order of
equal keys within each stable sort.

For a small estimated result, an independent planar POINT range scan
with bounded output columns can return rows directly from the native
batch graph. The executor first checks that the entire candidate set fits
the work limit. It still reads visible heap rows, verifies the spatial
predicate and applies SQL ordering. If navigation exceeds the limit or
visibility repairs may be needed, the executor discards the probe and
opens the normal stream with the same read view. This optimization adds
no implicit LIMIT.

Additional filters and small streaming row goals use the cursor path, allowing
an eligible LIMIT to stop navigation early. Use ORDER BY for a defined order.

For streamed prepared statements, the MySQL protocol can encode geometry,
binary and compatible numeric columns directly from a result batch. This
avoids copying each geometry into a separate row value. Other projections
use the standard row encoder. Spatial text readers such as ST_AsText retain
the same result metadata when a small LIMIT allows direct execution.

A memory-governed row locator accelerates repeated-MBR maintenance; it is
derived from persistent pages and is optional under memory pressure. Only
a complete locator is published. Physical replay invalidates cached locations.

Inserts, updates, deletes, and rollback maintain the tree as part of ordinary row
mutation. Old-key visibility repair and historical index entries preserve snapshot
reads when geometry positions change. Spatial indexing preserves the SQL function
semantics and does not add geographic projection.

## Planar distance searches

For a NOT NULL column with a fixed planar SRID, a full spatial index can serve
[`ST_DWithin`](function/spatial/st_dwithin.md) and upper bounds on
two-argument `ST_Distance` or [`ST_MaxDistance`](function/spatial/st_maxdistance.md). Both the indexed column and the constant or
bound probe can use any geometry subtype in the same planar SRS.

```sql
ANALYZE TABLE places;
EXPLAIN SELECT id FROM places
WHERE ST_DWithin(location, ST_GeomFromText('LINESTRING(2 4,8 4)'), 1);
EXPLAIN SELECT id FROM places
WHERE ST_Distance(location, POINT(5, 5)) <= 2;
EXPLAIN SELECT id FROM places
ORDER BY ST_Distance(location, POINT(5, 5)), id LIMIT 10;
```

A distance probe can use signed coordinates, [ST_MakePoint](function/spatial/st_makepoint.md),
the two-argument SRID setters, ST_MakeEnvelope or [ST_Expand](function/spatial/st_expand.md)
with constant or bound inputs. Use MBRIntersects for a rectangular filter.
The corners of the rectangle can be farther from its center than the radius.
For planar point candidates, a batched MBR scan can reuse the probe envelope
and compare it with each visible point. The stored index key alone does not
establish a match.

For a long LineString or MultiLineString probe, batched minimum-distance
filters and KNN scans can reuse bounds for groups of consecutive segments.
A group is skipped only when its lower bound exceeds the distance cutoff.
Remaining segments use the ordinary point-to-segment distance calculation.
Separate components never acquire a connecting segment. Short lines,
unsupported coordinate scales and non-point candidates retain the general
distance calculation. These bounds exist only during query execution.

```sql
SELECT id FROM places
WHERE MBRIntersects(location, ST_Expand(ST_MakePoint(-4, 2), 8, 3));
SELECT id FROM places
ORDER BY ST_Distance(location, ST_SetSRID(ST_MakePoint(-4, 2), 0)), id
LIMIT 10;
```

- A standalone or leading `ST_DWithin` predicate or distance upper bound
  (`<` or `<=`, including reversed comparisons) can use a constant or bound
  numeric radius. The executor expands the probe envelope in all directions,
  rounds outward and checks exact distances for visible candidates. Both operand orders are supported. A large window
  can make a sequential scan cheaper. When a binary spatial predicate
  drives the scan and a distance bound on the same column is its only
  additional conjunct, the batch executor can decode each candidate once
  for both checks. The two predicates may match different components.
- An ascending distance order around a nonempty geometry with a small LIMIT on an analyzed
  table can use best-first R-tree nearest-neighbor search.
  The traversal prioritizes the minimum possible distance to each envelope.
  This is a lower bound for both minimum and maximum distance. For
  `ST_MaxDistance`, the final rank uses the farthest vertex pair.
  The maximum-distance radius window intersects the expanded intervals
  of the probe vertices. Its KNN bound uses both ends of each axis,
  allowing the X and Y extrema to occur at different vertices.
  EXPLAIN FORMAT=TREE marks this KNN order with `[maximum]`.
  The cursor orders leaf candidates in short runs as needed. Before
  returning each candidate, it compares the next lower bound in the run
  with the queue of unopened pages and competing entries. A newly read
  page can contribute closer rows even while a run is being consumed.
  Filters, visibility checks and distance ties can require further runs.
  The initial batch size does not limit the number of eligible rows.
  Once K distinct visible rows have been scored (K is `LIMIT + OFFSET`),
  the Kth exact distance sets a decreasing upper bound. Only lower bounds
  strictly above it may be pruned. Empty geometries sort first as NULL,
  including when the origin is far from the query geometry. For a simple
  non-null signed integer secondary column the executor can break ties
  during ranking. When these keys cover the entire order, TopK emits
  the retained visible rows in exact distance order without reading the
  winners again or evaluating the distance a second time for sorting.
  The ranked result can keep point bytes inline, including the SRID.
  The vectorized path copies these bytes directly into the output batch.
  Each local search tracks visited rows by heap page and groups of 64
  slots. This makes duplicate checks exact even when multiple versions
  of the same row contribute index entries. Sparse rows on many pages
  can require more tracking memory than a clustered set of the same size.
  An independent expression in the SELECT list can still require evaluation.
  For other ordering suffixes, all rows tied on the evaluated key prefix
  reach the normal SQL sort. Use a unique secondary key for deterministic ties.
  This path requires one table, simple projections, and a full spatial
  index. Projections can include single-argument WKT, WKB, EWKT, EWKB,
  hex EWKB, type, SRID, dimension, point count, collection and emptiness
  readers on the indexed column. ST_X and ST_Y require a declared POINT
  column. ST_Longitude and ST_Latitude additionally require SRID 4326.
  Options, setters and readers on other expressions retain the general
  path so projection errors and warnings remain visible.
  Eligible integer comparisons combined with AND can be tested
  before ranking. A range over an indexed column on a nonpartitioned
  table can retain its B-tree path. A forced spatial index can also
  serve a range without an equality. For planar point columns with a
  single integer equality, the optimizer can use column statistics to
  estimate how many rows must be visited to satisfy LIMIT plus OFFSET.
  A selective condition can favor filtering a scan before sorting by
  distance. Near this crossover, a fixed query point inside several
  partition root envelopes can raise the estimated cost of repeated local
  searches. The optimizer samples at most eight roots for this estimate.
  FORCE INDEX on the spatial index bypasses this selectivity estimate.
  The other eligibility and runtime checks still apply.
  For eligible integer filters the heap reader can decode the filter
  columns first, then fetch the geometry and other projected values for
  matching rows from the same read view.
  On partitioned tables each local search retains its physical partition
  ID. As soon as K visible rows pass the filter, the Kth exact distance
  bounds the remaining searches.
  Only strictly larger distances can be excluded by this shared bound.
  Equal distances remain eligible for secondary ordering, even when the
  boundary is zero. The executor binds the probe once and uses the distance lower
  bound of each local root cover to select a starting partition. Sampling
  for this visit order stops at the first zero bound.
  Every selected partition still gets its own snapshot-aware search.
  When the distance and optional integer tie key represent the complete
  order, the search can share one bounded set of ranked rows across the
  selected partitions. It keeps projected values from the same snapshot
  and applies eligible filters before admitting a row.
  For overlapping planar point partitions with a filter, the executor
  can read a bounded prefix from each tree first. It uses the lower
  bound of the next unprocessed entry to decide which trees to revisit.
  It closes the cursor before switching trees and tracks visited row IDs
  to avoid fetching the same row twice. A second descent can therefore
  increase the number of index entries examined without increasing heap
  reads. Prefix sizes depend on estimated selectivity. When sampled
  partition envelopes suggest very different point densities, or their
  areas cannot be estimated, the search keeps the single walk per tree.
  Only exact distances of qualifying rows establish the cutoff.
  Additional ordering columns still require a final TopK over the local
  prefixes and ties.
  A failed local search falls back before publishing partial results.
  A LATERAL subquery can bind the probe from a geometry in the outer row.
  KNN checks rows with outstanding old keys against the read view before
  pruning by distance. The registration budget per local index is one
  sixteenth of the estimated row count, bounded between 64 and 4096.
  These candidates count toward the search budget. An unsafe read view,
  a change in the tracked repair version during the search, more registrations
  or excessive candidate work can cause a fallback to a complete scan.
- `EXPLAIN` identifies these access paths with `Distance radius` and
  `R-tree KNN`. Eligibility is checked again at execution
  for bound operands. Geographic SRS, distances with an explicit unit,
  and unsupported query shapes retain normal SQL evaluation
  and diagnostics. These paths do not require a new index format.

## WGS84 radius searches

A full spatial index on a NOT NULL geometry column with explicit SRID 4326
can service [ST_IntersectsSpheroid](function/spatial/st_intersectsspheroid.md),
[ST_DWithinSpheroid](function/spatial/st_dwithinspheroid.md),
upper bounds on two-argument [ST_DistanceSpheroid](function/spatial/st_distancespheroid.md)
or two-argument [ST_DistanceSphere](function/spatial/st_distancesphere.md),
and an ascending distance order with a small LIMIT. The same rules for
simple projections, filters and tie handling apply as for planar KNN.
Explicit spheroid arguments use general SQL evaluation because WGS84
bounds may exclude valid matches on another ellipsoid.

```sql
CREATE TABLE tracks (
    id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 4326, SPATIAL KEY sp(g)
);
INSERT INTO tracks VALUES
    (1, ST_GeomFromText('LINESTRING(60 -45,60 45)',4326));
ANALYZE TABLE tracks;
SELECT id FROM tracks
WHERE ST_DWithinSpheroid(g, ST_GeomFromText('POINT(67.792346 0)',4326), 1);
SELECT id FROM tracks
ORDER BY ST_DistanceSpheroid(g, ST_GeomFromText('POINT(61 0)',4326)), id
LIMIT 5;
```

WKT uses latitude first by default. Radius and distance are in metres.
A leading distance condition in a join can take its geometry and radius
from the driving row. Eligible prepared statements bind these values anew.
The optimizer may prefer a complete scan on small inputs or broad windows.

For a fixed radius and center the optimizer samples up to four local
trees weighted by partition row estimates. A window crossing the
antimeridian can contribute two intervals to the estimated cost.
Estimates do not remove candidates. ST_IntersectsSpheroid uses a
conservative 0.00001 m search followed by the spherical predicate.

The R-tree still stores vertex bounds. During traversal, geographic scans
allow for the curvature of edges, wrapped longitudes and polar regions.
A wide stored box can force inspection of an entire subtree. Visible
candidates undergo the distance predicate. For a Boolean radius test,
the engine can bound the spheroid distance between the selected locations
using their central angle and conservative curvature radii. It uses the
full inverse calculation whenever the expanded interval touches the
threshold. Distance values and KNN scores always use the full calculation.
Eligible column-first radius
scans and simple joins prepare the probe once per execution or driving row.
The batch reader sorts and deduplicates candidate IDs within a partition
and retries through MVCC if direct column decoding cannot serve the read view.
Other predicates retain scalar rechecks. EWKT and EWKB constructors with
constant or parameter arguments can supply the probe.

For batched range checks, EXPLAIN ANALYZE tree output can include
`spatial_pages` (tree node visits), `spatial_candidates` (before deduplication),
`spatial_decoded` and `spatial_exact` (non-NULL geometry lanes and predicate
checks), `spatial_binding_fallbacks` and `spatial_mvcc_retries`. A cold page
or an older layout can also trigger a retry. Identical consecutive visible
geometries can share a Boolean geographic result within one batch for
the same probe. These lanes still count toward spatial_decoded.

KNN first checks the latitude gap, then uses a conservative lower bound
on the spherical arc length converted to metres. The search prepares the
probe once for repeated edge comparisons and ranks visible rows by the
requested spherical or spheroidal distance. The spherical order uses
the WGS84 mean radius and the same rounding as the scalar expression.
An explicit sphere radius disables this access path. For point columns,
internal tree nodes only need to bound their vertices. Radius windows
use the extreme meridians of a spherical cap and reach all longitudes
when the cap touches a pole. For a point probe over a point column, a
conservative spherical distance test can further reduce radius candidates
inside the bounding rectangle. Geographic KNN also bounds the distance
to the nearest possible meridian of a subtree. The cutoff only tightens after enough eligible rows have been
scored. Equal lower bounds remain eligible for tie breaking.
These paths work with existing indexes and require no rebuild.
Ordinary ST_Distance and ST_DWithin retain their planar semantics.

## Spatial joins

An inner join can use either input's R-tree. A left or right outer join can
use an R-tree on the non-preserved input. For each driving row the executor
uses its geometry's bounding rectangle to find candidates, reads visible
rows and rechecks the complete `ON` expression. Multiple matching areas
produce separate results. An outer row with no exact match is preserved
where required by the join type.

```sql
CREATE TABLE regions (id BIGINT PRIMARY KEY, boundary POLYGON SRID 0);
INSERT INTO regions VALUES
    (1, ST_GeomFromText('POLYGON((0 0,10 0,10 10,0 10,0 0))', 0));
EXPLAIN FORMAT=TREE
SELECT p.id, r.id FROM places p JOIN regions r
    ON ST_Intersects(p.location, r.boundary);
```

A leading `ST_DWithin` or upper bound on two-argument `ST_Distance` or `ST_MaxDistance`
can also drive a join. A nonnegative constant, parameter or outer column expands
each outer geometry's envelope before the lookup. A NULL or empty outer
geometry cannot match. A NULL radius cannot match. Other expressions use ordinary SQL evaluation.

```sql
EXPLAIN FORMAT=TREE
SELECT p.id, r.id FROM regions r LEFT JOIN places p
    ON ST_DWithin(p.location, r.boundary, 2);
```

Look for `Spatial index nested loop` and an `outer column` window in the
tree. This path targets a leading positive spatial predicate between two
columns, such as `ST_Intersects`, `ST_Contains`, `ST_Within` or
`MBRIntersects`. The indexed input must be eligible for a plain scan and
have a non-partial spatial index with an explicit planar SRID for these
planar operators. The WGS84 operators above use SRID 4326. Disjoint predicates
and full outer joins use other join paths.
An index on a large table is most useful when each window intersects only a
small fraction of its rows. For an unfiltered, in-memory materialized driving
relation and an unpartitioned index, the planner can sample up to four
windows and keep a regular join when the estimated overlap is high.
An `EXPLAIN` that runs before materialization may lack these samples.

For a vectorized inner join with a single supported spatial predicate, the
executor can collect candidate row IDs for one driving geometry and one
physical partition at a time. Sorting these IDs groups heap reads by page
and removes duplicates from visibility repairs. It preserves matches from
different driving rows. The executor decodes visible rows into column batches
and reuses the driving geometry during exact checks. When a batch cannot
be decoded directly, it is retried through the snapshot-aware heap reader.
Small streaming row goals, outer joins and additional join conditions keep
the cursor path. Use an explicit `ORDER BY` when result order matters.

## Storage, recovery, and backup

Tree pages are 16 KiB and share the buffer pool, checksums, and WAL-before-data rules
with other persistent pages. Internal entries contain an MBR and child page ID;
leaf entries contain an MBR and RowId. Root, tree height, stable index ID, and free-page state are persistent.

Range scans and nearest-neighbor searches can reuse successful checks of
the page format, checksum, bounding rectangles and leaf row IDs while the
same page image stays in the buffer pool. Replacing
the image or reloading the page requires a new check. The executor still
checks row visibility in each physical partition and evaluates exact predicates
or distances against the visible geometry.

When splitting a full page, the tree minimizes overlap. Among cuts with
zero overlap area it prefers the smallest combined perimeter before
comparing area. This reduces long, narrow covers that a small query window
can intersect. Sequential inserts can leave more partially filled pages.
The policy applies to future splits and does not rewrite existing pages.

Updates and deletes can edit several entries on the same leaf together.
The engine checks each entry again under the leaf latch. A replacement
outside the leaf's cover uses the regular insertion path. Removing an empty
leaf still requires a structural change.

Before publishing a page, the engine links one or more `SpatialIndexUndo`
records into the transaction's WAL chain. Each record retains the existing
limit of 16 operations. A single leaf edit can cover up to 64 operations,
with each old key retained for snapshot readers and replica visibility.
A redo-only `SpatialPageBatch` then stores complete after-images, including
structural changes. Live rollback uses row undo;
startup recovery applies the WAL inverse and writes a `SpatialIndexClr` backward
cursor. This allows recovery to finish interrupted compensation without loading the
catalog or scanning the heap. Rollback never restores a shared tree page to another
transaction's old image. Native replicas apply the same page batches. Backup and immutable snapshot images
include `.rtree` files, rather than rebuilding them from heap data.

Startup opens metadata and necessary pages; the first query reads relevant tree pages
on demand. With startup index validation enabled, writable startup rebuilds
missing, incompatible, or fenced spatial
indexes from the authoritative heap. A corruption detected during execution fences
that index and returns an explicit read error; heap writes and unrelated queries
remain available. Restart completes the derived-index repair. Immutable images
require repair in a writable preparation stage before sealing. Rebuild intent
remains durable until the complete replacement is flushed.
When creating or rebuilding a spatial index, the bulk loader groups entries
in bounded tiles and can spill intermediate levels to temporary storage.
Within a tile, it splits entries at page boundaries along the axis with the
widest spread of bounding-box centers. If the average span per page on
that axis covers the shorter span, the loader keeps that ordering for
the group. Otherwise it repeats the choice for each subgroup.
This can reduce the number of pages a range or nearest-neighbor query visits
on elongated datasets. The effect depends on the distribution and query
location. Centers guide placement only. Each parent box still encloses the
full child rectangles. Existing trees retain their layout on open and need
no migration.

Geographic POINT predicates are supported where the GIS function supports them.
Geographic MBR predicates involving non-point geometries return an explicit
unsupported-SRS error; geodesic envelopes are not implemented, and Cartesian
bounds are not used as an approximation.
