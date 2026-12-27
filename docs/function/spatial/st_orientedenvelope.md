# `ST_ORIENTEDENVELOPE`

## Description

Finds a minimum-area enclosing rectangle at any angle.

## Syntax

```sql
ST_OrientedEnvelope(g)
```

## Return Value

A collinear input gives a line, a single point gives a point, and an empty input gives an empty polygon. Multiple equally small rectangles may be valid.

Requires a planar SRS and the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries). Geometry outputs retain the input SRID. A NULL geometry returns NULL.

## Example

```sql
SELECT ST_Area(ST_OrientedEnvelope(ST_MakeEnvelope(0,0,2,3)));
```
