# `ST_ESTIMATEDEXTENT`

## Description

Estimates a named geometry column's XY box using a spatial index or column statistics.

## Syntax

```sql
ST_EstimatedExtent(table_name, column_name)
ST_EstimatedExtent(database_name, table_name, column_name)
ST_EstimatedExtent(database_name, table_name, column_name, parent_only)
```

Supply separate names as strings. The first form uses the current database.
The optional flag accepts TRUE or FALSE (1 or 0). Wodenbase has no table
inheritance. Both settings include all physical partitions.

## Return Value

Returns [BOX text](box2d.md) in external XY order without an SRID. NULL
arguments yield NULL. The function checks SELECT access and column type.
A missing object or invalid column raises an error. A view has no independent
statistics. Active row security filters preclude a table-wide estimate.

A queryable, unfiltered spatial index on a fixed-SRID column takes priority.
The estimate combines the root bounds of all partitions and can include
obsolete entries. When the roots cannot be used safely, including during
writes or when an empty geometry may affect the bounds, the function tries
published column statistics. An empty index yields NULL. If neither source
is available, the function returns NULL with a warning.

ANALYZE TABLE samples up to 4,096 nonempty geometry boxes per column.
The estimator filters distant outliers and pads ordinary nonzero ranges by
0.5% on each side. It uses single-precision box coordinates for ordinary
ranges. Statistics can be stale. After a restart an estimate reconstructed
from stored frequencies or histogram endpoints can differ or be unavailable.
Run ANALYZE TABLE to refresh it.

Use this estimate for an initial map view. For exact visible bounds,
including the transaction's own changes, use [ST_FindExtent](st_findextent.md).
Never use an estimate to exclude rows.

## Example

```sql
CREATE TABLE sites (id INT PRIMARY KEY, g GEOMETRY);
INSERT INTO sites VALUES (1, ST_Point(1,5)), (2, ST_Point(201,5));
ANALYZE TABLE sites;
SELECT ST_EstimatedExtent('sites','g');
```

The estimate is `BOX(0 5,202 5)`.
