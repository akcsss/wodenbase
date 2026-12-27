# `ST_FROMFLATGEOBUF`

## Description

Reads FlatGeobuf v3 binary data as a table in the FROM clause. A row type
supplies column names and types. The reader does not scan or change the
template table. Use INSERT SELECT to load a destination table.

## Syntax

```sql
ST_FromFlatGeobuf('table_name', data) AS alias
ST_FromFlatGeobuf(NULL::table_name, data) AS alias
ST_FromFlatGeobuf(X'...') AS alias
```

## Return Value

Each feature yields its zero-based position in the file as an INT, an XY
GEOMETRY with the file SRID, then the attributes in header order. Missing
attributes or geometries return NULL. A NULL file with a declared row type
returns no rows. A packed index can change the order relative to the table
that was exported. Use an attribute to identify the original row.

Use a constant table name, optionally qualified by a database. The
PostGIS spelling `NULL::table_name` is accepted only in this position.
The reader requires SELECT access to the template. The visible columns
must match the file by position, SQL type and integer signedness. Column
names may differ. The data can be a BLOB parameter, variable, binary literal
or a column of a preceding table. For a single hexadecimal literal the
one-argument form infers the schema, including the names id and geom.

The reader accepts XY points, lines, polygons, their multi-geometries and
collections. It uses external XY order and validates the SRID. Unknown
versions, unsupported dimensions or coordinate reference systems, malformed
records and incompatible row types raise errors. Query memory limits apply.
The input is a binary value, not a server file name or URL.

## Example

```sql
SET @data = (SELECT ST_AsFlatGeobuf(t, TRUE)
             FROM (SELECT 7 AS k, ST_Point(121,31,4326) AS g) AS t);
SELECT ST_FromFlatGeobufToTable('test', 'places', @data);
INSERT INTO test.places
SELECT * FROM ST_FromFlatGeobuf(NULL::test.places, @data) AS f;
SELECT id, ST_AsEWKT(geom), k FROM test.places;
-- 0, SRID=4326;POINT(121 31), 7
```
