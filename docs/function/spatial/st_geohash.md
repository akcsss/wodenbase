# `ST_GEOHASH`

## Description

Encodes coordinates, a bounding-box center or an enclosing GeoHash cell.

## Syntax

```sql
ST_GeoHash(geometry)
ST_GeoHash(geometry, max_length)
ST_GeoHash(longitude, latitude, max_length)
```

## Return Value

Returns a string. Empty geometry and NULL return NULL. Coordinates must
fit decimal degrees in external longitude, latitude order. No reprojection
is performed.

With one argument, a point produces 20 characters. Other geometries use
the longest complete cell prefix enclosing the bounding box, up to 20
characters. The empty string means that no single first-level cell
covers the box. For a non-point, a positive length hashes the box center
at up to 20 characters. Zero or negative lengths select automatic precision.

The point plus length and numeric forms keep the MySQL length range of
1 to 100. The point plus length form requires SRID 0 or 4326.

## Examples

```sql
SELECT ST_GeoHash(ST_GeomFromText('LINESTRING(10 10,11 11)'));
```

The enclosing cell is `s1z`.

```sql
SELECT ST_GeoHash(116.4, 39.9, 8);
```

## Related Functions

[`ST_LATFROMGEOHASH`](st_latfromgeohash.md), [`ST_LONGFROMGEOHASH`](st_longfromgeohash.md), [`ST_POINTFROMGEOHASH`](st_pointfromgeohash.md).
