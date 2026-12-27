# `ST_SUMMARY`

## Description

Describes the type, SRID flag, components, rings and vertex counts of an XY geometry.

## Syntax

```sql
ST_Summary(geometry)
```

## Return Value

Returns TEXT with one entry per component in traversal order. S in square
brackets denotes a nonzero SRID. The internal WKB carries no cached
bounding box, so this function omits the PostGIS B flag even on indexed
columns. There are no geography, Z or M flags. NULL returns NULL.

## Example

```sql
SELECT ST_Summary(ST_GeomFromEWKT('SRID=4326;LINESTRING(121 31,122 32)'));
-- LineString[S] with 2 points
```
