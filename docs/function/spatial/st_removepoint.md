# `ST_REMOVEPOINT`

## Description

Removes a vertex at a zero-based position.

## Syntax

```sql
ST_REMOVEPOINT(line, position)
```

## Return Value

Returns a geometry with the first input’s SRID. A NULL argument returns NULL. The position must be nonnegative and in range. At least two vertices must remain.

## Example

```sql
SELECT ST_AsText(ST_RemovePoint(ST_GeomFromText('LINESTRING(0 0,2 0,2 2,0 0)'),1));
```

The result is `LINESTRING(0 0,2 2,0 0)`.

See [coordinate editing](README.md#coordinate-editing) for axes, units and validity checks.
