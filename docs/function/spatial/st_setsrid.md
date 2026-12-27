# `ST_SETSRID`

## Description

Assigns an SRID to a geometry while preserving its external X and Y coordinates.

## Syntax

```sql
ST_SETSRID(geometry, srid)
```

## Return Value

This extension uses the two-argument [ST_SRID](st_srid.md) setter. A change in axis order can change the default WKT output. The target SRS must exist and geographic coordinates must be in range. Use [ST_Transform](st_transform.md) to reproject coordinates. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_SetSRID(ST_MakePoint(-73.5, 40), 4326));
```

The result is `POINT(40 -73.5)`.
