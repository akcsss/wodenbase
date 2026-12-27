# `ST_BOX2DFROMGEOHASH`

## Description

Returns the bounding box of a GeoHash cell.

## Syntax

```sql
ST_Box2DFromGeoHash(hash [, precision])
```

Bounds use external XY order and have no SRID. The MySQL result is
`BOX(xmin ymin,xmax ymax)` text. The coordinates retain enough digits to
round-trip double precision through TEXT columns and nested calls. They
can show more digits than PostGIS displays by default.
A BOX2D column type and PostgreSQL cast syntax are
unsupported. Use this value with [ST_Expand](st_expand.md),
[ST_CombineBBox](st_combinebbox.md), [ST_ClipByBox2D](st_clipbybox2d.md),
[ST_RemoveIrrelevantPointsForView](st_removeirrelevantpointsforview.md)
or ST_XMin, ST_XMax, ST_YMin and ST_YMax.

Precision counts characters. Omitting it or passing NULL or a negative
integer uses the whole hash. Zero selects the world. Only characters
in the selected prefix are decoded. For a polygon use
[ST_GeomFromGeoHash](st_geomfromgeohash.md).

## Return Value

Returns TEXT or NULL for a NULL hash.

## Example

```sql
SELECT ST_Box2DFromGeoHash('ezs42');
```

The result is `BOX(-5.625 42.5830078125,-5.5810546875 42.626953125)`.
