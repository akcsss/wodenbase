# `ST_FORCERHR`

## Description

Orients outer rings clockwise and holes counterclockwise.

## Syntax

```sql
ST_FORCERHR(geometry)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. An alias of [ST_ForcePolygonCW](st_forcepolygoncw.md).

## Example

```sql
SELECT ST_AsText(ST_ForceRHR(ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 0))')));
```

The result is `POLYGON((0 0,2 2,2 0,0 0))`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
