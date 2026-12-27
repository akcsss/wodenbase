# `ST_POINTINSIDECIRCLE`

## Description

Tests whether a point lies strictly inside a circle.

## Syntax

```sql
ST_PointInsideCircle(point, x, y, radius)
```

## Return Value

Returns 1 if the XY distance to (x, y) is less than the radius and 0 otherwise. Boundary points and nonpositive radii give 0. Non-point geometries return NULL. Use the external coordinate order and units of the point. A NULL argument returns NULL.

## Example

```sql
SELECT ST_PointInsideCircle(POINT(3,4), 0, 0, 5);
```
