# `ST_FRECHETDISTANCE`

## Description

Returns the discrete Fréchet distance between two geometries.

## Syntax

```sql
ST_FRECHETDISTANCE(geometry1, geometry2[, fraction])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry1` | Yes | GEOMETRY | The first geometry |
| `geometry2` | Yes | GEOMETRY | The second compatible geometry |
| `fraction` | No | DOUBLE | Maximum accepted value 1. Positive values must exceed 0.001. |

## Return Value

Returns DOUBLE in coordinate units. Empty inputs and SQL NULL give NULL.
Inputs must share an SRID. The two-argument form requires planar
LineStrings. With an explicit fraction, all supported XY geometry types
are accepted, including geographic coordinates in degrees. A positive
fraction splits each segment into `round(1 / fraction)` equal parts.
Nonpositive values use only existing vertices. Sampling preserves vertex
order and never adds a segment between components or rings.

## Examples

```sql
SELECT ST_FRECHETDISTANCE(ST_GEOMFROMTEXT('LINESTRING(0 0,2 2)'),ST_GEOMFROMTEXT('LINESTRING(0 1,2 3)'));
```

Result:

```text
1
```

With a fraction of 0.5 the following distance is 2.5. Without sampling it is 5.

```sql
SELECT ST_FrechetDistance(ST_GeomFromText('LINESTRING(0 0,10 0)'),
                          ST_GeomFromText('LINESTRING(0 0,5 0,10 0)'), 0.5);
```

## Notes

The minimum is computed over the full discrete grid of sampled vertices.
Some versions of GEOS can return a larger value on complex paths.


- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

- Work can grow with the product of the vertex counts. Fréchet also uses temporary distance state; governed memory and cancellation can reject/interrupt large inputs. Use an appropriate coordinate SRS; these vertex kernels do not provide a general ellipsoidal distance calculation.

## Related Functions

[`ST_HAUSDORFFDISTANCE`](st_hausdorffdistance.md).
