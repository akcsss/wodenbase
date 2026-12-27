# `ST_TRANSLATE`

## Description

Adds horizontal and vertical offsets to every vertex.

## Syntax

```sql
ST_TRANSLATE(geometry, dx, dy)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Offsets are in coordinate units.

## Example

```sql
SELECT ST_AsText(ST_Translate(POINT(2,3),1,-2));
```

The result is `POINT(3 1)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
