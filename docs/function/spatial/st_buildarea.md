# `ST_BUILDAREA`

## Description

Builds polygonal area from closed linework. Nested rings can form holes.

## Syntax

```sql
ST_BuildArea(g)
```

## Examples

```sql
SELECT ST_BuildArea(ST_GeomFromText('LINESTRING(0 0,0 2,2 2,2 0,0 0)'));
```

## Notes

An empty geometry produces POLYGON EMPTY. Nonempty input with no faces
produces NULL. A result with multiple faces may be a multipolygon.
The operation uses external XY coordinates and preserves the SRID.
Nonempty input requires the [GEOS BuildArea API](../../configuration.md#optional-spatial-libraries).
For boundary text use [ST_BdPolyFromText](st_bdpolyfromtext.md) or
[ST_BdMPolyFromText](st_bdmpolyfromtext.md).
