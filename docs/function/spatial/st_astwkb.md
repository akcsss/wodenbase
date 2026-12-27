# `ST_ASTWKB`

## Description

Encodes a geometry or a list of geometry and ID pairs as two-dimensional Tiny Well-Known Binary (TWKB).

## Syntax

```sql
ST_AsTWKB(g [, prec [, prec_z [, prec_m [, with_sizes [, with_boxes]]]]])
ST_AsTWKB(ARRAY[g1, ...], ARRAY[id1, ...]
          [, prec [, prec_z [, prec_m [, with_sizes [, with_boxes]]]]])
```

The XY precision ranges from -7 to 7. A positive value keeps decimal
places. Negative values round to powers of ten, so -2 rounds to hundreds.
Ties round away from zero. Omitted or NULL precision defaults to 5 for
geographic input and 0 otherwise. The integer Z and M options are accepted
for positional compatibility and have no effect on XY data. Both flags
default to false and accept TRUE or FALSE (1 or 0). They add payload
lengths and bounding boxes, including on nested geometry records.

Use two equally long ARRAY literals only in the second form. Their elements
may be expressions or bound parameters. These literals do not introduce
a general SQL array type. A pair with a NULL geometry or ID is omitted.
The remaining points, lines or polygons form the corresponding multi-geometry
when all members have the same primitive type. Other combinations form a
geometry collection. Supply signed 32-bit IDs. Larger values raise an error
to prevent truncation. The first retained geometry determines the default
precision. Use compatible coordinate systems for all members.

## Return Value

Returns binary bytes. A NULL geometry or no retained pairs yields NULL.
TWKB uses external XY order and does not store the SRID. Quantization is
lossy. Consecutive duplicate positions in lines and rings may be removed
after rounding. Rounding can collapse features or change their topology.
An out-of-range coordinate, delta or bounding-box span raises an error.

## Examples

```sql
SELECT HEX(ST_AsTWKB(POINT(1,2)));
SELECT HEX(ST_AsTWKB(ARRAY[POINT(1,2),POINT(3,4)], ARRAY[1,-3],
                     0, NULL, NULL, TRUE, TRUE));
```

The results are `01000204` and `04070B0204040402020502040404`.
Use [ST_GeomFromTWKB](st_geomfromtwkb.md) to decode the geometry.
