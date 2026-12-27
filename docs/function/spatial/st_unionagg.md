# `ST_UNIONAGG`

## Description

Dissolves a group of geometries using the aggregate form of [ST_Union](st_union.md).

## Syntax

```sql
ST_UnionAgg(geometry)
```

## Return Value

Returns a geometry in the common planar SRID. NULL inputs are skipped.
An empty group or a group containing only NULL values returns NULL.
Nonempty input requires GEOS. DISTINCT, FILTER and OVER are unsupported.

## Example

```sql
SELECT ST_NumGeometries(ST_UnionAgg(POINT(n,0)))
FROM generate_series(1,3) AS s(n);
```
