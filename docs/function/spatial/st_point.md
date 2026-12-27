# `ST_POINT`

## Description

Creates a two-dimensional point with an optional SRID.

## Syntax

```sql
ST_Point(x, y[, srid])
```

## Return Value

Returns a Point. Without the third argument the SRID is 0, as for
[ST_MakePoint](st_makepoint.md). The third argument assigns the SRID
without transforming the coordinates. Use longitude for X and latitude
for Y with SRID 4326. Unknown SRS identifiers and coordinates outside
the geographic range raise errors. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_Point(-122, 37, 4326));
```
