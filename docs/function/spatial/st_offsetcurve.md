# `ST_OFFSETCURVE`

## Description

Builds a parallel curve on the left or right of directed linework.

## Syntax

```sql
ST_OffsetCurve(line, distance[, options])
```

## Return Value

Positive distances offset to the left and negative distances to the right. Zero distance or empty input preserves the original geometry. Other calls accept LineStrings, MultiLineStrings and collections of lines. Results may have multiple components. The direction of negative offsets depends on the GEOS version. Use space-separated options. `quad_segs` is a positive integer defaulting to 8. `join` is round (default), bevel, mitre or miter. `mitre_limit` or `miter_limit` defaults to 5. Large expansions can exceed the workspace limit. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_OffsetCurve(ST_GeomFromText('LINESTRING(0 0,4 0)'), 1, 'join=bevel quad_segs=4'));
```

## Notes

Uses the [GEOS C library](../../configuration.md#optional-spatial-libraries)
and the external XY plane of the input coordinates. Geographic coordinates
use degrees. Geometry results retain the input SRID and must satisfy its
coordinate range.
