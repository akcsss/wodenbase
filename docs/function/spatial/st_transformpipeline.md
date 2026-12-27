# `ST_TRANSFORMPIPELINE`

## Description

Applies a specified PROJ coordinate operation in the forward direction.

## Syntax

```sql
ST_TransformPipeline(geometry, pipeline [, to_srid])
```

Provide a PROJ operation, a PROJ pipeline or an OGC coordinate operation
URN, for example `urn:ogc:def:coordinateOperation:EPSG::16031`. A CRS name
such as `EPSG:4326` does not specify an operation. Use
[ST_Transform](st_transform.md) to select a conversion from two CRSs.

The input SRID does not select a conversion. The operation receives external
XY coordinates (longitude, latitude for geographic input). Angular inputs
and outputs use degrees. Explicit axis swaps in a PROJ pipeline are honored.
An operation URN can also identify concatenated operations.

The optional integer `to_srid` labels the result without applying another
conversion. Omitting it or specifying a nonpositive value gives SRID 0.
Positive SRIDs must exist in the server registry. Geographic output must
satisfy the target SRS bounds. SQL uses the usual internal axis order when
storing the result. Use [ST_AsEWKT](st_asewkt.md) for external XY output.

Requires [PROJ and local data](../../configuration.md#optional-spatial-libraries).
Input is limited to XY geometry. A missing required grid, invalid operation
or failed coordinate raises an error for the whole geometry.

## Return Value

Returns GEOMETRY or NULL for any NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_TransformPipeline(ST_Point(3,40,4326),'+proj=affine +xoff=10 +yoff=2'));
```

The result is `POINT(13 42)`.

## Related Functions

[ST_InverseTransformPipeline](st_inversetransformpipeline.md)
