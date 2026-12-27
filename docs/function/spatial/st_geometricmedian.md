# `ST_GEOMETRICMEDIAN`

## Description

Approximates the point minimizing the sum of XY distances to a set of points.

## Syntax

```sql
ST_GeometricMedian(g [, tolerance [, max_iter [, fail_if_not_converged]]])
```

Accepts Point and MultiPoint inputs. Each sample has equal weight, including
repeated points. The iteration starts at the arithmetic mean. The modified
Weiszfeld method stops when the decrease in the sum of distances is strictly
below the tolerance. Distances are planar in coordinate units.

A missing or NULL tolerance uses the larger of 1e-8 and one millionth of the
smaller bounding box dimension. Both tolerance and the integer iteration
limit must be nonnegative. The default limit is 10000. An explicit NULL
limit is an error. Zero iterations gives the initial estimate for a MultiPoint.
If the limit is reached, TRUE in the last argument raises an error. FALSE
(the default) or NULL returns the last estimate.

## Return Value

Returns a POINT with the original SRID. A single Point is unchanged.
NULL input or an empty MultiPoint returns SQL NULL. The geometry type cannot
store the empty point that PostGIS returns for an empty MultiPoint.

## Example

```sql
SELECT ST_AsText(ST_GeometricMedian(ST_GeomFromText('MULTIPOINT(0 0,4 2)')));
```

The result is `POINT(2 1)`.
