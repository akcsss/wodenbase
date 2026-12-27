# `ST_MAXIMUMINSCRIBEDCIRCLE`

## Description

Finds a largest inscribed circle and a nearest boundary point.

## Syntax

```sql
FROM ST_MaximumInscribedCircle(g) AS c
```

## Return Value

Polygon shells and holes constrain the circle. For line and point inputs, a largest empty circle is computed using the convex hull to constrain the center. The search tolerance uses one thousandth of the larger input extent.

The columns are `center`, `nearest` (points) and `radius` (double). Requires the corresponding [GEOS C API](../../configuration.md#optional-spatial-libraries).

Use in FROM or as a lateral join. Each input produces one row. A NULL argument gives all NULL fields. Empty input gives empty geometry collections for point fields and radius zero. Point results retain the planar SRID. Radius uses the input coordinate units.

## Example

```sql
SELECT ST_AsText(c.center), ST_AsText(c.nearest), c.radius
FROM ST_MaximumInscribedCircle(ST_MakeEnvelope(0,0,4,4)) c;
```
