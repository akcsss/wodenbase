# `ST_GMLTOSQL`

## Description

Reads GML geometry fragments as an alias of ST_GeomFromGML.

## Syntax

```sql
ST_GMLToSQL(xml [, srid])
```

See [ST_GeomFromGML](st_geomfromgml.md) for supported geometry types and axis rules.

## Return Value

Returns GEOMETRY or NULL for a NULL argument.

## Example

```sql
SELECT ST_AsEWKT(ST_GMLToSQL('<Point><pos>1 2</pos></Point>',3857));
```

The result is `SRID=3857;POINT(1 2)`.
