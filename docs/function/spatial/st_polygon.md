# `ST_POLYGON`

## Description

Builds a polygon with a single exterior ring.

## Syntax

```sql
ST_Polygon(line, srid)
```

## Return Value

Returns a Polygon with the requested SRID. Supply a closed LineString of at least four vertices including the repeated start. The SRID labels the external XY coordinates without transforming them. The coordinates must be valid in that SRS. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_Polygon(ST_GeomFromText('LINESTRING(0 0,1 0,0 1,0 0)'), 4326));
```
