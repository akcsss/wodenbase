# `ST_REMOVESMALLPARTS`

## Description

Removes lines and polygon rings whose bounding boxes are too narrow or too short.

## Syntax

```sql
ST_RemoveSmallParts(g, minSizeX, minSizeY)
```

A part survives when its width is at least `minSizeX` and its height is at
least `minSizeY`. Use finite numbers in external XY units. A nonpositive
threshold disables that axis. A removed shell takes its holes with it.
Surviving polygons have their holes checked individually. Point, MultiPoint
and GeometryCollection inputs remain unchanged.

## Return Value

Returns a GEOMETRY of the original type and SRID, possibly empty. A Multi
geometry keeps its type even when only one component survives. Any NULL
argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_RemoveSmallParts(ST_GeomFromText('MULTILINESTRING((0 0,4 4),(1 1,2 2))'),2,2));
```

The result is `MULTILINESTRING((0 0,4 4))`.
