# `ST_WKTTOSQL`

## Description

Reads a two-dimensional geometry from well-known text.

## Syntax

```sql
ST_WKTToSQL(text)
```

## Return Value

Ordinary WKT uses SRID 0. For extended text with a nonzero SRID, the result retains the SRID and the server issues a warning. Prefer [ST_GeomFromEWKT](st_geomfromewkt.md) for extended input. Coordinates use external X/Y order. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_WKTToSQL('POINT(3 4)'));
```
