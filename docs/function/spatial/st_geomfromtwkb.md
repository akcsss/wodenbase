# `ST_GEOMFROMTWKB`

## Description

Decodes a two-dimensional Tiny Well-Known Binary (TWKB) value into a geometry with SRID 0.

## Syntax

```sql
ST_GeomFromTWKB(bytes)
```

Pass binary data or use UNHEX for hexadecimal text. The decoder supports
Point, LineString, Polygon, their multi-geometries and GeometryCollection.
It reads optional lengths, bounding boxes and ID lists. IDs and boxes are
transport metadata and are not copied into the geometry. If the last
coordinate of a ring differs from the first, the decoder closes the ring.

## Return Value

Returns a geometry in external XY order, or NULL for NULL input. Use
[ST_SetSRID](st_setsrid.md) to restore a known SRID. TWKB does not carry
coordinate reference information.

Z and M input, empty points and empty lines inside a MultiLineString
cannot be represented by the current geometry model. The decoder rejects
these inputs. It also rejects truncated fields, overflowing deltas, invalid
counts or lengths, trailing data and nesting beyond the geometry limit.

## Example

```sql
SELECT ST_AsText(ST_GeomFromTWKB(UNHEX('01000204')));
```

The result is `POINT(1 2)`. See [ST_AsTWKB](st_astwkb.md) for encoding.
