# `ST_LENGTH`

## Description

Returns the length of a linear geometry.

## Syntax

```sql
ST_LENGTH(geometry [, unit])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry` | Yes | GEOMETRY matching the function's requirements | The geometry to process |
| `unit` | No | Supported length-unit name | Converts the length to the named unit. SRID 0 has no conversion factor. |

## Return Value

Returns a DOUBLE for LineString or MultiLineString. Each line is measured
separately, with no connecting segment between lines. Other geometry types,
including GeometryCollection, and SQL NULL arguments yield SQL NULL.

Geographic lengths default to metres. The calculation uses the axis order,
angular unit and spheroid of the SRS with a first-order Andoyer approximation.
Very short segments can round to zero, and lengths near antipodal points
can be sensitive to platform math library rounding. For higher-accuracy
WGS84 measurements, see [ST_LengthSpheroid](st_lengthspheroid.md).

Projected lengths default to the SRS linear unit. SRID 0 returns the length
in coordinate units and raises error 3882 if a unit is requested.

## Examples

```sql
SELECT ST_LENGTH(ST_GEOMFROMTEXT('LINESTRING(0 0, 2 2)'));
```

Result: approximately 2.8284271247461903

For SRID 4326 the default coordinate order is latitude, longitude.
This line follows the equator for one degree of longitude.

```sql
SELECT ROUND(ST_LENGTH(ST_GEOMFROMTEXT('LINESTRING(0 0,0 1)',4326),
                       'kilometre'), 6);
-- 111.319491
```

## Notes

- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

## Related Functions

[`ST_AREA`](st_area.md), [`ST_DISTANCE`](st_distance.md), [`ST_DISTANCE_SPHERE`](st_distance_sphere.md).
