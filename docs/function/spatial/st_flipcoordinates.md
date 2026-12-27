# `ST_FLIPCOORDINATES`

## Description

Exchanges X and Y throughout a geometry.

## Syntax

```sql
ST_FLIPCOORDINATES(geometry)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. An alias of [ST_SwapXY](st_swapxy.md).

## Example

```sql
SELECT ST_AsText(ST_FlipCoordinates(POINT(2,3)));
```

The result is `POINT(3 2)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
