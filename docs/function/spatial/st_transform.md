# `ST_TRANSFORM`

## Description

Transforms a geometry to the target spatial reference system.

## Syntax

```sql
ST_TRANSFORM(geometry, target_srid)
ST_TRANSFORM(geometry, to_proj)
ST_TRANSFORM(geometry, from_proj, target_srid)
ST_TRANSFORM(geometry, from_proj, to_proj)
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry` | Yes | GEOMETRY with a valid SRID | The source geometry |
| `from_proj` | No | Text | Explicit source CRS, overriding the input SRID |
| `to_proj` | For a text target | Text | Destination CRS, producing SRID 0 |
| `target_srid` | For an integer target | Non-negative integer | The target spatial reference system |

## Return Value

Returns a GEOMETRY value; returns `NULL` when any required argument is `NULL`.

## Examples

```sql
SELECT ST_ASTEXT(ST_TRANSFORM(ST_GEOMFROMTEXT('POINT(39.9 116.4)',4326),3857));
```

Result: `POINT(12957588.728337044 4851421.1751833595)` (floating-point formatting may vary in the last digits).

## Notes

- EPSG:4326 uses latitude/longitude axis order for WKT input and default WKT output here. GeoJSON instead supplies longitude/latitude coordinates. Use an explicit SRID-aware constructor to avoid confusing Cartesian POINT coordinates with geographic axes.

- Identity and EPSG:4326 to/from EPSG:3857 are built in. At the poles the forward Web Mercator conversion returns NULL. Additional registered EPSG pairs with projected or degree axes require [PROJ](../../configuration.md#optional-spatial-libraries) and its CRS database. A third options argument after a numeric target returns error 1582.
- The text CRS forms require PROJ. Specify an authority identifier such as
  `EPSG:4326` or a PROJ CRS definition such as `+proj=longlat +datum=WGS84`.
  The two-argument form still treats numeric strings as integer SRIDs.
  A text destination gives SRID 0 even when it names an EPSG code.
  An explicit source CRS accepts external XY values regardless of the
  stored SRID. For example, `ST_Transform(POINT(3,40),'EPSG:4326',3857)`
  returns a point labeled 3857. An unknown source (SRID 0) with only a
  text destination or an explicit text source with integer target 0
  returns NULL. Other positive integer targets must be registered.
- To specify the operation itself, use [ST_TransformPipeline](st_transformpipeline.md)
  or [ST_InverseTransformPipeline](st_inversetransformpipeline.md).
- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

## Related Functions

[`ST_X`](st_x.md), [`ST_Y`](st_y.md), [`ST_LATITUDE`](st_latitude.md), [`ST_LONGITUDE`](st_longitude.md).
