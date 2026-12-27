# `ST_ASGEOBUF`

## Description

Encodes a set of rows as a binary Geobuf FeatureCollection. This PostGIS
aggregate accepts a table name or a local row alias, including a derived
table or CTE. The alias selects the visible columns of one source in a
join. Reading the row requires access to those columns.

## Syntax

```sql
ST_AsGeobuf(source [, geometry_name] [ORDER BY sort_expression [ASC | DESC], ...])
  [FILTER (WHERE condition)]
```

## Return Value

The result is a BLOB. An empty input group returns NULL. A group with
rows but only NULL geometries produces a collection with keys and no
features. NULL attributes are omitted on individual features.

Use the source name, its alias, or `alias.*`. The optional geometry name
is a string literal, NULL or a parameter. Omission or NULL selects the first
geometry column. Explicit names match the published spelling. Other
geometries are encoded as uppercase hexadecimal EWKB attributes. Integer
and floating-point attributes retain their numeric categories. Binary
strings use a `\x` prefix and lowercase hexadecimal digits. Other values
use their SQL text representation.

The encoder supports XY points, lines, polygons, their multi-geometries
and geometry collections. Geographic coordinates use longitude then
latitude. Geobuf does not carry an SRID. No reprojection is performed.
The group shares a coordinate precision of up to six decimal places.
PostGIS-style precision selection and upward rounding can change coordinates.
Specify a unique aggregate ordering for reproducible feature order.

The group is buffered in memory to choose precision after all inputs
are available. Query memory and packet limits apply. Coordinate or delta
overflow raises an error. DISTINCT and window calls are unsupported.

## Example

```sql
SELECT HEX(ST_AsGeobuf(t, 'g' ORDER BY id))
FROM (SELECT 7 AS id, ST_Point(1,2) AS g) AS t;
-- 0A026964180022120A100A0608001A0202046A02180772020000
```
