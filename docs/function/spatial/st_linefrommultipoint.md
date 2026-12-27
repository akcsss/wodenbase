# `ST_LINEFROMMULTIPOINT`

## Description

Connects the points of a multipoint in their stored order.

## Syntax

```sql
ST_LINEFROMMULTIPOINT(multipoint)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. An empty input returns an empty line. A single point cannot form a valid stored line and raises an error.

## Example

```sql
SELECT ST_AsText(ST_LineFromMultiPoint(ST_GeomFromText('MULTIPOINT(0 0,1 2)')));
```

The result is `LINESTRING(0 0,1 2)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
