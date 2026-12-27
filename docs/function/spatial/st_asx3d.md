# `ST_ASX3D`

## Description

Writes XY geometry as X3D coordinate text or shape fragments.

## Syntax

```sql
ST_AsX3D(g [, maxdecimaldigits [, options]])
```

Decimal precision defaults to 15. A negative precision means zero.
Options default to 0. Add 1 to swap external X and Y. Add 2 to use
GeoCoordinate for lines and faces, which requires EPSG:4326. Combine
both with 3 for latitude first. NULL optional arguments select defaults.

## Return Value

Returns TEXT. A single point yields coordinates. Multiple points use
Polypoint2D. Lines use LineSet or IndexedLineSet. Polygon rings become
separate faces of an IndexedFaceSet, so interior rings do not cut holes
in the rendered surface. Line and face coordinates have zero elevation.
Collections emit Shape elements. Empty geometry returns an empty string.
A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsX3D(ST_Point(121.25,31.5,4326), 2, 1);
-- 31.5 121.25
```
