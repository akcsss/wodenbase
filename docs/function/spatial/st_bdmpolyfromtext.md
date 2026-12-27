# `ST_BDMPOLYFROMTEXT`

## Description

Builds a multipolygon from multiline boundary text.

## Syntax

```sql
ST_BdMPolyFromText(wkt, srid)
```

The input must be a MULTILINESTRING in WKT. Multiple connected lines
can form one ring. Nested rings can form holes. The integer SRID is
applied to external XY coordinates. An EWKT prefix produces a warning
and the explicit SRID takes precedence.

An empty input returns a typed empty result. Nonempty linework that
forms no faces returns NULL. Building faces requires the GEOS BuildArea
API. See [ST_BuildArea](st_buildarea.md).

Even a single face produces a multipolygon. For the single-polygon
form use [ST_BdPolyFromText](st_bdpolyfromtext.md).

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_BdMPolyFromText('MULTILINESTRING((0 0,2 0,2 2,0 0))',0));
```

The result is `MULTIPOLYGON(((0 0,2 2,2 0,0 0)))`.
