# `ST_UNARYUNION`

## Description

Dissolves components with an optional precision grid.

## Syntax

```sql
ST_UnaryUnion(geometry[, grid_size])
```

## Return Value

Returns a geometry with the same SRID. A positive finite grid size uses
the GEOS precision overlay API. For predictable results, use
[ST_ReducePrecision](st_reduceprecision.md) on inputs first. Zero and
negative grid sizes select full precision. The single-argument form
requires a planar SRS. The explicit grid form uses external XY units,
including degrees for geographic coordinates.

## Examples

```sql
SELECT ST_UnaryUnion(ST_GeomFromText('MULTIPOINT((0 0),(0 0))'));
```

## Notes

Requires [GEOS](../../configuration.md#optional-spatial-libraries). Also used by the one-argument [ST_Union](st_union.md) aggregate. SQL NULL propagates for scalar calls. This function is a wodenbase extension.
