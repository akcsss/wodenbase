# `ST_INVERSETRANSFORMPIPELINE`

## Description

Applies the inverse of a specified PROJ coordinate operation.

## Syntax

```sql
ST_InverseTransformPipeline(geometry, pipeline [, to_srid])
```

Supply the same definition used for [ST_TransformPipeline](st_transformpipeline.md).
PROJ runs the operation in reverse. A noninvertible operation raises an error
when a coordinate is transformed. The optional target SRID labels the result
and defaults to 0. The input SRID does not select an operation.

The XY coordinate, angular unit, SRID and local grid rules of
[ST_TransformPipeline](st_transformpipeline.md) apply. Requires
[PROJ](../../configuration.md#optional-spatial-libraries).

## Return Value

Returns GEOMETRY or NULL for any NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_InverseTransformPipeline(POINT(13,42),'+proj=affine +xoff=10 +yoff=2',4326));
```

The result is `SRID=4326;POINT(3 40)`.
