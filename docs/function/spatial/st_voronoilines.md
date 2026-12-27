# `ST_VORONOILINES`

## Description

Builds Voronoi edges from input vertices.

## Syntax

```sql
ST_VoronoiLines(g[, tolerance[, extend_to]])
```

## Return Value

The default tolerance is zero. A positive distance can merge sites. An optional geometry in the same SRS can extend the diagram envelope. NULL for extend_to uses the default extent. NULL tolerance is invalid. A single point gives an empty collection. Empty edges for coincident sites are represented as MULTILINESTRING EMPTY.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_AsText(ST_VoronoiLines(ST_GeomFromText('MULTIPOINT(0 0,1 1)')));
```
