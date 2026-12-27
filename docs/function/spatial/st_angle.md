# `ST_ANGLE`

## Description

Measures the clockwise angle between two directed segments.

## Syntax

```sql
ST_Angle(line1, line2)
ST_Angle(p1, p2, p3[, p4])
```

## Return Value

Returns radians in [0, 2π). Two LineStrings use their first and last vertices. Three points use p2 to p1 and p2 to p3. Four points use p1 to p2 and p3 to p4. Inputs must share an SRID. Zero-length directions and non-lines in the two-argument form return NULL. The other forms require points. A NULL argument returns NULL.

## Example

```sql
SELECT ST_Angle(POINT(0,1), POINT(0,0), POINT(1,0));
```
