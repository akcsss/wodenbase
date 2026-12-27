# `ST_LONGESTLINE`

## Description

Returns a two-point line connecting a farthest pair of vertices.

## Syntax

```sql
ST_LongestLine(a [, b])
```

## Examples

```sql
SELECT ST_AsText(ST_LongestLine(POINT(0,0), ST_GeomFromText('LINESTRING(1 0,3 4)')));
SELECT ST_AsText(ST_LongestLine(ST_GeomFromText('LINESTRING(1 0,3 4)')));
```

The first query returns LINESTRING(0 0,3 4).

## Notes

Returns a line from the first geometry to the second with the input SRID.
With a single argument both endpoints belong to that geometry. When
several pairs tie, any maximizing pair is valid. Coincident endpoints
produce a line of length zero. Empty geometries and SQL NULL return NULL.
The inputs must have the same planar SRID. See [ST_MaxDistance](st_maxdistance.md)
for the distance and [ST_ShortestLine](st_shortestline.md) for the closest pair.
