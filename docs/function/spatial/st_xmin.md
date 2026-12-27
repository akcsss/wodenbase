# `ST_XMIN`

## Description

Returns the minimum X coordinate across all vertices of a geometry.

## Syntax

```sql
ST_XMIN(geometry)
ST_XMIN(box_text)
```

The second form reads the minimum X coordinate from
`BOX(xmin ymin,xmax ymax)` text, including [Box2D](box2d.md) results.
The corners can be given in either order.

## Return Value

The result is DOUBLE. An empty geometry returns NULL. For geographic input, X means longitude regardless of the default WKT axis order. Bounds use the supplied vertices, without interpolation along curved edges. Geometry collections include every component. A NULL argument returns NULL.

## Example

```sql
SELECT ST_XMIN(ST_GeomFromText('LINESTRING(-3 5,6 1)'));
```

The result is `-3`.
