# `ST_ORDERINGEQUALS`

## Description

Compares geometry structure and coordinate order.

## Syntax

```sql
ST_OrderingEquals(a, b)
```

## Return Value

Returns 1 for matching SRIDs, types, component order and coordinates, otherwise 0. Distinct vertices are never merged. Use ST_Equals for a topological comparison. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_OrderingEquals(ST_GeomFromText('LINESTRING(0 0,1 1)'),ST_GeomFromText('LINESTRING(1 1,0 0)'));
```
