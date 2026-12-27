# `ST_CHAIKINSMOOTHING`

## Description

Rounds corners of lines and polygon rings using Chaikin subdivision.

## Syntax

```sql
ST_ChaikinSmoothing(g [, iterations [, preserveEndPoints]])
```

The default is one iteration. For lines and polygons, choose 1 through 5.
Each interior vertex is replaced by two points one quarter of the way toward
its neighbors. Line endpoints are always kept, even on closed lines.
Polygon rings are smoothed across the closing vertex by default. Set
`preserveEndPoints` to TRUE to keep the original start and end of each ring.
For interpolation through the vertices see [ST_CatmullRomSmoothing](st_catmullromsmoothing.md).

## Return Value

Returns a GEOMETRY with the original SRID. NULL in any argument returns NULL.
Point and MultiPoint inputs are returned unchanged. Components of collections
are processed separately. Smoothing uses planar XY even in geographic systems.
It can change polygon validity. Expanded results are subject to the query memory
budget, a 1,048,576-vertex limit and the connection packet limit.

## Example

```sql
SELECT ST_AsText(ST_ChaikinSmoothing(ST_GeomFromText('LINESTRING(0 0,4 4,4 0)')));
```

The result is `LINESTRING(0 0,3 3,4 3,4 0)`.
