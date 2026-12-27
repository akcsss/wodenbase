# `ST_LINEFROMENCODEDPOLYLINE`

## Description

Decodes an encoded polyline into an SRID 4326 LineString.

## Syntax

```sql
ST_LineFromEncodedPolyline(text[, precision])
```

## Return Value

Use the precision used by [ST_AsEncodedPolyline](st_asencodedpolyline.md). Omitted or negative precision uses 5 decimal places. Values from 0 through 13 are supported. The empty string represents an empty line. A single vertex, incomplete coordinate pair, invalid byte, oversized integer or out-of-range coordinate raises an error. Use bound parameters for strings containing backslashes. A NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_LineFromEncodedPolyline('??AA', 0));
```
