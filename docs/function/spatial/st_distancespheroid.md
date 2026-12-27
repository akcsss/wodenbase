# `ST_DISTANCESPHEROID`

## Description

Measures minimum distance in metres on WGS84 or a specified ellipsoid.

## Syntax

```sql
ST_DistanceSpheroid(a, b)
ST_DistanceSpheroid(a, b, spheroid)
```

## Examples

```sql
SELECT ST_DistanceSpheroid(ST_GeomFromText('POINT(0 0)',4326), ST_GeomFromText('POINT(0 1)',4326));
```

```sql
SELECT ST_DistanceSpheroid(ST_GeomFromText('POINT(61 0)',4326),
                          ST_GeomFromText('LINESTRING(60 -45,60 45)',4326));
```

The result is about 757228.528 metres. The line curves north of both endpoints.

## Notes

The two-argument WGS84 extension accepts points, lines, polygons with holes, their multi types and geometry
collections. An empty input returns NULL. Point sets use the minimum over
WGS84 inverse distances. For linear and areal components, edge contacts,
containment and closest locations use shorter great-circle arcs. The final
inverse distance between those locations uses the WGS84 ellipsoid.
For multi-geometries and collections the result is the minimum of those
inverse distances across component pairs. A polygon and its holes form a
single component.
This convention can differ from minimizing distance along an ellipsoidal
geodesic. Antipodal edge endpoints are ambiguous and raise an error.

[Spatial indexes](../../spatial-indexes.md#wgs84-radius-searches) can
accelerate two-argument upper bounds and ascending nearest-neighbor orders with LIMIT.

The two-argument form requires SRID 4326 with latitude first in default
WKT axis order. Both forms propagate SQL NULL.

The three-argument form requires matching SRIDs and accepts points, lines,
polygons and their multi types. A GeometryCollection raises an error.
An empty operand returns -1. The explicit model applies to the final
inverse distance as well as distances between points. This form uses
general SQL evaluation without WGS84 index bounds.

The explicit spheroid is UTF-8 WKT1 text of the form
`SPHEROID["name",semi_major_axis,inverse_flattening]`. Parentheses are
also accepted. Use a finite positive semi-major axis in metres and
a finite inverse flattening greater than one. The numeric parameters
determine the ellipsoid. Zero inverse flattening raises an error.
Coordinates must represent longitude and latitude in degrees. The SRID
determines axis order. No reprojection is performed.

```sql
SELECT ST_DistanceSpheroid(POINT(0,0),POINT(1,0),
                           'SPHEROID["Mars",3396000,169.8]');
-- Approximately 59271.381 metres
```
