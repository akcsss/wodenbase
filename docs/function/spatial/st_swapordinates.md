# `ST_SWAPORDINATES`

## Description

Exchanges two specified ordinates throughout a geometry.

## Syntax

```sql
ST_SWAPORDINATES(geometry, axes)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The case-insensitive pairs XY and YX swap the coordinates. XX and YY preserve them. Z and M raise errors.

## Example

```sql
SELECT ST_AsText(ST_SwapOrdinates(POINT(2,3),'yx'));
```

The result is `POINT(3 2)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
