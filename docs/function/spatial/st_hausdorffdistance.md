# `ST_HAUSDORFFDISTANCE`

## Description

Returns the discrete Hausdorff distance between two geometries.

## Syntax

```sql
ST_HAUSDORFFDISTANCE(geometry1, geometry2[, fraction])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geometry1` | Yes | GEOMETRY | The first geometry |
| `geometry2` | Yes | GEOMETRY | The second compatible geometry |
| `fraction` | No | DOUBLE | Positive sampling fraction up to 1. |

## Return Value

Returns DOUBLE in coordinate units. Empty inputs and SQL NULL give NULL.
Inputs must share an SRID. With two arguments, both inputs must be planar
LineStrings and the calculation compares vertices to vertices.

The three-argument form accepts all supported XY geometry types. It samples
each segment in `round(1 / fraction)` equal parts, up to 4,294,967,295
parts. Each sample uses the distance to the nearest point or segment of
the other geometry. For polygons this includes exterior and interior ring
segments. The maximum over both directions is the result. Geographic
coordinates use degrees. Small fractions increase the amount of work.

## Examples

```sql
SELECT ST_HAUSDORFFDISTANCE(ST_GEOMFROMTEXT('LINESTRING(0 0,2 2)'),ST_GEOMFROMTEXT('LINESTRING(0 1,2 3)'));
```

Result:

```text
1
```

The following lines trace the same segment. The three-argument call returns
0 because the middle point lies on the first line. The two-argument call
returns 5 because it considers only vertices.

```sql
SELECT ST_HausdorffDistance(ST_GeomFromText('LINESTRING(0 0,10 0)'),
                            ST_GeomFromText('LINESTRING(0 0,5 0,10 0)'), 1);
```

## Notes

- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

- Work can grow with the product of the vertex counts. Fréchet also uses temporary distance state; governed memory and cancellation can reject/interrupt large inputs. Use an appropriate coordinate SRS; these vertex kernels do not provide a general ellipsoidal distance calculation.

## Related Functions

[`ST_FRECHETDISTANCE`](st_frechetdistance.md).
