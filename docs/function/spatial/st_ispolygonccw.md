# `ST_ISPOLYGONCCW`

## Description

Tests polygon orientation with counterclockwise outer rings.

## Syntax

```sql
ST_ISPOLYGONCCW(geometry)
```

## Return Value

Returns 1 if every polygon satisfies the condition and 0 otherwise. A NULL argument returns NULL. Exterior rings must be counterclockwise and holes clockwise. Non-polygon components and empty polygons impose no condition.

## Example

```sql
SELECT ST_IsPolygonCCW(ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 0))'));
```

The result is `1`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
