# `ST_MINIMUMSPANNINGTREE`

## Description

Labels selected edges in a minimum spanning forest of line endpoints.

## Syntax

```sql
ST_MinimumSpanningTree(geometry) OVER ([PARTITION BY ...] [ORDER BY ...])
```

This window function uses every row in the partition, regardless of the
frame. Each nonempty LineString contributes an undirected edge weighted
by its full XY length. Its two endpoints are the nodes. Crossings and
intermediate vertices do not split edges. Choose a stable input order,
particularly for equal lengths.

## Return Value

Returns a positive integer identifying the connected tree of a selected
edge. Unselected edges, empty geometries and other types, including
MultiLineString, yield zero. SQL NULL yields NULL. Identifiers are local
to each partition and can vary with input order and library version.

The graph uses external XY coordinates directly. Supply compatible units
and a common projected system for meaningful lengths. The operation does
not transform coordinates or compute geodesic distances.

Computing the forest requires GEOS 3.15 or later. Set `WB_GEOS_LIBRARY`
to the absolute path of the GEOS C library. The operation buffers the
partition and checks cancellation before and after the native call.

## Example

```sql
CREATE TABLE roads (id INT PRIMARY KEY, g GEOMETRY);
INSERT INTO roads VALUES
  (1, ST_GeomFromText('LINESTRING(0 0,1 0)')),
  (2, ST_GeomFromText('LINESTRING(1 0,1 1)')),
  (3, ST_GeomFromText('LINESTRING(1 1,0 0)'));
SELECT id, ST_MinimumSpanningTree(g) OVER (ORDER BY id) AS tree_id
FROM roads ORDER BY id;
```

The first two edges share a positive ID. The longer diagonal gets zero.
