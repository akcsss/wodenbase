# `ST_NORMALIZE`

## Description

Reorders coordinates, rings and components into a canonical representation.

## Syntax

```sql
ST_Normalize(g)
```

## Return Value

The normalized geometry keeps its type and SRID. Use this before structural comparisons when input ordering may differ. Ordering can vary across GEOS versions.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsText(ST_Normalize(ST_GeomFromText('LINESTRING(3 4,0 0)')));
```
