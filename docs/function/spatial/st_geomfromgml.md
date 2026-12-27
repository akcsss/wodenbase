# `ST_GEOMFROMGML`

## Description

Reads linear XY geometry fragments in GML 2 and GML 3.

## Syntax

```sql
ST_GeomFromGML(xml [, srid])
```

Supply one UTF-8 geometry fragment. Namespace prefixes are accepted. Complete
map or feature documents, DTDs, linked resources and non-XY coordinates are
unsupported. The parser checks XML nesting, coordinate counts, finite values,
SRID ranges and the query memory budget.

Supported inputs include Point, LineString, LinearRing, Polygon, Curve with
contiguous linear segments, a single PolygonPatch in Surface, their Multi
forms and MultiGeometry. Coordinates may use coordinates, coord, pos or
posList. Rings must be closed. Empty points cannot be represented.
Empty multi-geometries retain the collection type and use XY even when
PostGIS infers a Z flag for a fragment without coordinates.

A short `EPSG:code` uses XY. EPSG URNs follow the SRS axis order.
Without a declared SRS the default is SRID 0. A nonzero second argument
overrides the resulting SRID without reprojecting coordinates. Mixed member
SRIDs require a supported transformation to the first declared SRS.
See [ST_AsGML](st_asgml.md) for version-specific output options.

## Return Value

Returns GEOMETRY or NULL for a NULL argument. Invalid or unsupported fragments raise an error.

## Example

```sql
SELECT ST_AsEWKT(ST_GeomFromGML('<Point srsName="EPSG:4326"><pos>1 2</pos></Point>'));
```

The result is `SRID=4326;POINT(1 2)`.
