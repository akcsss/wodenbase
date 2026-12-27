# `ST_LINEEXTEND`

## Description

Extends a line along its end and start segments.

## Syntax

```sql
ST_LINEEXTEND(line, forward [, backward])
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. Distances are nonnegative coordinate units. The backward distance defaults to zero. Repeated endpoint vertices are preserved and skipped when finding a direction. A constant line remains unchanged. An empty line returns NULL.

## Example

```sql
SELECT ST_AsText(ST_LineExtend(ST_GeomFromText('LINESTRING(0 0,2 0)'),1,2));
```

The result is `LINESTRING(-2 0,0 0,2 0,3 0)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
