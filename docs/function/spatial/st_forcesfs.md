# `ST_FORCESFS`

## Description

Validates an XY Simple Features geometry and writes it in canonical internal byte order.

## Syntax

```sql
ST_ForceSFS(geometry [, version])
```

## Return Value

Returns GEOMETRY. The default profile is SFS 1.1. A text version starting
with 1.2 selects SFS 1.2. The seven supported XY types belong to both
profiles and retain their coordinates, ordering, nesting and SRID. The
codec rejects curves, extended surfaces and Z/M inputs before conversion.
This function cannot linearize such inputs. Any NULL argument returns NULL.

## Example

```sql
SELECT ST_AsEWKT(ST_ForceSFS(ST_Point(121,31,4326), '1.2'));
-- SRID=4326;POINT(121 31)
```
