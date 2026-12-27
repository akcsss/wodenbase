# `ST_FINDEXTENT`

## Description

Computes the exact XY bounding box of a named geometry column in a table or view.

## Syntax

```sql
ST_FindExtent(table_name, column_name)
ST_FindExtent(database_name, table_name, column_name)
```

Use string expressions for the individual names. The two-argument form
uses the current database. Supply the database separately for cross-database
reads. Names are resolved at execution, including prepared statement
parameters. A session temporary table can shadow a persistent table.
An outer query's CTE does not replace a named table.

The lookup checks SELECT privileges on the requested object and uses
the current statement's read view, including row security and the
transaction's own changes. It reads the visible rows, so a call per row
can cause repeated scans. For bounds over a filtered group use
[ST_Extent](st_extent.md) with planar inputs sharing one SRID.

## Return Value

Returns [BOX text](box2d.md) in external XY order without an SRID.
Coordinates from different SRIDs are combined directly. No reprojection
or longitude wrapping is performed. Ensure the inputs have compatible
units. NULL and empty geometries contribute no bounds. An empty result,
an all-empty or all-NULL column, or a NULL name yields NULL.

A missing object, unknown column or non-geometry column raises an error,
including on empty tables. Recursive lookups and views with modifying
stored functions are unsupported. The lookup is unavailable in generated
columns, defaults, check constraints and row security policy expressions.

## Example

```sql
CREATE TABLE map_sites (id INT PRIMARY KEY, g GEOMETRY);
INSERT INTO map_sites VALUES (1, ST_Point(2,4)), (2, ST_Point(5,1));
SELECT ST_FindExtent('map_sites','g');
```

The result is `BOX(2 1,5 4)`.
