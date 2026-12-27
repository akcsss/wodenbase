# `ST_DELAUNAYTRIANGLES`

## Description

Triangulates input vertices using Delaunay triangulation.

## Syntax

```sql
ST_DelaunayTriangles(g[, tolerance[, flags]])
```

## Return Value

The default tolerance is zero. A positive distance can merge nearby sites. Flag 0 returns a collection of triangle polygons. Flag 1 returns the edges as a multilinestring. Flag 2 would require the unsupported TIN type and raises an error.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_NumGeometries(ST_DelaunayTriangles(ST_MakeEnvelope(0,0,2,3)));
```
