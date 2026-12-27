# `ST_YMAX`

## Description

Returns the maximum Y coordinate across all vertices of a geometry.

## Syntax

```sql
ST_YMAX(geometry)
ST_YMAX(box_text)
```

The second form reads the maximum Y coordinate from
`BOX(xmin ymin,xmax ymax)` text, including [Box2D](box2d.md) results.
The corners can be given in either order.

## Return Value

The result is DOUBLE. An empty geometry returns NULL. For geographic input, Y means latitude regardless of the default WKT axis order. Bounds use the supplied vertices, without interpolation along curved edges. Geometry collections include every component. A NULL argument returns NULL.

## Example

```sql
SELECT ST_YMAX(ST_GeomFromText('LINESTRING(-3 5,6 1)'));
```

The result is `5`.
