# `ST_MINIMUMCLEARANCE`

## Description

Measures the smallest separation that determines geometric robustness.

## Syntax

```sql
ST_MinimumClearance(g)
```

## Return Value

Returns a double in coordinate units. A point, an empty input or coincident vertices alone have no finite clearance. PostGIS returns positive infinity. wodenbase raises error 1690 because spatial results must be finite. Use ST_MinimumClearanceLine to inspect the limiting pair.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_MinimumClearance(ST_GeomFromText('LINESTRING(0 0,3 4)'));
```
