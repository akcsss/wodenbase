# `ST_ASENCODEDPOLYLINE`

## Description

Encodes an SRID 4326 LineString or MultiPoint as a polyline string.

## Syntax

```sql
ST_AsEncodedPolyline(geometry[, precision])
```

## Return Value

Coordinates are rounded to the requested decimal places before taking differences. The defaults for omitted and negative precision are both 5. Values from 0 through 13 are supported. The encoded order is latitude followed by longitude. Use the same precision with [ST_LineFromEncodedPolyline](st_linefromencodedpolyline.md). An empty route produces an empty string. Other geometry types, other SRIDs and excessive precision raise an error. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEncodedPolyline(ST_GeomFromEWKT('SRID=4326;LINESTRING(0 0,1 1)'), 0);
```
