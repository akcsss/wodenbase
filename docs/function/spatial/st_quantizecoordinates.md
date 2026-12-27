# `ST_QUANTIZECOORDINATES`

## Description

Clears low bits of floating-point coordinates according to decimal precision.

## Syntax

```sql
ST_QuantizeCoordinates(g, prec_x [, prec_y [, prec_z [, prec_m]]])
```

Precision options are signed 32-bit integers. X precision is required for
a non-NULL geometry. Missing or NULL Y precision uses the X setting.
Negative values indicate places to the left of the decimal point.
Coordinates use external XY order. Z and M precision options are type-checked
for compatibility and have no effect on XY data.

Quantization keeps the sign, exponent and at least one fraction bit.
Precision conversion uses wide arithmetic. Very large positive settings
preserve all bits and very large negative settings retain one fraction bit.
PostGIS builds using 32-bit intermediate arithmetic can give different
results for extreme settings such as 10000000 or -10000000.
The result can differ from decimal rounding. Use [ST_SnapToGrid](st_snaptogrid.md)
to place coordinates on a fixed grid.

## Return Value

Returns a GEOMETRY with the same type, SRID, vertex count and order.
Coincident vertices are retained. A NULL geometry returns NULL. Check
validity after reducing precision.

## Example

```sql
SELECT ST_AsEWKT(ST_QuantizeCoordinates(POINT(1.2,2.3),2),10);
```

The result is `POINT(1.19921875 2.296875)`.
