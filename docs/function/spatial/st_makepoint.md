# `ST_MAKEPOINT`

## Description

Constructs a two-dimensional point with SRID 0 from numeric X and Y coordinates.

## Syntax

```sql
ST_MAKEPOINT(x, y)
```

## Return Value

This extension is an alias for [POINT](point.md). Supply both coordinates. The three- and four-coordinate forms for Z and M are unsupported. For WGS84, pass longitude first and assign SRID 4326 with [ST_SetSRID](st_setsrid.md). A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_MakePoint(-73.5, 40));
```

The result is `POINT(-73.5 40)`.
