# `ST_CLEANGEOMETRY`

## Description

Repairs geometry while checking the dimension and result family.

## Syntax

```sql
ST_CleanGeometry(geometry)
```

## Return Value

Returns a repaired geometry. A collapsed dimension or a mixed GeometryCollection produced from a single geometry family returns NULL and a warning. A repaired multi-geometry retains its multi type when only one part remains. Use [ST_MakeValid](st_makevalid.md) to keep a repair that changes dimension. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_CleanGeometry(ST_GeomFromText('LINESTRING(0 0,1 1)')));
```

## Notes

Uses the [GEOS C library](../../configuration.md#optional-spatial-libraries)
and the external XY plane of the input coordinates. Geographic coordinates
use degrees. Geometry results retain the input SRID and must satisfy its
coordinate range.
