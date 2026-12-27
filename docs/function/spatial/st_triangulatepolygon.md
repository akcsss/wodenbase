# `ST_TRIANGULATEPOLYGON`

## Description

Triangulates polygon interiors while respecting holes and edges.

## Syntax

```sql
ST_TriangulatePolygon(g)
```

## Return Value

Returns a collection of triangle polygons. Non-polygonal inputs produce an empty collection. Use ST_DelaunayTriangles for a triangulation of the vertices alone.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_NumGeometries(ST_TriangulatePolygon(ST_MakeEnvelope(0,0,2,3)));
```
