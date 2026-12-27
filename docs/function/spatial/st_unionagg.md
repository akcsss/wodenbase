# `ST_UNIONAGG`

## Description

Aggregates non-NULL planar geometries into their union. This is an alias for the one-argument [ST_Union](st_union.md) aggregate. It requires GEOS for nonempty input.

## Syntax

```sql
ST_UnionAgg(geometry)
```

## Return Value

Returns a geometry with the common input SRID. An empty group or a group containing only NULL values returns NULL. DISTINCT, FILTER and window modifiers are unsupported.

## Examples

```sql
SELECT ST_AsText(ST_UnionAgg(POINT(n,0))) FROM generate_series(1,3) AS s(n);
```
