# `ST_BDPOLYFROMTEXT`

## Description

Builds a polygon from multiline boundary text.

## Syntax

```sql
ST_BdPolyFromText(wkt, srid)
```

The input must be a MULTILINESTRING in WKT. Multiple connected lines
can form one ring. Nested rings can form holes. The integer SRID is
applied to external XY coordinates. An EWKT prefix produces a warning
and the explicit SRID takes precedence.

An empty input returns a typed empty result. Nonempty linework that
forms no faces returns NULL. Building faces requires the GEOS BuildArea
API. See [ST_BuildArea](st_buildarea.md).

Multiple output polygons raise an error. In that case use
[ST_BdMPolyFromText](st_bdmpolyfromtext.md).

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_BdPolyFromText('MULTILINESTRING((0 0,2 0,2 2,0 0))',3857));
```

The result is `SRID=3857;POLYGON((0 0,2 2,2 0,0 0))`.
