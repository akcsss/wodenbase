# `ST_ISVALIDREASON`

## Description

Reports the cause of invalid topology with an optional location.

## Syntax

```sql
ST_IsValidReason(g[, flags])
```

## Return Value

Valid input returns `Valid Geometry`. With one argument, invalid input
returns the reason followed by the location when available. With an
explicit integer flag, only the reason is returned. Bit 0 permits
self-touching rings that form a hole. See [ST_IsValid](st_isvalid.md).

## Examples

```sql
SELECT ST_IsValidReason(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))'));
```

## Notes

Requires [GEOS](../../configuration.md#optional-spatial-libraries) with the corresponding reentrant API. Missing symbols raise an error. The one-argument call requires planar input. The flagged form uses external XY coordinates. Returns TEXT. A NULL argument returns NULL.
