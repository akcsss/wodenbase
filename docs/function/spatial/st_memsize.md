# `ST_MEMSIZE`

## Description

Returns the byte length of a validated internal geometry value.

## Syntax

```sql
ST_MemSize(geometry)
```

## Return Value

Returns an integer counting the four-byte SRID prefix and WKB payload.
This excludes allocator capacity, table storage overhead and spatial
indexes. PostGIS uses a different geometry representation and reports
different sizes. A NULL argument returns NULL.

## Example

```sql
SELECT ST_MemSize(POINT(1,2));
-- 25
```
