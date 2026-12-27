# `ST_ISPOLYGONCW`

## Description

Tests polygon orientation with clockwise outer rings.

## Syntax

```sql
ST_ISPOLYGONCW(geometry)
```

## Return Value

Returns 1 if every polygon satisfies the condition and 0 otherwise. A NULL argument returns NULL. Exterior rings must be clockwise and holes counterclockwise. Non-polygon components and empty polygons impose no condition.

## Example

```sql
SELECT ST_IsPolygonCW(ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 0))'));
```

The result is `0`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
