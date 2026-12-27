# `ST_XSIZE`

## Description

Returns the X extent of a geometry or box.

## Syntax

```sql
ST_XSize(geometry_or_box)
```

## Return Value

Returns DOUBLE in native coordinate units. The size is the difference
between the maximum and minimum external X values. A point has size 0.
NULL inputs and empty geometries return NULL. A non-finite result raises
an error. Text boxes use BOX or BOX3D with two corners. BOX3D accepts two
or three finite numbers per corner. Both corners must have the same
dimension. An optional Z has no effect on this measurement.

## Example

```sql
SELECT ST_XSize(ST_GeomFromEWKT('SRID=4326;LINESTRING(120 30,125 32)'));
-- 5
SELECT ST_XSize('BOX3D(5 4 3,1 3 4)');
-- 4
```
