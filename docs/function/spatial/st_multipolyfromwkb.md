# `ST_MULTIPOLYFROMWKB`

## Description

Reads a MultiPolygon from two-dimensional WKB with an optional SRID.

## Syntax

```sql
ST_MultiPolyFromWKB(bytes[, srid])
```

## Return Value

A well-formed geometry of another type returns NULL. Malformed input raises an error. Both byte orders are supported. Ordinary WKB defaults to SRID 0. An explicit SRID labels the external X/Y coordinates without transforming them. Extended input with a nonzero SRID produces a warning. A NULL argument returns NULL.

## Example

```sql
SELECT ST_SRID(ST_MultiPolyFromWKB(ST_AsBinary(ST_WKTToSQL('MULTIPOLYGON(((0 0,1 0,0 1,0 0)))')), 4326));
```
