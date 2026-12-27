# `ST_REMOVEIRRELEVANTPOINTSFORVIEW`

## Description

Removes vertices that do not contribute to a rectangular view.

## Syntax

```sql
ST_RemoveIrrelevantPointsForView(g, bounds [, cartesian_hint])
```

The second argument accepts `BOX(xmin ymin,xmax ymax)` text, including
[ST_MakeBox2D](st_makebox2d.md) and [ST_Box2DFromGeoHash](st_box2dfromgeohash.md)
results, or a geometry whose envelope defines the view. Corners can be
given in either order. Geometry bounds use external XY coordinates.
No reprojection is performed. An empty bounds geometry gives NULL.

Processes lines, polygons and their multi forms in XY order. Other
types, including geometry collections, are unchanged. The default
hint is false. Set it to true only for a Cartesian view with straight
edges to enable additional diagonal tests.

The result preserves the geometry type and SRID. This rendering aid
does not add intersection vertices. It can remove whole components,
leave coordinates outside the view and introduce self-intersections.
For actual clipping use [ST_ClipByBox2D](st_clipbybox2d.md).

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_RemoveIrrelevantPointsForView(ST_GeomFromText('LINESTRING(-3 0,-2 0,-1 0,1 0,4 0,5 0,6 0)'),'BOX(0 0,2 2)'));
```

The result is `LINESTRING(-1 0,1 0,4 0)`.
