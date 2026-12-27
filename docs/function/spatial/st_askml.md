# `ST_ASKML`

## Description

Writes a KML geometry fragment in WGS 84 longitude and latitude.

## Syntax

```sql
ST_AsKML(g [, maxdecimaldigits [, prefix]])
```

The geometry can be supplied as a geometry value, internal bytes or WKT/EWKT
text. Decimal precision defaults to 15. Negative precision means zero.
Reducing precision can change topology.

A known SRID is required. Inputs in another supported SRS are transformed
to EPSG:4326. Additional CRS pairs can require PROJ. Points, lines and polygons
are supported, including Multi geometries. Multi geometries use MultiGeometry.
Nonempty GeometryCollection inputs raise an error. The optional XML prefix
defaults to empty. Supply the namespace binding in the enclosing document.

## Return Value

Returns TEXT. Empty geometries in a known SRS and NULL arguments return NULL.

## Example

```sql
SELECT ST_AsKML(ST_Point(1,2,4326));
```

The result is `<Point><coordinates>1,2</coordinates></Point>`.
