# `ST_COLLECT`

## Description

Collects a pair of geometries or aggregates geometries over a group or window.

## Syntax

```sql
ST_COLLECT(g1, g2)
ST_COLLECT([DISTINCT] expr) [OVER (window_spec)]
```

## Parameters

| Parameter | Required | Accepted Types | Description |
| --- | --- | --- | --- |
| `expr` | Yes | GEOMETRY or internal SRID + WKB bytes | Geometry to include. |
| `g1`, `g2` | Scalar form | GEOMETRY or internal SRID + WKB bytes | Two geometries in input order. |

## Return Value

The two-argument scalar form returns the other geometry for one NULL input
and NULL for two NULL inputs. Non-NULL inputs must have the same SRID.
Two points, lines or polygons of the same simple type produce a Multi geometry.
An empty line in a pair of lines produces a GeometryCollection because the
MultiLineString codec requires nonempty members. Mixed types and collection
inputs are preserved as two members of a GeometryCollection. Aggregate
modifiers and OVER apply only to the one-argument form.

### Aggregate and window forms

Returns a GEOMETRY collection of non-NULL geometries with a common SRID; compatible homogeneous inputs can form a Multi geometry. Empty or all-NULL input returns SQL NULL. Mixed SRIDs in the same group or frame raise an error. Typed empty members are preserved in a GeometryCollection.

## Examples

```sql
SELECT ST_AsText(ST_Collect(POINT(1,2),POINT(2,3)));
```

The result is `MULTIPOINT(1 2,2 3)`.

```sql
SELECT ST_ASTEXT(ST_COLLECT(g)) FROM (SELECT ST_GEOMFROMTEXT('POINT(1 2)') AS g UNION ALL SELECT ST_GEOMFROMTEXT('POINT(2 3)')) AS t;
```

Result: `MULTIPOINT(1 2,2 3)`.

```sql
SELECT id, ST_NumGeometries(ST_Collect(DISTINCT g) OVER (
  ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW
)) AS n
FROM (SELECT 1 id, POINT(0,0) g UNION ALL SELECT 2, POINT(0,0)
      UNION ALL SELECT 3, POINT(1,1)) AS t ORDER BY id;
```

The counts are 1, 1 and 2.

## Notes

- DISTINCT uses spatial equality within each group or frame. Reversing a line does not create a distinct member.
- A moving frame can require a fresh scan. Input values, collection state and output buffers count against the query memory budget.

## Related Functions

[`JSON_ARRAYAGG`](json_arrayagg.md), [`JSON_OBJECTAGG`](json_objectagg.md), [`GROUP_CONCAT`](group_concat.md), [`GROUPING`](grouping.md).
