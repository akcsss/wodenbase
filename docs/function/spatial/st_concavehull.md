# `ST_CONCAVEHULL`

## Description

Computes a concave hull around the input vertices.

## Syntax

```sql
ST_ConcaveHull(g, ratio[, allow_holes])
```

## Return Value

The ratio ranges from 0 to 1. For point sets a ratio of 1 gives the convex hull. Polygon inputs constrain the hull to include their interiors and can retain existing holes. Set allow_holes to 1 to permit new holes. Point and collinear inputs may return a point or line.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_Area(ST_ConcaveHull(ST_MakeEnvelope(0,0,2,3),1));
```
