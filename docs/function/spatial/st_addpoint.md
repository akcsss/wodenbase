# `ST_ADDPOINT`

## Description

Inserts a vertex before a zero-based position in a linestring.

## Syntax

```sql
ST_ADDPOINT(line, point [, position])
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Omit the position, use -1 or specify the vertex count to append. Other negative values, positions beyond the end and an empty input line raise errors.

## Example

```sql
SELECT ST_AsText(ST_AddPoint(ST_GeomFromText('LINESTRING(0 0,2 0,2 2,0 0)'),POINT(1,0),1));
```

The result is `LINESTRING(0 0,1 0,2 0,2 2,0 0)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
