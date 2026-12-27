# `ST_ASSVG`

## Description

Writes SVG point attributes or path data with inverted Y coordinates.

## Syntax

```sql
ST_AsSVG(g [, relative [, maxdecimaldigits]])
```

The geometry can be supplied as a geometry value, internal bytes or WKT/EWKT
text. Decimal precision defaults to 15. Negative precision means zero.
Reducing precision can change topology.

Zero or omitted `relative` emits absolute coordinates. A nonzero value uses
relative line segments after an absolute move. Point attributes are cx and cy
in absolute mode and x and y in relative mode. Polygon rings use a close-path
command. Multipoint members use commas and collection members use semicolons.

## Return Value

Returns TEXT, an empty string for empty input, or NULL for any NULL argument.

## Example

```sql
SELECT ST_AsSVG(ST_GeomFromText('LINESTRING(0 0,4 4,4 0)'),1,2);
```

The result is `M 0 0 l 4 -4 0 4`.
