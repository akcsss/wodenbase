# `ST_ASLATLONTEXT`

## Description

Formats a point as latitude followed by longitude.

## Syntax

```sql
ST_AsLatLonText(point [, template])
```

The external coordinates are longitude and latitude in degrees. The function
normalizes values that cross a pole or the antimeridian without transforming
the SRID. Use [ST_Transform](st_transform.md) first for projected coordinates.

Use D for degrees, M for minutes, S for seconds and C for compass direction.
D is required, S requires M and each field can occur once. Repeating a numeric
letter sets a minimum field width. Repeating it after a decimal point specifies
fractional digits (up to 64). Without C, negative angles use a minus sign.
An omitted or empty template uses degrees, minutes, seconds with three decimal
places and the compass direction.

## Return Value

Returns TEXT or NULL for a NULL argument. Non-point inputs and invalid templates raise an error.

## Example

```sql
SELECT ST_AsLatLonText(ST_Point(-3.25,51.5,4326),'D M C');
```

The result is `51 30 N 3 15 W`.
