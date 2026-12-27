# `ST_MULTILINEFROMWKB`

## Description

Reads a MultiLineString from two-dimensional WKB.

## Syntax

```sql
ST_MultiLineFromWKB(bytes)
```

## Return Value

A well-formed geometry of another type returns NULL. Malformed input raises an error. Both byte orders are supported. Ordinary WKB uses SRID 0. Extended input with a nonzero SRID produces a warning. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_MultiLineFromWKB(ST_AsBinary(ST_WKTToSQL('MULTILINESTRING((1 2,3 4))'))));
```
