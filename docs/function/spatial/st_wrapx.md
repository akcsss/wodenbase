# `ST_WRAPX`

## Description

Splits geometries at a vertical line and shifts pieces horizontally.

## Syntax

```sql
ST_WrapX(g, wrap, move)
```

A positive move shifts components to the left of X = wrap by the given
amount. A negative move shifts components to the right. A zero move leaves
the input unchanged. Points exactly on the cut do not move. Lines lying
on the cut move with either sign. A crossing line cannot overlap the cut
along a segment.

Crossing lines and polygons use [GEOS](../../configuration.md#optional-spatial-libraries)
with GEOSSplit and unary union. Pieces of each primitive are recombined.
If a multi-geometry member becomes a multi-geometry, the parent becomes
a geometry collection. This operates on external XY values and preserves
the SRID. A geographic result must remain within its SRS bounds.

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_WrapX(ST_GeomFromText('LINESTRING(-1 0,1 0)'),0,4));
```

The result is `MULTILINESTRING((3 0,4 0),(0 0,1 0))`.
