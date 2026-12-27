# `ST_AREA2D`

## Description

Sums polygon areas in squared coordinate units.

## Syntax

```sql
ST_Area2D(geometry)
```

## Return Value

Returns DOUBLE. Interior rings subtract from the area. Collections include every polygon, and inputs with no polygons return zero. Geographic coordinates use squared degrees. A NULL argument returns NULL.

## Example

```sql
SELECT ST_Area2D(ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 0))'));
```
