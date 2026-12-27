# `ST_MINIMUMBOUNDINGRADIUS`

## Description

Returns the center and radius of the smallest disk containing a planar geometry.

## Syntax

```sql
FROM ST_MinimumBoundingRadius(g) AS c
```

## Return Value

The columns are `center` (point) and `radius` (double). The calculation uses the input vertices and requires no external library. A single location has radius zero. The search has a bounded work budget and reports a range error if it runs out. Use [ST_MinimumBoundingCircle](st_minimumboundingcircle.md) to render the disk.

Use in FROM or as a lateral join. Each input produces one row. A NULL argument gives all NULL fields. Empty input gives empty geometry collections for point fields and radius zero. Point results retain the planar SRID. Radius uses the input coordinate units.

## Example

```sql
SELECT ST_AsText(c.center), c.radius
FROM ST_MinimumBoundingRadius(ST_GeomFromText('LINESTRING(0 0,6 8)')) c;
```
