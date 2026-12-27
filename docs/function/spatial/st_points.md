# `ST_POINTS`

## Description

Extracts all vertices as an ordered multipoint.

## Syntax

```sql
ST_Points(g)
```

## Return Value

Preserves the SRID, duplicates and closing vertices of polygon rings. Empty input gives an empty multipoint. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsText(ST_Points(ST_GeomFromText('LINESTRING(0 0,1 2,0 0)')));
```
