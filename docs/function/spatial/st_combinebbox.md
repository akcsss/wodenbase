# `ST_COMBINEBBOX`

## Description

Extends an XY bounding box to cover a geometry.

## Syntax

```sql
ST_CombineBBox(box, geometry)
```

Use [Box2D](box2d.md), a finite `BOX(xmin ymin,xmax ymax)` string or NULL
as the accumulator. A geometry in the first position supplies its exact
XY bounds. The incoming geometry uses external XY order and its envelope
rounds outward to single precision, as in PostGIS. An endpoint that
would become infinite keeps its finite double value. The original
accumulator retains double precision. A BOX string in the second
position follows the incoming geometry rounding rule.

## Return Value

Returns BOX text without an SRID. A NULL or empty geometry contributes
no bounds. If neither argument supplies bounds, the result is NULL.
Coordinates must already use the same units. No reprojection is performed.

## Example

```sql
SELECT ST_CombineBBox('BOX(0 0,2 4)', ST_Point(3,1));
```

The result is `BOX(0 0,3 4)`.
