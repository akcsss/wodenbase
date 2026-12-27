# `ST_ASEWKT`

## Description

Writes WKT with an SRID prefix for nonzero SRIDs. The one-argument form uses the wodenbase WKT writer.

## Syntax

```sql
ST_AsEWKT(g [, maxdecimaldigits])
```

With a signed 32-bit integer precision, the writer rounds decimal ties to
even, treats negative precision as zero and omits trailing fractional zeroes.
For nonzero absolute values at or below 1e-8 or at or above 1e15, the precision
applies to the mantissa in scientific notation. Rounding can make a geometry
invalid. Use [ST_AsEWKB](st_asewkb.md) for lossless exchange.

## Examples

```sql
SELECT ST_AsEWKT(ST_SRID(POINT(1,2),3857));
SELECT ST_AsEWKT(POINT(0.15,1.25),1); -- POINT(0.2 1.2)
```

## Notes

Geographic coordinates use longitude first. The external representation is separate from the internal SRID-prefixed WKB format. Returns TEXT. A NULL argument returns NULL.
