# `ST_SHAREDPATHS`

## Description

Separates shared linear paths by direction.

## Syntax

```sql
ST_SharedPaths(linework_a, linework_b)
```

## Return Value

Both inputs must be linestrings or multilinestrings with the same SRID. The result contains two multilinestrings. The first holds shared paths with matching directions and the second holds those with opposite directions. Both groups can be empty.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsText(ST_SharedPaths(ST_GeomFromText('LINESTRING(0 0,5 0)'),ST_GeomFromText('LINESTRING(3 0,1 0)')));
```
