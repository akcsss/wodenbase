# `ST_LENGTHSPHEROID`

## Description

Measures linear length and optionally polygon perimeters in metres.

## Syntax

```sql
ST_LengthSpheroid(geometry)
ST_LengthSpheroid(geometry, spheroid)
```

## Return Value

Returns DOUBLE. The one-argument extension requires SRID 4326, uses WGS84
and sums linear components only. The PostGIS two-argument form also adds
polygon boundaries, including holes. Collections sum their components.
Points and empty inputs contribute zero. Any NULL argument returns NULL.

The explicit spheroid is UTF-8 WKT1 text of the form
`SPHEROID["name",semi_major_axis,inverse_flattening]`. Parentheses are
also accepted. Use a finite positive semi-major axis in metres and
a finite inverse flattening greater than one. The numeric parameters
determine the ellipsoid. Zero inverse flattening raises an error.
Coordinates must represent longitude and latitude in degrees. The SRID
determines axis order. No reprojection is performed.

Use [ST_Length2DSpheroid](st_length2dspheroid.md) to omit polygon rings
when specifying an ellipsoid.

## Examples

```sql
SELECT ST_LengthSpheroid(ST_GeomFromText('LINESTRING(0 0,1 0)',4326));
SELECT ST_LengthSpheroid(ST_GeomFromText('LINESTRING(0 0,1 1)'),
                         'SPHEROID["WGS 84",6378137,298.257223563]');
-- Approximately 156899.568 metres for the second call
```
