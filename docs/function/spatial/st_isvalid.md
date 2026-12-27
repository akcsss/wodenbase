# `ST_ISVALID`

## Description

Determines whether a geometry is valid.

## Syntax

```sql
ST_IsValid(geometry[, flags])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry` | Yes | GEOMETRY matching the function's requirements | The geometry to process |
| `flags` | No | Integer | Optional [GEOS](../../configuration.md#optional-spatial-libraries) validity flags |

## Return Value

Returns integer 1 for valid topology, 0 for invalid topology, or SQL NULL for SQL NULL input. Invalid binary encoding and SRS validation can raise errors before the topological check.

## Examples

```sql
SELECT ST_ISVALID(ST_GEOMFROMTEXT('POLYGON((0 0, 0 2, 2 2, 0 0))'));
```

Result: 1

## Notes

The one-argument check is built in. Supplying flags selects GEOS. Bit 0
allows self-touching rings that form a hole. Use 0 for ordinary GEOS
validation. See [ST_IsValidReason](st_isvalidreason.md) for diagnostics.


- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

## Related Functions

[`ST_VALIDATE`](st_validate.md), [`ST_ISSIMPLE`](st_issimple.md), [`ST_ISCLOSED`](st_isclosed.md), [`ST_ISEMPTY`](st_isempty.md).
