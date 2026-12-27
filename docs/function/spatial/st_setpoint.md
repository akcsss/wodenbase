# `ST_SETPOINT`

## Description

Replaces a vertex in a linestring.

## Syntax

```sql
ST_SETPOINT(line, position, point)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Positions are zero-based. Negative positions count from the end, starting at -1. Replacing a single endpoint can open a closed line.

## Example

```sql
SELECT ST_AsText(ST_SetPoint(ST_GeomFromText('LINESTRING(0 0,2 0,2 2,0 0)'),-1,POINT(1,1)));
```

The result is `LINESTRING(0 0,2 0,2 2,1 1)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
