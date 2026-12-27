# `ST_SHIFTLONGITUDE`

## Description

Shifts each external X ordinate between longitude conventions.

## Syntax

```sql
ST_ShiftLongitude(geometry)
```

## Return Value

Adds 360 once to negative X values and subtracts 360 once from values greater than 180. Other ordinates and the SRID are preserved, including in nested collections. The output must satisfy the coordinate range of its SRID. Use SRID 0 for a 0 to 360 degree representation that exceeds the valid longitude range of SRID 4326. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsText(ST_ShiftLongitude(ST_WKTToSQL('LINESTRING(-10 2,190 4)')));
```
