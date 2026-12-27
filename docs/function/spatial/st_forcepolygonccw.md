# `ST_FORCEPOLYGONCCW`

## Description

Orients polygon shells counterclockwise and holes clockwise.

## Syntax

```sql
ST_FORCEPOLYGONCCW(geometry)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Nested collections retain their structure. Other components are preserved. Ring reversal cannot repair invalid topology.

## Example

```sql
SELECT ST_AsText(ST_ForcePolygonCCW(ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 0))')));
```

The result is `POLYGON((0 0,2 0,2 2,0 0))`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
