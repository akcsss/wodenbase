# `ST_WKBTOSQL`

## Description

Reads a two-dimensional geometry from well-known binary.

## Syntax

```sql
ST_WKBToSQL(bytes)
```

## Return Value

Both byte orders are supported. Ordinary WKB uses SRID 0. Extended WKB with a nonzero SRID retains its SRID and produces a warning. Prefer [ST_GeomFromEWKB](st_geomfromewkb.md) for extended input. Coordinates use external X/Y order. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_WKBToSQL(ST_AsBinary(POINT(3,4))));
```
