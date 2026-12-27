# `ST_SNAPTOGRID`

## Description

Rounds coordinates to a rectangular grid and removes adjacent repeats
within each line or ring.

## Syntax

```sql
ST_SnapToGrid(g, size)
ST_SnapToGrid(g, size_x, size_y)
ST_SnapToGrid(g, origin_x, origin_y, size_x, size_y)
ST_SnapToGrid(g, origin_point, size_x, size_y, size_z, size_m)
```

## Return Value

Returns a geometry in the input SRID. A NULL argument returns NULL.
The default origin is (0, 0). The point form reads the origin's external
X and Y directly, even when its SRID differs. No reprojection occurs.
Geographic coordinates use degrees. Z and M sizes must be finite and
have no corresponding ordinates in two-dimensional data.

A positive size snaps the corresponding axis to the nearest grid
coordinate. Exact ties go to the even grid index. Nonpositive sizes
leave the axis unchanged. With all sizes zero the original geometry
is returned unchanged. Collapsed lines, rings and polygons are removed
from collections. A fully collapsed geometry retains its type as an
empty geometry. MultiPoint members may coincide after snapping.

## Examples

```sql
SELECT ST_AsEWKT(ST_SnapToGrid(POINT(0.15,1.25),0.1));
```

The result is `POINT(0.2 1.2)`.

```sql
SELECT ST_AsEWKT(ST_SnapToGrid(POINT(1.2,2.2),0.5,0.5,1,1));
```

The result is `POINT(1.5 2.5)`.

## Notes

Earlier builds returned NULL on full collapse. Use [ST_IsEmpty](st_isempty.md)
to test for an empty result. Snapping can change topology. Use
[ST_ReducePrecision](st_reduceprecision.md) for topology-aware grid reduction.
