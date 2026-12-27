# `ST_AFFINE`

## Description

Applies a two-dimensional affine matrix to every vertex.

## Syntax

```sql
ST_AFFINE(geometry, a, b, d, e, xoff, yoff)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The new coordinates are `a*x + b*y + xoff` and `d*x + e*y + yoff`. Only the six-coefficient form is supported.

## Example

```sql
SELECT ST_AsText(ST_Affine(POINT(1,2),1,2,3,4,10,20));
```

The result is `POINT(15 31)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
