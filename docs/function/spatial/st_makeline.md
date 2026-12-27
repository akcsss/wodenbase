# `ST_MAKELINE`

## Description

Builds a LineString from two geometries or from a group of rows.

## Syntax

```sql
ST_MakeLine(a, b)
ST_MakeLine(g [ORDER BY key [ASC | DESC] [, ...]])
```

Point and MultiPoint inputs retain repeated points. LineString and
MultiLineString inputs contribute vertices in component order. If the
first vertex of an incoming line equals the last output vertex, that
first vertex is skipped. Both forms accept matching SRIDs, including
geographic coordinates. The result keeps the SRID.

The two-argument form returns NULL for a NULL argument and rejects
unsupported geometry types. The aggregate skips NULL, polygonal and
GeometryCollection inputs. It returns NULL if no eligible inputs remain.
Eligible empty inputs contribute no vertices. An all-empty line group
returns LINESTRING EMPTY. A result with exactly one vertex raises an
error because nonempty lines require at least two coordinates.

Use an explicit order with a unique tie-breaker to get a reproducible
line. Sort keys follow MySQL comparison and NULL ordering rules. The
aggregate accepts FILTER. DISTINCT, OVER and PostgreSQL geometry arrays
are unsupported. The output is limited to 1,048,576 vertices and the
query memory budget. Ordered groups also retain sort keys and inputs.

## Example

```sql
SELECT ST_AsEWKT(ST_MakeLine(ST_Point(n,0) ORDER BY n DESC)) FROM generate_series(1,3) t(n);
```

The result is `LINESTRING(3 0,2 0,1 0)`.
