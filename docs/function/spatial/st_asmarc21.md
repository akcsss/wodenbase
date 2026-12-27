# `ST_ASMARC21`

## Description

Writes geographic bounds as a MARC21/XML record.

## Syntax

```sql
ST_AsMARC21(g [, format])
```

The geometry must use a known geographic SRID. The function uses external
longitude and latitude order. Each top-level member contributes one 034
datafield with west, east, north and south limits in subfields d, e, f and g.
A nested collection contributes a single bounding box. MARC21 carries no SRID.

The default format is `hdddmmss`. Use `hddd.dddddd` for decimal degrees,
`hdddmm.mmmm` for decimal minutes or `hdddmmss.sss` for decimal seconds.
Use 1 to 24 fractional digits of the corresponding letter. A comma may
replace the decimal point. Omit the leading h for signed coordinates.
The sign is preserved for negative values between -1 and 0, including
formats where some PostGIS versions omit it. Fractional minutes and
seconds are rounded only at the requested precision.

## Return Value

Returns TEXT. A NULL argument or an empty geometry with a valid geographic
SRID returns NULL. A nonempty collection containing an empty member raises
an error. Use [ST_GeomFromMARC21](st_geomfrommarc21.md) to read the extents.

## Example

```sql
SELECT ST_AsMARC21(ST_Point(-74.01,40.71,4326), 'hddd.dd');
-- Subfields d and e contain W074.01. Both f and g contain N040.71.
```
