# `ST_GENERATEPOINTS`

## Description

Samples points inside a polygon or multipolygon in planar XY coordinates.
This PostGIS extension does not require GEOS. Geographic coordinates use
longitude and latitude in degrees, so sampling does not weight by surface
area on an ellipsoid.

## Syntax

```sql
ST_GeneratePoints(g, count [, seed])
```

## Return Value

Returns a MultiPoint with the input SRID. With a positive integer seed,
the same input and arguments reproduce the same sequence. Without a seed,
each evaluation uses fresh random state. Both integer arguments must fit
a signed 32-bit integer. A NULL argument, empty polygonal input or
nonpositive count returns NULL for otherwise valid arguments.

The sampler divides the count among polygons by area, allocating remaining
points in descending order of fractional share. Ties follow input order.
Each polygon uses a shuffled grid and excludes hole interiors. A positive
seed restarts the sequence for each polygon. Up to 101 passes can yield
fewer points than requested, including an empty MultiPoint for very thin
polygons. Use valid polygonal input. A zero-area Polygon raises an error.
A MultiPolygon with zero total area returns NULL.

The function rejects non-polygonal inputs and nonpositive explicit seeds.
Limits per call include 1,048,576 requested points, 4,194,304 grid cells
per polygon, and a work budget of 100 million vertex visits estimated from
grid size and sampling attempts. Query memory and packet limits also apply.
Exceeding a resource limit raises an error.

## Example

```sql
SELECT ST_NumGeometries(ST_GeneratePoints(ST_MakeEnvelope(0,0,10,10),4,42));
-- 4
```
