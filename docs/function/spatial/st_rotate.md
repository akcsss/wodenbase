# `ST_ROTATE`

## Description

Rotates all vertices counterclockwise about an optional center.

## Syntax

```sql
ST_ROTATE(geometry, radians [, center_point | x, y])
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The center defaults to (0, 0). Specify a point or two numbers. Negative angles turn clockwise.

## Example

```sql
SELECT ST_AsText(ST_Rotate(POINT(2,3),1,POINT(2,3)));
```

The result is `POINT(2 3)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
