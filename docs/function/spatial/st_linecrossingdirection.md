# `ST_LINECROSSINGDIRECTION`

## Description

Classifies directed crossings of two LineStrings.

## Syntax

```sql
ST_LineCrossingDirection(line1, line2)
```

## Return Value

Returns an integer. Follow line2 across line1. A single crossing to the right gives 1 and to the left gives -1. Multiple crossings with one extra right or left crossing give 2 or -2. Equal nonzero counts give 3 for right first and -3 for left first. Other cases give 0. Segment starts count and ends are excluded. Both inputs must be LineStrings in the same SRID. A NULL argument returns NULL.

## Example

```sql
SELECT ST_LineCrossingDirection(ST_GeomFromText('LINESTRING(0 0,0 4)'), ST_GeomFromText('LINESTRING(-1 1,1 1,-1 3)'));
```
