# `ST_DISTANCESPHERE`

## Description

Returns the minimum spherical distance for two geometries with angular coordinates.

## Syntax

```sql
ST_DistanceSphere(a, b [, radius])
```

## Examples

```sql
SELECT ST_DistanceSphere(POINT(0,0), POINT(1,0));
SELECT ST_DistanceSphere(POINT(0,0), POINT(1,0), 1);
SELECT ST_DistanceSphere(
    ST_GeomFromText('POINT(0 180)',4326),
    ST_GeomFromText('LINESTRING(0 179,0 -179)',4326)
);
```

The first result is about 111195.08 metres. A radius of one returns the
central angle in radians. The third query returns zero at the antimeridian.

## Notes

SRID 0 uses X as longitude and Y as latitude. SRID 4326 follows the
column's SRS axis order (latitude first in default WKT). The two-argument form
can mix these inputs. Longitude must be in [-180,180] and latitude in [-90,90].
Other SRIDs raise an error. SQL NULL propagates. An empty geometry returns NULL in the two-argument form.

Points, lines, polygons with holes, their multi types and collections
use the shorter great-circle arcs. Antipodal edge endpoints are ambiguous.
The two-argument form uses the WGS84 mean radius of 6371008.771415059
metres and rounds distances to eight decimal places. An explicit finite
radius scales the minimum angle directly, including a zero or negative
scale. This overload requires equal SRIDs, accepts point, line and polygon
inputs and their multi types, rejects geometry collections and returns
-1 for an empty supported input. An out-of-range result raises an error.

For SRID 4326, the two-argument form can use a [spatial index](../../spatial-indexes.md#wgs84-radius-searches)
for upper bounds and ascending nearest-neighbor queries with LIMIT.
A custom radius uses scalar evaluation. [ST_DistanceSpheroid](st_distancespheroid.md)
uses an ellipsoid and may give a different order. The MySQL
[ST_Distance_Sphere](st_distance_sphere.md) has its own point-set and
radius rules.
