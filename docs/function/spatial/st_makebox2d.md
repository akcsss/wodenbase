# `ST_MAKEBOX2D`

## Description

Builds a bounding box from two points.

## Syntax

```sql
ST_MakeBox2D(p1, p2)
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

Both inputs must be points with matching SRIDs. The corners are normalized.

## Return Value

Returns TEXT or NULL for a NULL argument.

## Example

```sql
SELECT ST_MakeBox2D(POINT(4,1),POINT(1,3));
```

The result is `BOX(1 1,4 3)`.
