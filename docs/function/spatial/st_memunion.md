# `ST_MEMUNION`

## Description

Unions geometries incrementally within each group.

## Syntax

```sql
ST_MemUnion(g [ORDER BY key [ASC | DESC] [, ...]])
```

Each non-NULL geometry is combined with the current result. Without an
ORDER BY, this aggregate retains the running geometry, which may grow
with the number of disjoint components. With ORDER BY, the aggregate
also stores the inputs and sort keys until the group is complete.
The aggregate accepts FILTER. DISTINCT and OVER are unsupported.

Combining two nonempty geometries requires [GEOS](../../configuration.md#optional-spatial-libraries).
The operation uses planar XY topology, including for geographic input.
It does not reproject or wrap coordinates. All inputs must have the same
SRID. Each binary overlay is limited to 1,048,576 input vertices in
total and 1,048,576 output vertices. Query memory limits also apply.

## Return Value

Returns GEOMETRY with the input SRID, or NULL if there are no non-NULL
inputs. One input is preserved. Empty geometries are neutral when
combined with nonempty ones. Combining two empties preserves the second
type. Component ordering can depend on input order.

## Example

```sql
SELECT ST_AsEWKT(ST_MemUnion(ST_Point(n,0) ORDER BY n)) FROM generate_series(1,2) t(n);
```

The result is `MULTIPOINT(1 0,2 0)`.
