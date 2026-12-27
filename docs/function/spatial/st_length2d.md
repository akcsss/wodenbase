# `ST_LENGTH2D`

## Description

Sums LineString lengths in coordinate units.

## Syntax

```sql
ST_Length2D(geometry)
```

## Return Value

Returns DOUBLE. Collections include every line, excluding polygon boundaries. Empty input or input without lines returns zero. Geographic coordinates use degrees. A NULL argument returns NULL.

## Example

```sql
SELECT ST_Length2D(ST_GeomFromText('LINESTRING(0 0,3 4)'));
```
