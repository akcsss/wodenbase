# `ST_GEOMFROMMARC21`

## Description

Reads geographic bounds from one MARC21/XML record.

## Syntax

```sql
ST_GeomFromMARC21(marc21xml)
```

Use a record element with direct datafield children. Field 034 uses subfields
d, e, f and g for west, east, north and south. Each coordinate uses three
degree digits and optional minutes and seconds. Decimal fractions accept a
period or comma. A leading W, S or minus sign indicates a negative value.
Incomplete bounds, malformed XML, DTDs and external references raise errors.

## Return Value

Returns a GEOMETRY with SRID 0. Coincident bounds yield a point. Other
bounds yield a rectangular polygon, which can be degenerate for a horizontal
or vertical extent. Multiple fields yield a MultiPoint, MultiPolygon or
mixed GeometryCollection in field order. NULL input or a record with no
geographic subfields returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_GeomFromMARC21(
  ST_AsMARC21('SRID=4326;LINESTRING(-74 40,-73 41)')));
-- POLYGON((-74 41,-73 41,-73 40,-74 40,-74 41))
```
