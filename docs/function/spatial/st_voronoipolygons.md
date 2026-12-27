# `ST_VORONOIPOLYGONS`

## Description

Builds Voronoi cells from input vertices.

## Syntax

```sql
ST_VoronoiPolygons(g[, tolerance[, extend_to]])
```

## Return Value

Returns polygons in a geometry collection. A positive tolerance can merge sites. The default is zero. A geometry with the same SRID can extend the diagram envelope. NULL for extend_to uses the default extent. NULL tolerance is invalid. A single point gives an empty collection.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_NumGeometries(ST_VoronoiPolygons(ST_GeomFromText('MULTIPOINT(0 0,1 1)'),0,NULL));
```
