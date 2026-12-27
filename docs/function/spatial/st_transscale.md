# `ST_TRANSSCALE`

## Description

Translates all vertices and then scales the translated coordinates.

## Syntax

```sql
ST_TRANSSCALE(geometry, dx, dy, sx, sy)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The output coordinates are `(x + dx) * sx` and `(y + dy) * sy`.

## Example

```sql
SELECT ST_AsText(ST_TransScale(POINT(2,3),1,2,3,4));
```

The result is `POINT(9 20)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
