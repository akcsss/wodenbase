# `ST_ROTATEZ`

## Description

Rotates a two-dimensional geometry counterclockwise about the origin.

## Syntax

```sql
ST_ROTATEZ(geometry, radians)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Equivalent to the two-argument form of [ST_Rotate](st_rotate.md).

## Example

```sql
SELECT ST_AsText(ST_RotateZ(POINT(2,3),0));
```

The result is `POINT(2 3)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
