# `BOX2D`

## Description

Returns the XY bounding box of a geometry.

## Syntax

```sql
Box2D(g)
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

Empty geometries return NULL.

## Return Value

Returns TEXT or NULL for a NULL argument.

## Example

```sql
SELECT Box2D(ST_Point(121,31,4326));
```

The result is `BOX(121 31,121 31)`.
