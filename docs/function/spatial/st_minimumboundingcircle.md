# `ST_MINIMUMBOUNDINGCIRCLE`

## Description

Constructs a polygon around the smallest enclosing circle.

## Syntax

```sql
ST_MinimumBoundingCircle(g[, segments_per_quarter])
```

## Return Value

The segment count per quarter defaults to 48 and must be an integer between 1 and 262144. The polygon circumscribes the circle. Zero radius gives a point. Empty input gives an empty geometry collection because the XY point representation requires finite coordinates.

Requires a planar SRS. The native calculation retains the input SRID. A NULL geometry returns NULL. Use [ST_MinimumBoundingRadius](st_minimumboundingradius.md) in FROM to obtain the center and radius without polygon construction.

## Example

```sql
SELECT ST_NPoints(ST_MinimumBoundingCircle(ST_GeomFromText('LINESTRING(0 0,3 4)'),4));
```
