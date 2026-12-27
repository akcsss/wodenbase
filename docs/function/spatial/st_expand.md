# `ST_EXPAND`

## Description

Expands a geometry envelope or an XY box.

## Syntax

```sql
ST_EXPAND(geometry, dx [, dy])
ST_EXPAND(box, dx [, dy])
```

Each side moves by the specified amount in coordinate units. If dy is
omitted it equals dx. A negative amount moves sides inward and can
reverse their order. A NULL argument returns NULL.

## Return Value

For [Box2D](box2d.md) or finite BOX text the result is BOX text without
an SRID. Literal and stored text inputs normalize the two corners.
Directly nested ST_Expand and [ST_CombineBBox](st_combinebbox.md) calls
preserve the first argument's directed corners for arithmetic. Extrema
and clipping use normalized bounds. Binary literals and BLOB columns
use the geometry overload. To read BOX text stored in a binary column
use `ST_Expand(CAST(b AS CHAR), dx)`. BOX3D is unsupported.

For a geometry the result is a rectangular polygon with the input SRID.
A collapsed box still produces a polygon, which may be invalid for topology operations. Empty geometries pass through unchanged. For geographic input X is longitude and Y is latitude. The calculation uses vertex coordinates with no wrapping or edge densification. Out-of-range results raise an error. For an exact radius filter use [ST_DWithin](st_dwithin.md) or [ST_DWithinSpheroid](st_dwithinspheroid.md).

## Example

```sql
SELECT ST_AsText(ST_Expand(ST_MakePoint(2, 4), 1, 3));
```

The result is `POLYGON((1 1,1 7,3 7,3 1,1 1))`.

```sql
SELECT ST_Expand('BOX(0 0,2 4)', -3, 2);
```

The result is `BOX(3 -2,-1 6)`.
