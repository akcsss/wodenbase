# `ST_ASGML`

## Description

Writes a GML 2 or GML 3 geometry or bounding box.

## Syntax

```sql
ST_AsGML(g [, maxdecimaldigits [, options]])
ST_AsGML(version, g [, maxdecimaldigits [, options [, prefix [, id]]]])
```

The geometry can be supplied as a geometry value, internal bytes or WKT/EWKT
text. Decimal precision defaults to 15. Negative precision means zero.
Reducing precision can change topology.

The first form uses GML 2. The second accepts version 2 or 3. The prefix
defaults to `gml`. Use an empty string to omit it. The enclosing document
must provide namespace bindings. An optional id is XML-escaped and applied to
GML 3 geometries. NULL precision, option, prefix or id selects its default.

Add these option values together. The default is 0.

| Value | Effect |
| --- | --- |
| 1 | Emit a long CRS URN instead of a short EPSG name. |
| 2 | Omit srsDimension in GML 3. |
| 4 | Use LineString instead of Curve in GML 3. |
| 16 | Reverse XY order in GML 3. |
| 32 | Output Box or Envelope bounds. |

Bit 8 raises an error. For EPSG:4326 use 17 to combine a URN with latitude
first in GML 3. The short CRS form uses external XY by default. Bounds can be
rounded outward. Box and Envelope are output formats only.

## Return Value

Returns TEXT. A NULL geometry returns NULL. Empty geometries return NULL except in bounds mode, which emits an empty element.

## Example

```sql
SELECT ST_AsGML(3,ST_Point(1,2,4326),3,0,'');
```

The result is `<Point srsName="EPSG:4326"><pos srsDimension="2">1 2</pos></Point>`.
