# `ST_MAXDISTANCE`

## Description

Returns the largest planar distance between vertices of one or two geometries.

## Syntax

```sql
ST_MaxDistance(a [, b])
```

## Examples

```sql
SELECT ST_MaxDistance(ST_GeomFromText('LINESTRING(0 0,3 4)'));
SELECT ST_MaxDistance(POINT(0,0), ST_GeomFromText('LINESTRING(1 0,3 4)'));
```

Both examples return 5. In the second example ST_Distance returns 1.

## Notes

A single geometry gives its diameter. With two geometries the result uses
one vertex from each input. Both inputs must have the same planar SRID.
Distances use the coordinate units of that SRS. SQL NULL and empty geometries
return NULL. A single point has diameter zero. Multi types and collections
include all components. See [ST_LongestLine](st_longestline.md) for endpoints.

A two-argument comparison with an upper bound, or an ascending distance
order with LIMIT, can use a [spatial index](../../spatial-indexes.md).
The executor checks the maximum distance of each eligible candidate.
There is no index shortcut for the one-argument form.
