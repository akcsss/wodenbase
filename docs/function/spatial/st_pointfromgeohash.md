# `ST_POINTFROMGEOHASH`

## Description

Constructs a point from a geohash.

## Syntax

```sql
ST_POINTFROMGEOHASH(geohash[, srid])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `geohash` | Yes | String | The geohash to decode |
| `srid` | No | Non-negative integer | The SRID of the resulting point |

## Return Value

The one-argument extension returns the exact cell center in XY order with SRID 0.
An empty geohash selects the center of the world.

With an explicit SRID, the MySQL form returns a POINT using the same cell-bounded
rounding as ST_LONGFROMGEOHASH and ST_LATFROMGEOHASH. This form requires a
nonempty geohash. SRID 0 uses longitude and latitude. EPSG:4326 uses latitude
and longitude. Assigning an SRID does not transform the coordinates.
A NULL argument returns NULL.

## Examples

```sql
SELECT ST_ASTEXT(ST_POINTFROMGEOHASH('wx4fbxxf',0));
```

Result:

```text
POINT(116.4 39.9)
```

## Notes

- See [spatial inputs and diagnostics](README.md#spatial-inputs-and-diagnostics) for encoding, SRID, empty-geometry, and geometry-type rules.

## Related Functions

[`ST_GEOHASH`](st_geohash.md), [`ST_LATFROMGEOHASH`](st_latfromgeohash.md), [`ST_LONGFROMGEOHASH`](st_longfromgeohash.md).
