# `ST_DFULLYWITHIN`

## Description

Tests whether a distance buffer around the first geometry covers the second.

## Syntax

```sql
ST_DFullyWithin(geometry1, geometry2, distance)
```

## Return Value

Returns 1 for coverage and 0 otherwise. Input order matters. The boundary counts. Empty inputs return 0. Use the same SRID and a finite nonnegative distance. The buffer uses eight segments per quadrant. At distance zero a point or line has an empty buffer. This follows the PostGIS 3.5 and later definition. A point at exactly the requested distance may fall outside the polygonal approximation. A NULL argument returns NULL.

## Example

```sql
SELECT ST_DFullyWithin(ST_GeomFromText('LINESTRING(0 0,10 0)'), POINT(5,1), 1);
```

## Notes

Uses the [GEOS C library](../../configuration.md#optional-spatial-libraries)
and the external XY plane of the input coordinates. Geographic coordinates
use degrees. Geometry results retain the input SRID and must satisfy its
coordinate range.
