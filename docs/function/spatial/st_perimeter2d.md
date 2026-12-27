# `ST_PERIMETER2D`

## Description

Sums polygon ring lengths in coordinate units.

## Syntax

```sql
ST_Perimeter2D(geometry)
```

## Return Value

Returns DOUBLE. Exterior and interior rings both count, including polygons in collections. Empty input or input without polygons returns zero. Geographic coordinates use degrees. A NULL argument returns NULL.

## Example

```sql
SELECT ST_Perimeter2D(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))'));
```
