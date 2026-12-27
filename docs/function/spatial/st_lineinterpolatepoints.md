# `ST_LINEINTERPOLATEPOINTS`

## Description

Interpolates one or more points at fractional distances along a planar LineString.

## Syntax

```sql
ST_LINEINTERPOLATEPOINTS(linestring, fraction[, repeat])
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `linestring` | Yes | LINESTRING | The source linestring |
| `fraction` | Yes | Numeric value | The fraction along the linestring length |
| `repeat` | No | Boolean | TRUE (1) for repeated positions or FALSE (0) for a single position |

## Return Value

The two-argument form uses the MySQL interval convention. It returns a MultiPoint even for a single position and accepts fractions in (0, 1].

The three-argument form accepts fractions in [0, 1]. FALSE returns a Point. TRUE returns a MultiPoint for multiple positions and a Point for a single position. Zero returns the start point. A nonempty zero-length line repeats its coordinate for every requested position.

Both forms return NULL for an empty line or a NULL argument. The SRID is preserved.

## Examples

```sql
SELECT ST_ASTEXT(ST_LINEINTERPOLATEPOINTS(ST_GEOMFROMTEXT('LINESTRING(0 0, 2 2)'), 0.5));
```

The result is `MULTIPOINT(1 1,2 2)`.

```sql
SELECT ST_AsText(ST_LineInterpolatePoints(ST_WKTToSQL('LINESTRING(0 0,8 0)'), 0.25, FALSE));
```

The result is `POINT(2 0)`.

## Notes

The two-argument form rejects zero and negative zero. On a nonempty zero-length line it returns the repeated coordinate once. Output size is subject to the memory budget. The three-argument form also checks the geometry against `max_allowed_packet`.

## Related Functions

[`ST_LINEINTERPOLATEPOINT`](st_lineinterpolatepoint.md), [`ST_POINTATDISTANCE`](st_pointatdistance.md).
