# `ST_SCROLL`

## Description

Moves the start of a closed line to an existing vertex.

## Syntax

```sql
ST_SCROLL(closed_line, point)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The first matching occurrence becomes the first and last vertex. The order and direction are preserved. Open lines and missing vertices raise errors.

## Example

```sql
SELECT ST_AsText(ST_Scroll(ST_GeomFromText('LINESTRING(0 0,2 0,2 2,0 0)'),POINT(2,2)));
```

The result is `LINESTRING(2 2,0 0,2 0,2 2)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
