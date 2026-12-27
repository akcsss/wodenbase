# `ST_CATMULLROMSMOOTHING`

## Description

Interpolates lines and polygon rings through their vertices with a Catmull–Rom spline.

## Syntax

```sql
ST_CatmullRomSmoothing(g [, segments])
```

The default is 5 segments per input edge. For lines and polygons, choose
2 through 100. A line needs at least four vertices. A polygon ring needs
four vertices excluding the closing copy. Shorter sequences are unchanged.
A processed sequence with N stored coordinates produces 1 + (N − 1) × segments
coordinates. Line endpoints use extrapolated neighbors and polygon rings wrap
around. Floating-point evaluation at a span endpoint can differ slightly from
the original vertex. Polygon rings copy their first coordinate at the end to
ensure exact closure. The spline can extend outside the original bounding box.

## Return Value

Returns a GEOMETRY with the original SRID. NULL in any argument returns NULL.
Point and MultiPoint inputs are returned unchanged. Components of collections
are processed separately. Smoothing uses planar XY even in geographic systems.
It can change polygon validity. Expanded results are subject to the query memory
budget, a 1,048,576-vertex limit and the connection packet limit.

## Example

```sql
SELECT ST_AsText(ST_CatmullRomSmoothing(ST_GeomFromText('LINESTRING(0 0,1 1,2 4,3 9)'),2));
```

The result is `LINESTRING(0 0,0.5 0.375,1 1,1.5 2.25,2 4,2.5 6.375,3 9)`.
