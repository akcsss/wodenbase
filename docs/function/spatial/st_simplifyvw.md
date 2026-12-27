# `ST_SIMPLIFYVW`

## Description

Simplifies lines and polygon rings by removing vertices in order of increasing
effective triangle area (Visvalingam–Whyatt). Coordinates are treated as planar
XY values even for a geographic SRID.

## Syntax

```sql
ST_SimplifyVW(geometry, area_threshold)
```

## Return Value

Returns a GEOMETRY with the input SRID. A NULL argument returns NULL.
The finite threshold is in squared coordinate units. Vertices with effective
area equal to the threshold are retained. A nonpositive threshold leaves
the input unchanged.

Points, line endpoints and empty inputs are retained. Exterior rings retain
at least four coordinates including closure. Small holes can disappear.
Collection members are simplified independently. For applications requiring
topology preservation, see [ST_SimplifyPreserveTopology](st_simplifypreservetopology.md).

## Example

```sql
SELECT ST_AsText(ST_SimplifyVW(ST_GeomFromText('LINESTRING(0 0,1 1,2 0)'), 1.1));
```

The result is `LINESTRING(0 0,2 0)`. A threshold of 1 keeps the middle vertex.
