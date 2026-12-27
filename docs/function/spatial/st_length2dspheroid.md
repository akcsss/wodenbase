# `ST_LENGTH2DSPHEROID`

## Description

Measures only linear components in metres on an explicit ellipsoid.

## Syntax

```sql
ST_Length2DSpheroid(geometry, spheroid)
```

## Return Value

Returns DOUBLE. LineString and MultiLineString components contribute their
geodesic lengths, including inside collections. Points, empty geometries and
polygons contribute zero. Any NULL argument returns NULL. For the spheroid
format and axis conventions see [ST_LengthSpheroid](st_lengthspheroid.md).

## Example

```sql
SELECT ST_Length2DSpheroid(ST_GeomFromText('LINESTRING(0 0,1 1)'),
                           'SPHEROID["Mars",3396000,169.8]');
-- Approximately 83329.603 metres
```
