# `ST_SCALE`

## Description

Multiplies each coordinate by its corresponding scale factor.

## Syntax

```sql
ST_SCALE(geometry, sx, sy)
ST_SCALE(geometry, factor_point [, origin_point])
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Factors may be negative or zero. A point supplies the two factors. Scaling around a point uses `origin + (vertex - origin) * factor` on each axis. The default origin is (0, 0).

## Example

```sql
SELECT ST_AsText(ST_Scale(POINT(2,3),POINT(2,3),POINT(1,1)));
```

The result is `POINT(3 7)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
