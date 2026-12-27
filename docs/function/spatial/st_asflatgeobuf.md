# `ST_ASFLATGEOBUF`

## Description

Exports a group of rows as a FlatGeobuf v3 file with an optional packed
R-tree. The index belongs to the exported file. Creating it does not
require or change a database spatial index.

## Syntax

```sql
ST_AsFlatGeobuf(source [, create_index [, geometry_name]]
                [ORDER BY sort_expression [ASC | DESC], ...])
  [FILTER (WHERE condition)]
```

## Return Value

Returns a binary BLOB, or NULL when no rows qualify. A NULL or empty
geometry produces a feature with no geometry and retains its attributes.
NULL attributes are absent on that feature.

Use a table name, local alias or `alias.*` to select the visible columns of
one source. Reading the row requires access to those columns. Project
exactly one geometry column in a derived table or CTE to select a subset.
A literal name or parameter must match the geometry column's spelling.
Omitting the name or passing NULL selects the sole geometry column.

The index flag accepts a boolean, 0, 1, NULL or a parameter. By default,
or with NULL or false, feature order follows the aggregate input. Use a
unique aggregate ordering for reproducible output. With true, the writer
orders the features spatially and builds a packed R-tree with fanout 16.

The layer has one XY geometry type and one SRID. Points, lines, polygons,
their multi-geometries and geometry collections are supported. Coordinates
use external XY order, including longitude then latitude for geographic
data. No reprojection is performed. Mixed SRIDs, mixed top-level geometry
types, empty parts in a nonempty geometry and unsupported nesting raise
errors.

Integer properties use signed 16-, 32- or 64-bit fields. A base table
boolean uses a Bool field. FLOAT and DOUBLE retain their widths. Character
strings use UTF-8. DATE, DATETIME and TIMESTAMP use DateTime fields.
TIME and YEAR use strings. Cast unsupported properties such as DECIMAL,
JSON or binary data to text before export. Integers outside the selected
field's range raise an error.

The aggregate buffers features in memory. Query memory and packet limits
apply. DISTINCT and window calls are unsupported. Use [ST_FromFlatGeobuf](st_fromflatgeobuf.md) to read a file and
[ST_FromFlatGeobufToTable](st_fromflatgeobuftotable.md) to create an empty table.

## Example

```sql
SELECT ST_AsFlatGeobuf(t, TRUE, 'g')
FROM (SELECT 7 AS k, ST_Point(121,31,4326) AS g) AS t;
```
