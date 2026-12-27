# `ST_FROMFLATGEOBUFTOTABLE`

## Description

Creates an empty table from the schema of a FlatGeobuf v3 BLOB. Load
the features separately with [ST_FromFlatGeobuf](st_fromflatgeobuf.md).

## Syntax

```sql
SELECT ST_FromFlatGeobufToTable(database_name, table_name, data);
```

## Return Value

A successful call returns one NULL. A NULL argument returns NULL without
creating a table. Use a standalone SELECT with literals, bound parameters
or session variables. The input may also be supplied with UNHEX.

The first two columns are id INT and geom GEOMETRY. File attributes follow
in header order. Integers retain signedness and width. Bool, Float, Double,
String, DateTime, Binary and Json map to BOOLEAN, FLOAT, DOUBLE, LONGTEXT,
DATETIME(6), LONGBLOB and JSON respectively. RFC 3339 timestamps with an
offset are normalized to UTC. Fractional seconds must fit microsecond
precision. Duplicate names, including a conflict with id or geom, raise
an error. Rename a conflicting attribute before export or specify an
existing row type when reading.

The entire file is checked before issuing CREATE TABLE. The normal CREATE
privilege, metadata locks and implicit commit rules apply. An existing
table is never replaced. The file index is not a database index.

## Example

```sql
SET @data = (SELECT ST_AsFlatGeobuf(t)
             FROM (SELECT 7 AS k, ST_Point(1,2) AS g) AS t);
SELECT ST_FromFlatGeobufToTable('test', 'imported', @data);
SELECT COUNT(*) FROM test.imported;
-- 0
```
