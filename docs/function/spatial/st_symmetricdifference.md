# `ST_SYMMETRICDIFFERENCE`

## Description

Returns the parts of two geometries outside their intersection.

## Syntax

```sql
ST_SymmetricDifference(geometry1, geometry2)
```

## Return Value

Uses the two-argument [ST_SymDifference](st_symdifference.md) implementation with the same planar SRS and geometry restrictions. Both arguments must share an SRID. A NULL argument returns NULL.

## Example

```sql
SELECT ST_NumGeometries(ST_SymmetricDifference(POINT(1,2), POINT(3,4)));
```
