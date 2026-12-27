# `ST_YSIZE`

## Description

Returns the Y extent of a geometry or box.

## Syntax

```sql
ST_YSize(geometry_or_box)
```

## Return Value

Returns DOUBLE in native coordinate units. The size is the difference
between the maximum and minimum external Y values. A point has size 0.
NULL inputs and empty geometries return NULL. A non-finite result raises
an error. Text boxes use BOX or BOX3D with two corners. BOX3D accepts two
or three finite numbers per corner. Both corners must have the same
dimension. An optional Z has no effect on this measurement.

## Example

```sql
SELECT ST_YSize(ST_GeomFromEWKT('SRID=4326;LINESTRING(120 30,125 32)'));
-- 2
SELECT ST_YSize('BOX3D(5 4 3,1 3 4)');
-- 1
```
