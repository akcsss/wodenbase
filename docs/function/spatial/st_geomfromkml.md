# `ST_GEOMFROMKML`

## Description

Reads a KML geometry fragment as EPSG:4326.

## Syntax

```sql
ST_GeomFromKML(xml)
```

Supply one UTF-8 geometry fragment. Namespace prefixes are accepted. Complete
map or feature documents, DTDs, linked resources and non-XY coordinates are
unsupported. The parser checks XML nesting, coordinate counts, finite values,
SRID ranges and the query memory budget.

Point, LineString, Polygon and MultiGeometry are supported. The coordinates
element contains longitude,latitude pairs. Polygon boundaries use LinearRing
and are closed if necessary. Collections group compatible simple geometries
and unwrap singletons. For export see [ST_AsKML](st_askml.md).

## Return Value

Returns GEOMETRY or NULL for NULL input. Invalid or unsupported fragments raise an error.

## Example

```sql
SELECT ST_AsEWKT(ST_GeomFromKML('<Point><coordinates>1,2</coordinates></Point>'));
```

The result is `SRID=4326;POINT(1 2)`.
