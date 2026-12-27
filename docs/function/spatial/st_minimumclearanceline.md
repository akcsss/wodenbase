# `ST_MINIMUMCLEARANCELINE`

## Description

Returns a line showing the minimum clearance.

## Syntax

```sql
ST_MinimumClearanceLine(g)
```

## Return Value

The endpoints identify the limiting vertices or a vertex and a point on a non-incident edge. Returns an empty linestring when the clearance is infinite.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsText(ST_MinimumClearanceLine(ST_GeomFromText('LINESTRING(0 0,3 4)')));
```
