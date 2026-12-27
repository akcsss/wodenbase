# `ST_BOUNDINGDIAGONAL`

## Description

Constructs the diagonal of the XY bounding box.

## Syntax

```sql
ST_BoundingDiagonal(geometry[, fits])
```

## Return Value

Returns a LineString from the lower to the upper corner in the input SRID. Polygon bounds use the exterior ring. By default bounds round outwards to single precision where representable. TRUE uses exact coordinates. Empty input gives an empty LineString by default. In exact mode it gives LINESTRING(0 0,0 0), matching PostGIS 3.7.1. The result must satisfy the coordinate limits of its SRID. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_BoundingDiagonal(POINT(0.1,-0.2), TRUE));
```
