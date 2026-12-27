# `ST_SIMPLIFY`

## Description

Simplifies a geometry using a tolerance.

## Syntax

```sql
ST_SIMPLIFY(geometry, tolerance [, preserveCollapsed])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry` | Yes | GEOMETRY | The geometry to simplify |
| `tolerance` | Yes | Finite number | Distance in coordinate units |
| `preserveCollapsed` | No | Boolean (0 or 1) | Retain collapsed lines and a minimal exterior ring |

## Return Value

Returns a GEOMETRY with the same SRID. Any NULL argument returns NULL.

## Examples

```sql
SELECT ST_ASTEXT(ST_SIMPLIFY(ST_GEOMFROMTEXT('LINESTRING(0 0, 2 2)'), 0.1));
```

Result: `LINESTRING(0 0,2 2)`.

## Notes

- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

- The two-argument form requires a planar SRS and a positive tolerance. Zero raises error 1210.
- The three-argument form uses Douglas–Peucker in XY coordinate units, including degrees for geographic coordinates. It uses the absolute tolerance. Zero removes redundant collinear vertices. With `FALSE`, a line reduced to two identical endpoints or a polygon losing its exterior ring is dropped. If every component collapses, the result is NULL. With `TRUE`, the endpoints and at least four exterior ring coordinates including closure are kept. Small holes may disappear in either case.
- Simplification can produce invalid topology. Use [ST_SimplifyPreserveTopology](st_simplifypreservetopology.md) for topology preservation or [ST_SimplifyVW](st_simplifyvw.md) for an area threshold.

## Related Functions

[`ST_CENTROID`](st_centroid.md), [`ST_CONVEXHULL`](st_convexhull.md), [`ST_ENVELOPE`](st_envelope.md), [`ST_MAKEENVELOPE`](st_makeenvelope.md).
