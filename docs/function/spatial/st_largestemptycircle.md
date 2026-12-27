# `ST_LARGESTEMPTYCIRCLE`

## Description

Finds a circle whose interior avoids the input obstacles.

## Syntax

```sql
FROM ST_LargestEmptyCircle(g[, tolerance[, boundary]]) AS c
```

## Return Value

The optional boundary limits where the center can lie. Supply a valid polygon or multipolygon with positive area and the same planar SRID as the obstacles. An omitted or empty boundary uses the convex hull. A positive tolerance controls search precision in coordinate units. An omitted or nonpositive value selects one thousandth of the larger input extent.

The columns are `center`, `nearest` (points) and `radius` (double). Requires the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries).

Use in FROM or as a lateral join. Each input produces one row. A NULL argument gives all NULL fields. Empty input gives empty geometry collections for point fields and radius zero. Point results retain the planar SRID. Radius uses the input coordinate units.

## Example

```sql
SELECT ST_AsText(c.center), ST_AsText(c.nearest), c.radius
FROM ST_LargestEmptyCircle(ST_GeomFromText('MULTIPOINT(0 0,2 0,1 3)'),0.01) c;
```
