# `ST_CLIPBYBOX2D`

## Description

Clips a geometry to a rectangular view.

## Syntax

```sql
ST_ClipByBox2D(g, bounds)
```

The second argument accepts `BOX(xmin ymin,xmax ymax)` text, including
[ST_MakeBox2D](st_makebox2d.md) and [ST_Box2DFromGeoHash](st_box2dfromgeohash.md)
results, or a geometry whose envelope defines the view. Corners can be
given in either order. Geometry bounds use external XY coordinates.
No reprojection is performed. An empty bounds geometry gives NULL.

The output retains the input SRID. This XY operation can create new
vertices and change the geometry type. Boundary-only points and segments
may disappear. A disjoint input yields an empty of the same type except
for a point, which yields an empty geometry collection because empty
points cannot be stored. An empty input geometry is preserved.

Partial clipping requires [GEOS](../../configuration.md#optional-spatial-libraries).
A failed GEOS clip or a degenerate box overlapping a nonempty input
returns NULL. The output is not guaranteed to be topologically valid.

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_ClipByBox2D(ST_GeomFromText('LINESTRING(-1 1,3 1)'),'BOX(0 0,2 2)'));
```

The result is `LINESTRING(0 1,2 1)`.
