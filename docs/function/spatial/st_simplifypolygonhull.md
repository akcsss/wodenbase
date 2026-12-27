# `ST_SIMPLIFYPOLYGONHULL`

## Description

Simplifies a polygon or multipolygon to an outer or inner hull.

## Syntax

```sql
ST_SimplifyPolygonHull(geometry, vertex_fraction[, is_outer])
```

## Return Value

The fraction is a target share of the original vertices to retain. Values at or above 1 keep the input. Values at or below 0 request maximum simplification. TRUE (default) produces an enclosing hull. FALSE produces a hull covered by the input. Topology constraints can prevent reaching the target. Requires the GEOS polygon hull API. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_SimplifyPolygonHull(ST_GeomFromText('POLYGON((0 0,0 10,5 9,10 10,10 0,0 0))'), 0.5));
```

## Notes

Uses the [GEOS C library](../../configuration.md#optional-spatial-libraries)
and the external XY plane of the input coordinates. Geographic coordinates
use degrees. Geometry results retain the input SRID and must satisfy its
coordinate range.
