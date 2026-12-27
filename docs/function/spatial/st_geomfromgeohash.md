# `ST_GEOMFROMGEOHASH`

## Description

Returns a geohash cell as a polygon in longitude and latitude.

## Syntax

```sql
ST_GeomFromGeoHash(geohash[, precision])
```

## Return Value

The result has SRID 0. Precision counts leading characters. Omitted, NULL or negative precision uses the entire string. An empty prefix covers the world. An invalid character within the selected prefix raises an error. Only the first argument propagates NULL.

## Example

```sql
SELECT ST_AsText(ST_GeomFromGeoHash('u'));
```
