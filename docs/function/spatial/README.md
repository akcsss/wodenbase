# Spatial Functions

## Overview

See [spatial data types](../../data-types.md#9-spatial-types) for GEOMETRY
storage and type constraints. Use the appropriate [WKT](st_geomfromtext.md),
[WKB](st_geomfromwkb.md), or [GeoJSON](st_geomfromgeojson.md) constructor for
external values. Check each function's parameters, return value, and notes for
geometry-type requirements, NULL and empty inputs, SRID restrictions, and errors.

[Setting an SRID](st_srid.md) and [transforming coordinates](st_transform.md)
are separate operations. See [MySQL compatibility](../../mysql80-compatibility.md)
for the overall GIS support boundary and [spatial indexes](../../spatial-indexes.md)
for candidate filtering and exact predicate checks.

## Coordinate editing

Coordinate edits use external X/Y order, including longitude and latitude for
geographic inputs. Distances and offsets use coordinate units. A point used
as a vertex, scale factor or center supplies its X/Y values even if its SRID
differs. Use [ST_Transform](st_transform.md) first if the point needs
reprojection. The output retains the first geometry's SRID. Geographic
coordinates outside the SRS limits and non-finite results raise errors.

Line editing uses zero-based positions. [ST_PointN](st_pointn.md) uses
one-based positions. Only ST_SetPoint accepts arbitrary valid negative
positions. ST_AddPoint accepts -1 to append. A nonempty line must retain
at least two vertices. Ring orientation is evaluated in coordinate space,
including inside collections. Check topology separately with
[ST_IsValid](st_isvalid.md) after editing.

### Reading edited points

[ST_X](st_x.md) and [ST_Y](st_y.md) read the first and second SRS axes.
For EPSG:4326, use [ST_Longitude](st_longitude.md) and
[ST_Latitude](st_latitude.md) to name the coordinates explicitly.
For example, this query returns longitude 121 and latitude 32.

```sql
SELECT ST_Longitude(ST_Translate(g, 1, 2)),
       ST_Latitude(ST_Translate(g, 1, 2))
FROM (SELECT ST_GeomFromEWKT('SRID=4326;POINT(120 30)') AS g) AS points;
```

The vector executor can reuse constant numeric parameters for a batch
of points. It supports up to four nested edits using ST_Translate,
ST_Scale, ST_Affine, ST_Rotate, ST_RotateZ and ST_TransScale.
Each intermediate point must remain finite and within the SRS limits,
even when a later edit would put it back in range. Other shapes and
overloads retain the usual SQL evaluation rules.

For a [spatial index](../../spatial-indexes.md) query, keep the indexed
column unmodified and edit the search point when that preserves the
intended distance. A scale or shear can change distances and nearest
neighbors.

## Geographic predicates, tiles and analysis

The WGS84 extensions take SRID 4326 geometries. For a geography perimeter
use [ST_PerimeterSpheroid](st_perimeterspheroid.md). For contact use
[ST_IntersectsSpheroid](st_intersectsspheroid.md). This function applies
a spherical tolerance of 0.00001 m even for pairs of points.
[ST_CoversSpheroid](st_coversspheroid.md) includes polygon hole boundaries.
Migration tests against PostGIS 3.7.1 showed differences for points
separated by about 0.0000056 m and for a point on a hole vertex.
[Intersection](st_intersectionspheroid.md) and [buffer](st_bufferspheroid.md)
use local UTM projections. Check their input limits before migrating a query.

For a vector tile, transform input into the same projected SRS as the
tile envelope and pass explicit ID and attribute expressions to the aggregate.

```sql
SELECT ST_AsMVT(ST_AsMVTGeom(g, ST_TileEnvelope(8, 130, 88)),
                'roads', 4096, id, JSON_OBJECT('class', category))
FROM roads_3857;
```

[ST_AsFlatGeobuf](st_asflatgeobuf.md) exports an XY layer with typed
attributes and an optional packed R-tree.
[ST_FromFlatGeobufToTable](st_fromflatgeobuftotable.md) creates an empty
table and [ST_FromFlatGeobuf](st_fromflatgeobuf.md) reads its features.

[ST_AsGeobuf](st_asgeobuf.md) encodes visible columns of a row source as
a binary FeatureCollection. It supports per-group ordering and filtering.

[ST_AsMVT](st_asmvt.md) builds a binary layer per group. Geometry commands
are encoded as features arrive. Partial groups merge their attribute
dictionaries without converting the features to JSON. The layer name and
extent must agree across nonempty features. A group with no features returns zero
bytes. Use a tile decoder to compare features across implementations,
since dictionary order and protobuf field order can vary.
[ST_MVTFeature](st_mvtfeature.md) exposes the JSON representation of
a single feature for inspection. Pass the geometry itself as the first
argument of ST_AsMVT.

Use [ST_SquareGrid](st_squaregrid.md) or [ST_HexagonGrid](st_hexagongrid.md)
in FROM for a JSON ordinal path and geometry. The path is local to this
result. It does not encode global grid coordinates.

Clustering, minimum spanning tree and polygon coverage windows operate on whole partitions.
Choose a stable order for deterministic clustering. For a streaming input
plan for partition buffering and the cost of geometry operations.
Native GEOS operations can only observe cancellation between calls.
For DBSCAN, distance and intersection clustering windows, finite
little-endian SRID 0 points can be passed to GEOS as one collection
without rebuilding each point. NULL rows keep their original positions.
[ST_CoverageUnion](st_coverageunion.md) takes the input faces directly.
It still checks individual faces and the coverage before returning a result.

```sql
SELECT id, ST_ClusterDBSCAN(g, 50, 3) OVER (PARTITION BY district ORDER BY id)
FROM addresses;
SELECT ST_CoverageEdges(ST_Collect(g), 2) FROM parcels;
```

Window labels are nullable integers. Compare cluster membership across
systems because labels, seed selection and ambiguous border assignments
can vary. Aggregates that group geometries into clusters return a geometry
collection of collections. See [ST_ClusterWithin](st_clusterwithin.md).

## Topology and precision

With [GEOS](../../configuration.md#optional-spatial-libraries), use
[ST_IsValidReason](st_isvalidreason.md) to inspect a defect and
[ST_CleanGeometry](st_cleangeometry.md) to reject repairs that collapse
the input dimension. [ST_UnaryUnion](st_unaryunion.md) can dissolve parts
on a specified grid. [ST_OffsetCurve](st_offsetcurve.md) builds a parallel
line and [ST_SimplifyPolygonHull](st_simplifypolygonhull.md) approximates
a polygon from inside or outside. [ST_DFullyWithin](st_dfullywithin.md)
tests full coverage in argument order.

[ST_GeoHash](st_geohash.md) can compute an enclosing cell for a geometry
or hash its bounding-box center at a requested precision.

## XY measurements

[ST_Area2D](st_area2d.md), [ST_Length2D](st_length2d.md) and
[ST_Perimeter2D](st_perimeter2d.md) measure the corresponding components
of a collection. An empty collection gives zero. [ST_Angle](st_angle.md)
and [ST_LineCrossingDirection](st_linecrossingdirection.md) use external
X/Y order. All these operations use the coordinate plane, including for
longitude and latitude. [ST_FrechetDistance](st_frechetdistance.md)
and [ST_HausdorffDistance](st_hausdorffdistance.md) accept a third argument
to sample each segment before measuring. The three-argument Hausdorff
distance compares samples to the other geometry's points and segments.

## Interchange and expansion

For route data, [ST_AsEncodedPolyline](st_asencodedpolyline.md) and
[ST_LineFromEncodedPolyline](st_linefromencodedpolyline.md) exchange SRID
4326 coordinates. Use the same decimal precision in both calls. For example,
precision 0 encodes a line from (0, 0) to (1, 1) as `??AA`.
[ST_WKTToSQL](st_wkttosql.md) and [ST_WKBToSQL](st_wkbtosql.md) import
ordinary two-dimensional WKT and WKB. The [multi-line](st_multilinefromwkb.md)
and [multi-polygon](st_multipolyfromwkb.md) readers return NULL for a
different geometry type. [ST_ShiftLongitude](st_shiftlongitude.md) changes
longitude conventions while preserving the SRID.

For PostGIS interchange, use ST_GeomFromEWKT or ST_GeomFromEWKB. These
read XY coordinates in longitude-first order for geographic SRIDs. The
ordinary WKT constructor still follows the SRS axis order. Only XY input
is supported. An empty point cannot be stored. Use MBRIntersects for planar
box intersection and ORDER BY ST_Distance with a unique tie key for planar
nearest neighbors. The MySQL logical AND and vector distance operators
retain their own semantics.

```sql
SELECT d.path, ST_AsEWKT(d.geom)
FROM ST_DumpPoints(ST_GeomFromEWKT('SRID=4326;LINESTRING(120 30,121 31)')) AS d;
```

ST_Dump, ST_DumpPoints, ST_DumpSegments, ST_DumpRings and ST_SubdivideRows
are table functions. Use a LEFT JOIN with ON TRUE to retain a source row
that yields no parts. Scalar ST_Subdivide still returns one collection.

## Shape analysis

[ST_Points](st_points.md) preserves the input vertex sequence, including
repeated coordinates. [ST_OrderingEquals](st_orderingequals.md) tests
structural equality. [ST_GeomFromGeoHash](st_geomfromgeohash.md) builds a
cell polygon. [ST_MinimumBoundingCircle](st_minimumboundingcircle.md)
constructs a circumscribed polygon. Read the center and radius directly
with the [ST_MinimumBoundingRadius](st_minimumboundingradius.md) table
function. These functions run without an external library.

With [GEOS configured](../../configuration.md#optional-spatial-libraries),
use [ST_DelaunayTriangles](st_delaunaytriangles.md) for sites or
[ST_TriangulatePolygon](st_triangulatepolygon.md) to respect polygon edges
and holes. [ST_VoronoiPolygons](st_voronoipolygons.md) and
[ST_VoronoiLines](st_voronoilines.md) use vertices as sites.
[ST_MinimumClearance](st_minimumclearance.md) and
[ST_MinimumClearanceLine](st_minimumclearanceline.md) help identify
sensitivity to coordinate changes. Results use planar coordinate units.
For inscribed or obstacle-free circles, use
[ST_MaximumInscribedCircle](st_maximuminscribedcircle.md) or
[ST_LargestEmptyCircle](st_largestemptycircle.md) in FROM. Both return
the center, a nearest point and the radius. During a native operation
cancellation takes effect between library calls.

## Function Reference

| Function | Description |
| --- | --- |
| [`GEOMCOLLECTION`](geomcollection.md) | Constructs a geometry collection from geometry arguments. |
| [`GEOMETRYCOLLECTION`](geometrycollection.md) | Constructs a geometry collection from geometry arguments; an alias of `GEOMCOLLECTION`. |
| [`LINESTRING`](linestring.md) | Constructs a linestring from a sequence of points. |
| [`MBRCONTAINS`](mbrcontains.md) | Determines whether the minimum bounding rectangle of the first geometry contains the second. |
| [`MBRCOVEREDBY`](mbrcoveredby.md) | Determines whether the minimum bounding rectangle of the first geometry is covered by the second. |
| [`MBRCOVERS`](mbrcovers.md) | Determines whether the minimum bounding rectangle of the first geometry covers the second. |
| [`MBRDISJOINT`](mbrdisjoint.md) | Determines whether the minimum bounding rectangles of two geometries are disjoint. |
| [`MBREQUALS`](mbrequals.md) | Determines whether the minimum bounding rectangles of two geometries are equal. |
| [`MBRINTERSECTS`](mbrintersects.md) | Determines whether the minimum bounding rectangles of two geometries intersect. |
| [`MBROVERLAPS`](mbroverlaps.md) | Determines whether the minimum bounding rectangles of two geometries overlap. |
| [`MBRTOUCHES`](mbrtouches.md) | Determines whether the minimum bounding rectangles of two geometries touch. |
| [`MBRWITHIN`](mbrwithin.md) | Determines whether the minimum bounding rectangle of the first geometry is within the second. |
| [`MULTILINESTRING`](multilinestring.md) | Constructs a multilinestring from a sequence of linestrings. |
| [`MULTIPOINT`](multipoint.md) | Constructs a multipoint from a sequence of points. |
| [`MULTIPOLYGON`](multipolygon.md) | Constructs a multipolygon from a sequence of polygons. |
| [`POINT`](point.md) | Constructs a point from X and Y coordinates. |
| [`POLYGON`](polygon.md) | Constructs a polygon from a closed linestring. |
| [`ST_ASENCODEDPOLYLINE`](st_asencodedpolyline.md) | Encodes an SRID 4326 LineString or MultiPoint as a polyline string. |
| [`ST_LINEFROMENCODEDPOLYLINE`](st_linefromencodedpolyline.md) | Decodes an encoded polyline into an SRID 4326 LineString. |
| [`ST_WKTTOSQL`](st_wkttosql.md) | Reads a two-dimensional geometry from well-known text. |
| [`ST_WKBTOSQL`](st_wkbtosql.md) | Reads a two-dimensional geometry from well-known binary. |
| [`ST_MULTILINEFROMWKB`](st_multilinefromwkb.md) | Reads a MultiLineString from two-dimensional WKB. |
| [`ST_MULTIPOLYFROMWKB`](st_multipolyfromwkb.md) | Reads a MultiPolygon from two-dimensional WKB with an optional SRID. |
| [`ST_SHIFTLONGITUDE`](st_shiftlongitude.md) | Shifts each external X ordinate between longitude conventions. |
| [`ST_POINT`](st_point.md) | Creates a two-dimensional point with an optional SRID. |
| [`ST_ANGLE`](st_angle.md) | Measures the clockwise angle between two directed segments. |
| [`ST_AREA2D`](st_area2d.md) | Sums polygon areas in squared coordinate units. |
| [`ST_LENGTH2D`](st_length2d.md) | Sums LineString lengths in coordinate units. |
| [`ST_PERIMETER2D`](st_perimeter2d.md) | Sums polygon ring lengths in coordinate units. |
| [`ST_LINECROSSINGDIRECTION`](st_linecrossingdirection.md) | Classifies directed crossings of two LineStrings. |
| [`ST_POINTINSIDECIRCLE`](st_pointinsidecircle.md) | Tests whether a point lies strictly inside a circle. |
| [`ST_BOUNDINGDIAGONAL`](st_boundingdiagonal.md) | Constructs the diagonal of the XY bounding box. |
| [`ST_POLYGON`](st_polygon.md) | Builds a polygon with a single exterior ring. |
| [`ST_SYMMETRICDIFFERENCE`](st_symmetricdifference.md) | Returns the parts of two geometries outside their intersection. |
| [`ST_AFFINE`](st_affine.md) | Applies a two-dimensional affine matrix to every vertex. |
| [`ST_TRANSLATE`](st_translate.md) | Adds horizontal and vertical offsets to every vertex. |
| [`ST_TRANSSCALE`](st_transscale.md) | Translates all vertices and then scales the translated coordinates. |
| [`ST_ROTATE`](st_rotate.md) | Rotates all vertices counterclockwise about an optional center. |
| [`ST_ROTATEZ`](st_rotatez.md) | Rotates a two-dimensional geometry counterclockwise about the origin. |
| [`ST_SCALE`](st_scale.md) | Multiplies each coordinate by its corresponding scale factor. |
| [`ST_SWAPORDINATES`](st_swapordinates.md) | Exchanges two specified ordinates throughout a geometry. |
| [`ST_FLIPCOORDINATES`](st_flipcoordinates.md) | Exchanges X and Y throughout a geometry. |
| [`ST_LINEFROMMULTIPOINT`](st_linefrommultipoint.md) | Connects the points of a multipoint in their stored order. |
| [`ST_LINEEXTEND`](st_lineextend.md) | Extends a line along its end and start segments. |
| [`ST_ADDPOINT`](st_addpoint.md) | Inserts a vertex before a zero-based position in a linestring. |
| [`ST_SETPOINT`](st_setpoint.md) | Replaces a vertex in a linestring. |
| [`ST_REMOVEPOINT`](st_removepoint.md) | Removes a vertex at a zero-based position. |
| [`ST_SCROLL`](st_scroll.md) | Moves the start of a closed line to an existing vertex. |
| [`ST_ISPOLYGONCW`](st_ispolygoncw.md) | Tests polygon orientation with clockwise outer rings. |
| [`ST_FORCEPOLYGONCW`](st_forcepolygoncw.md) | Orients polygon shells clockwise and holes counterclockwise. |
| [`ST_ISPOLYGONCCW`](st_ispolygonccw.md) | Tests polygon orientation with counterclockwise outer rings. |
| [`ST_FORCEPOLYGONCCW`](st_forcepolygonccw.md) | Orients polygon shells counterclockwise and holes clockwise. |
| [`ST_FORCERHR`](st_forcerhr.md) | Orients outer rings clockwise and holes counterclockwise. |
| [`ST_MAKEPOINT`](st_makepoint.md) | Constructs a two-dimensional point with SRID 0 from numeric X and Y coordinates. |
| [`ST_SETSRID`](st_setsrid.md) | Assigns an SRID to a geometry while preserving its external X and Y coordinates. |
| [`ST_EXPAND`](st_expand.md) | Expands a geometry envelope or an XY box. |
| [`ST_XSIZE`](st_xsize.md) | Returns the X extent of a geometry or box. |
| [`ST_YSIZE`](st_ysize.md) | Returns the Y extent of a geometry or box. |
| [`ST_SUMMARY`](st_summary.md) | Describes the type, SRID flag, components, rings and vertex counts of an XY geometry. |
| [`ST_MEMSIZE`](st_memsize.md) | Returns the byte length of a validated internal geometry value. |
| [`ST_FORCESFS`](st_forcesfs.md) | Validates an XY Simple Features geometry and writes it in canonical internal byte order. |
| [`ST_XMIN`](st_xmin.md) | Returns the minimum X coordinate across all vertices of a geometry. |
| [`ST_XMAX`](st_xmax.md) | Returns the maximum X coordinate across all vertices of a geometry. |
| [`ST_YMIN`](st_ymin.md) | Returns the minimum Y coordinate across all vertices of a geometry. |
| [`ST_YMAX`](st_ymax.md) | Returns the maximum Y coordinate across all vertices of a geometry. |
| [`ST_AREA`](st_area.md) | Returns the area of a polygon or multipolygon. |
| [`ST_ASBINARY`](st_asbinary.md) | Serializes a geometry to WKB. |
| [`ST_ASGEOJSON`](st_asgeojson.md) | Serializes a geometry to GeoJSON. |
| [`ST_ASTEXT`](st_astext.md) | Serializes a geometry to WKT. |
| [`ST_ASWKB`](st_aswkb.md) | Serializes a geometry to WKB; an alias of `ST_ASBINARY`. |
| [`ST_ASWKT`](st_aswkt.md) | Serializes a geometry to WKT; an alias of `ST_ASTEXT`. |
| [`ST_BUFFER`](st_buffer.md) | Builds the region within a distance of a planar geometry. |
| [`ST_UNION`](st_union.md) | Combines two geometries or dissolves a group of geometries. |
| [`ST_UNIONAGG`](st_unionagg.md) | Aggregate alias for the single-argument form of ST_Union. |
| [`ST_INTERSECTION`](st_intersection.md) | Returns the part shared by both geometries. |
| [`ST_DIFFERENCE`](st_difference.md) | Removes the second geometry from the first. |
| [`ST_SYMDIFFERENCE`](st_symdifference.md) | Returns the parts that belong to only one input. |
| [`ST_BUFFER_STRATEGY`](st_buffer_strategy.md) | Creates a strategy token for ST_BUFFER. |
| [`ST_CENTROID`](st_centroid.md) | Returns the centroid of a geometry. |
| [`ST_CONTAINS`](st_contains.md) | Determines whether the first geometry topologically contains the second. |
| [`ST_CONVEXHULL`](st_convexhull.md) | Returns the convex hull of a geometry. |
| [`ST_CROSSES`](st_crosses.md) | Determines whether two geometries topologically cross. |
| [`ST_DIMENSION`](st_dimension.md) | Returns the topological dimension of a geometry. |
| [`ST_DISJOINT`](st_disjoint.md) | Determines whether two geometries are topologically disjoint. |
| [`ST_DISTANCE`](st_distance.md) | Returns the shortest distance between two geometries. |
| [`ST_COVERS`](st_covers.md) | Tests whether every point of b lies inside or on the boundary of a. |
| [`ST_COVEREDBY`](st_coveredby.md) | Tests whether b covers a, including the boundary. |
| [`ST_CONTAINSPROPERLY`](st_containsproperly.md) | Tests whether b lies entirely in the interior of a. |
| [`ST_RELATE`](st_relate.md) | Computes the nine-character DE-9IM intersection matrix or tests a pattern. |
| [`ST_RELATEMATCH`](st_relatematch.md) | Tests a DE-9IM matrix against a nine-character pattern. |
| [`ST_DISTANCESPHERE`](st_distancesphere.md) | Returns the minimum spherical distance for two geometries with angular coordinates. |
| [`ST_DISTANCESPHEROID`](st_distancespheroid.md) | Measures minimum distance in metres on WGS84 or a specified ellipsoid. |
| [`ST_DWITHINSPHEROID`](st_dwithinspheroid.md) | Tests an inclusive WGS84 ellipsoid distance bound in metres. |
| [`ST_AREASPHEROID`](st_areaspheroid.md) | Returns WGS84 ellipsoid area in square metres. |
| [`ST_LENGTH2DSPHEROID`](st_length2dspheroid.md) | Measures only linear components in metres on an explicit ellipsoid. |
| [`ST_LENGTHSPHEROID`](st_lengthspheroid.md) | Measures linear length and optionally polygon perimeters in metres. |
| [`ST_MAKEVALID`](st_makevalid.md) | Repairs a planar geometry using GEOS. |
| [`ST_DFULLYWITHIN`](st_dfullywithin.md) | Tests whether a distance buffer around the first geometry covers the second. |
| [`ST_OFFSETCURVE`](st_offsetcurve.md) | Builds a parallel curve on the left or right of directed linework. |
| [`ST_CLEANGEOMETRY`](st_cleangeometry.md) | Repairs geometry while checking the dimension and result family. |
| [`ST_SIMPLIFYPOLYGONHULL`](st_simplifypolygonhull.md) | Simplifies a polygon or multipolygon to an outer or inner hull. |
| [`ST_UNARYUNION`](st_unaryunion.md) | Dissolves components with an optional precision grid. |
| [`ST_SUBDIVIDE`](st_subdivide.md) | Returns a geometry collection of smaller planar pieces. |
| [`ST_PERIMETERSPHEROID`](st_perimeterspheroid.md) | Sums the WGS84 lengths of exterior and interior polygon rings in metres. |
| [`ST_INTERSECTSSPHEROID`](st_intersectsspheroid.md) | Tests spherical contact with a 0.00001 metre tolerance using minor arcs and the WGS84 mean radius. |
| [`ST_COVERSSPHEROID`](st_coversspheroid.md) | Tests inclusive geographic coverage. |
| [`ST_COVEREDBYSPHEROID`](st_coveredbyspheroid.md) | Tests inclusive geographic coverage with the operands reversed. |
| [`ST_INTERSECTIONSPHEROID`](st_intersectionspheroid.md) | Intersects both geometries in the UTM zone selected from their combined envelope. |
| [`ST_BUFFERSPHEROID`](st_bufferspheroid.md) | Buffers a local geometry in UTM and returns SRID 4326. |
| [`ST_ORIENTEDENVELOPE`](st_orientedenvelope.md) | Finds a minimum-area enclosing rectangle at any angle. |
| [`ST_CONCAVEHULL`](st_concavehull.md) | Computes a concave hull around the input vertices. |
| [`ST_DELAUNAYTRIANGLES`](st_delaunaytriangles.md) | Triangulates input vertices using Delaunay triangulation. |
| [`ST_TRIANGULATEPOLYGON`](st_triangulatepolygon.md) | Triangulates polygon interiors while respecting holes and edges. |
| [`ST_VORONOIPOLYGONS`](st_voronoipolygons.md) | Builds Voronoi cells from input vertices. |
| [`ST_VORONOILINES`](st_voronoilines.md) | Builds Voronoi edges from input vertices. |
| [`ST_SHAREDPATHS`](st_sharedpaths.md) | Separates shared linear paths by direction. |
| [`ST_NORMALIZE`](st_normalize.md) | Reorders coordinates, rings and components into a canonical representation. |
| [`ST_MINIMUMCLEARANCE`](st_minimumclearance.md) | Measures the smallest separation that determines geometric robustness. |
| [`ST_MINIMUMCLEARANCELINE`](st_minimumclearanceline.md) | Returns a line showing the minimum clearance. |
| [`ST_MINIMUMBOUNDINGCIRCLE`](st_minimumboundingcircle.md) | Constructs a polygon around the smallest enclosing circle. |
| [`ST_MINIMUMBOUNDINGRADIUS`](st_minimumboundingradius.md) | Returns the center and radius of the smallest disk containing a planar geometry. |
| [`ST_MAXIMUMINSCRIBEDCIRCLE`](st_maximuminscribedcircle.md) | Finds a largest inscribed circle and a nearest boundary point. |
| [`ST_LARGESTEMPTYCIRCLE`](st_largestemptycircle.md) | Finds a circle whose interior avoids the input obstacles. |
| [`ST_ORDERINGEQUALS`](st_orderingequals.md) | Compares geometry structure and coordinate order. |
| [`ST_GENERATEPOINTS`](st_generatepoints.md) | Samples points in polygons with an optional seed. |
| [`ST_POINTS`](st_points.md) | Extracts all vertices as an ordered multipoint. |
| [`ST_GEOMFROMGEOHASH`](st_geomfromgeohash.md) | Returns a geohash cell as a polygon in longitude and latitude. |
| [`ST_NODE`](st_node.md) | Nodes planar linework at intersections and dissolves duplicate segments. |
| [`ST_SPLIT`](st_split.md) | Splits a geometry with a matching-SRID blade. |
| [`ST_POLYGONIZE`](st_polygonize.md) | Aggregates planar noded linework into a collection of faces. |
| [`BOX2D`](box2d.md) | Returns the XY bounding box of a geometry. |
| [`ST_COMBINEBBOX`](st_combinebbox.md) | Extends an XY bounding box to cover a geometry. |
| [`ST_MAKEBOX2D`](st_makebox2d.md) | Builds a bounding box from two points. |
| [`ST_BOX2DFROMGEOHASH`](st_box2dfromgeohash.md) | Returns the bounding box of a GeoHash cell. |
| [`ST_CLIPBYBOX2D`](st_clipbybox2d.md) | Clips a geometry to a rectangular view. |
| [`ST_REMOVEIRRELEVANTPOINTSFORVIEW`](st_removeirrelevantpointsforview.md) | Removes vertices that do not contribute to a rectangular view. |
| [`ST_BDPOLYFROMTEXT`](st_bdpolyfromtext.md) | Builds a polygon from multiline boundary text. |
| [`ST_BDMPOLYFROMTEXT`](st_bdmpolyfromtext.md) | Builds a multipolygon from multiline boundary text. |
| [`ST_WRAPX`](st_wrapx.md) | Splits geometries at a vertical line and shifts pieces horizontally. |
| [`ST_BUILDAREA`](st_buildarea.md) | Builds polygonal area from closed linework. |
| [`ST_COVERAGEEDGES`](st_coverageedges.md) | Extracts unique edges from a polygon or collection. |
| [`ST_COVERAGEUNION`](st_coverageunion.md) | Aggregates polygonal inputs and dissolves shared boundaries after validating the coverage. |
| [`ST_COVERAGEINVALIDEDGES`](st_coverageinvalidedges.md) | Returns invalid edges or NULL for a valid coverage. |
| [`ST_COVERAGECLEAN`](st_coverageclean.md) | Repairs a polygon coverage. |
| [`ST_COVERAGESIMPLIFY`](st_coveragesimplify.md) | Simplifies shared edges consistently. |
| [`ST_CLUSTERDBSCAN`](st_clusterdbscan.md) | Density clustering counts the geometry itself. |
| [`ST_MINIMUMSPANNINGTREE`](st_minimumspanningtree.md) | Labels selected edges in a minimum spanning forest of line endpoints. |
| [`ST_CLUSTERKMEANS`](st_clusterkmeans.md) | Clusters two-dimensional centroids using deterministic farthest-first seeds. |
| [`ST_CLUSTERINTERSECTINGWIN`](st_clusterintersectingwin.md) | Labels connected components of intersecting geometries. |
| [`ST_CLUSTERWITHINWIN`](st_clusterwithinwin.md) | Labels connected components at a nonnegative planar distance. |
| [`ST_CLUSTERRELATEWIN`](st_clusterrelatewin.md) | Labels components joined by a DE-9IM relation. |
| [`ST_CLUSTERWITHIN`](st_clusterwithin.md) | Aggregates components connected by a nonnegative distance. |
| [`ST_CLUSTERINTERSECTING`](st_clusterintersecting.md) | Aggregates intersecting components into a geometry collection of collections. |
| [`ST_TILEENVELOPE`](st_tileenvelope.md) | Returns an XYZ tile polygon. |
| [`ST_SQUARE`](st_square.md) | Returns a planar square at integer column and row indices. |
| [`ST_HEXAGON`](st_hexagon.md) | Returns a flat-topped regular hexagon with the specified edge length. |
| [`ST_SQUAREGRID`](st_squaregrid.md) | Generates the squares covering a planar bounding box. |
| [`ST_HEXAGONGRID`](st_hexagongrid.md) | Generates hexagons whose bounding boxes overlap the planar input envelope. |
| [`ST_ASMVTGEOM`](st_asmvtgeom.md) | Maps planar input to integer tile coordinates with Y increasing downwards. |
| [`ST_MVTFEATURE`](st_mvtfeature.md) | Returns the JSON representation of one tile feature. |
| [`ST_FROMFLATGEOBUF`](st_fromflatgeobuf.md) | Reads a FlatGeobuf layer as a row source. |
| [`ST_FROMFLATGEOBUFTOTABLE`](st_fromflatgeobuftotable.md) | Creates an empty table from a FlatGeobuf schema. |
| [`ST_ASFLATGEOBUF`](st_asflatgeobuf.md) | Exports a FlatGeobuf layer with an optional spatial index. |
| [`ST_ASGEOBUF`](st_asgeobuf.md) | Encodes a set of rows as a Geobuf FeatureCollection. |
| [`ST_ASMVT`](st_asmvt.md) | Aggregates integer tile geometries into a binary MVT v2 layer. |
| [`ST_ASTWKB`](st_astwkb.md) | Encodes a geometry or a list of geometry and ID pairs as two-dimensional Tiny Well-Known Binary (TWKB). |
| [`ST_ASEWKB`](st_asewkb.md) | Writes external EWKB bytes with an SRID flag for a nonzero SRID. |
| [`ST_ASSVG`](st_assvg.md) | Writes SVG point attributes or path data with inverted Y coordinates. |
| [`ST_ASLATLONTEXT`](st_aslatlontext.md) | Formats a point as latitude followed by longitude. |
| [`ST_ASKML`](st_askml.md) | Writes a KML geometry fragment in WGS 84 longitude and latitude. |
| [`ST_ASMARC21`](st_asmarc21.md) | Writes geographic bounds as a MARC21/XML record. |
| [`ST_GEOMFROMMARC21`](st_geomfrommarc21.md) | Reads geographic bounds from one MARC21/XML record. |
| [`ST_ASX3D`](st_asx3d.md) | Writes XY geometry as X3D coordinate text or shape fragments. |
| [`ST_ASGML`](st_asgml.md) | Writes a GML 2 or GML 3 geometry or bounding box. |
| [`ST_GEOMFROMKML`](st_geomfromkml.md) | Reads a KML geometry fragment as EPSG:4326. |
| [`ST_GEOMFROMGML`](st_geomfromgml.md) | Reads linear XY geometry fragments in GML 2 and GML 3. |
| [`ST_GMLTOSQL`](st_gmltosql.md) | Reads GML geometry fragments as an alias of ST_GeomFromGML. |
| [`ST_ASEWKT`](st_asewkt.md) | Writes WKT with an SRID prefix for nonzero SRIDs. |
| [`ST_ASHEXEWKB`](st_ashexewkb.md) | Writes uppercase hexadecimal EWKB. |
| [`ST_AZIMUTH`](st_azimuth.md) | Returns the clockwise angle from north in radians between two points. |
| [`ST_BOUNDARY`](st_boundary.md) | Returns polygon rings or line endpoints. |
| [`ST_CLOSESTPOINT`](st_closestpoint.md) | Returns a point on the first geometry closest to the second. |
| [`ST_COLLECT`](../aggregate-window/st_collect.md) | Collects a pair of geometries or aggregates rows. |
| [`ST_COLLECTIONEXTRACT`](st_collectionextract.md) | Extracts matching components into a multi-geometry. |
| [`ST_COLLECTIONHOMOGENIZE`](st_collectionhomogenize.md) | Flattens nested collections, groups nonempty components by dimension and unwraps singletons. |
| [`ST_COORDDIM`](st_coorddim.md) | Returns 2 for XY geometries. |
| [`ST_DUMP`](st_dump.md) | Expands nested collections into atomic geometries. |
| [`ST_DUMPPOINTS`](st_dumppoints.md) | Emits vertices in storage order including the final closure vertex. |
| [`ST_DUMPRINGS`](st_dumprings.md) | Emits one polygon per ring of a Polygon. |
| [`ST_DUMPSEGMENTS`](st_dumpsegments.md) | Emits consecutive two-point segments for lines and polygon rings. |
| [`ST_FORCECOLLECTION`](st_forcecollection.md) | Returns a GeometryCollection with the input members. |
| [`ST_GEOMFROMTWKB`](st_geomfromtwkb.md) | Decodes a two-dimensional Tiny Well-Known Binary (TWKB) value into a geometry with SRID 0. |
| [`ST_GEOMFROMEWKB`](st_geomfromewkb.md) | Reads external two-dimensional EWKB bytes. |
| [`ST_GEOMFROMEWKT`](st_geomfromewkt.md) | Reads two-dimensional WKT with an optional SRID=n prefix followed by a semicolon. |
| [`ST_ISCOLLECTION`](st_iscollection.md) | Returns 1 for multi-geometries and geometry collections, including empty ones. |
| [`ST_ISRING`](st_isring.md) | Returns 1 for a simple closed LineString and 0 for other LineStrings. |
| [`ST_ISSIMPLEDETAIL`](st_issimpledetail.md) | Returns JSON with simple, reason, location and srid. |
| [`ST_ISVALIDDETAIL`](st_isvaliddetail.md) | Returns JSON with valid, reason, location and srid. |
| [`ST_ISVALIDREASON`](st_isvalidreason.md) | Reports the cause of invalid topology with an optional location. |
| [`ST_LINELOCATEPOINT`](st_linelocatepoint.md) | Returns the fraction of LineString length at the closest location. |
| [`ST_LINEMERGE`](st_linemerge.md) | Joins connected lines through degree-two nodes. |
| [`ST_LINESUBSTRING`](st_linesubstring.md) | Extracts a LineString interval using fractions between 0 and 1 in ascending order. |
| [`ST_MAKELINE`](st_makeline.md) | Builds a LineString from two geometries or a group of rows. |
| [`ST_MEMUNION`](st_memunion.md) | Unions geometries incrementally within each group. |
| [`ST_MAKEPOLYGON`](st_makepolygon.md) | Builds a polygon from a closed LineString with at least four vertices. |
| [`ST_MULTI`](st_multi.md) | Wraps atomic geometries in their corresponding multi type. |
| [`ST_NDIMS`](st_ndims.md) | Returns the supported coordinate dimension, 2, including for empty geometries. |
| [`ST_NPOINTS`](st_npoints.md) | Counts all vertices, including closure vertices, holes and nested members. |
| [`ST_NRINGS`](st_nrings.md) | Counts exterior and interior polygon rings recursively. |
| [`ST_PERIMETER`](st_perimeter.md) | Sums exterior and interior ring lengths in coordinate units. |
| [`ST_POINTONSURFACE`](st_pointonsurface.md) | Returns a representative interior point of a nonempty geometry. |
| [`ST_PROJECT`](st_project.md) | Offsets a point by a signed distance in coordinate units at a clockwise azimuth from north in radians. |
| [`ST_REDUCEPRECISION`](st_reduceprecision.md) | Reduces precision with topology repair. |
| [`ST_REMOVEREPEATEDPOINTS`](st_removerepeatedpoints.md) | Removes repeated coordinates using a nonnegative tolerance, zero by default. |
| [`ST_REVERSE`](st_reverse.md) | Reverses vertex order within lines and rings, including nested members. |
| [`ST_SEGMENTIZE`](st_segmentize.md) | Inserts equally spaced vertices on segments longer than the positive limit. |
| [`ST_MAXDISTANCE`](st_maxdistance.md) | Returns the largest planar distance between vertices of one or two geometries. |
| [`ST_LONGESTLINE`](st_longestline.md) | Returns a two-point line connecting a farthest pair of vertices. |
| [`ST_SHORTESTLINE`](st_shortestline.md) | Returns a two-point line from the first geometry to the second. |
| [`ST_SIMPLIFYPRESERVETOPOLOGY`](st_simplifypreservetopology.md) | Simplifies using a nonnegative tolerance while preserving the topology of the input geometry. |
| [`ST_SNAP`](st_snap.md) | Snaps to nearby reference vertices within a nonnegative tolerance. |
| [`ST_SNAPTOGRID`](st_snaptogrid.md) | Rounds to a rectangular grid and keeps a typed empty result on full collapse. |
| [`ST_SUBDIVIDEROWS`](st_subdividerows.md) | Emits the immediate pieces of ST_Subdivide. |
| [`ST_ESTIMATEDEXTENT`](st_estimatedextent.md) | Estimates a named geometry column's XY box using a spatial index or column statistics. |
| [`ST_FINDEXTENT`](st_findextent.md) | Computes the exact XY bounding box of a named geometry column in a table or view. |
| [`ST_EXTENT`](st_extent.md) | Aggregates the envelope of a group as a geometry. |
| [`ST_DWITHIN`](st_dwithin.md) | Tests an inclusive planar distance bound (wodenbase extension). |
| [`ST_DISTANCE_SPHERE`](st_distance_sphere.md) | Returns the distance between two geometries on a sphere model. |
| [`ST_ENDPOINT`](st_endpoint.md) | Returns the endpoint of a linestring. |
| [`ST_ENVELOPE`](st_envelope.md) | Returns the minimum bounding rectangle of a geometry. |
| [`ST_EQUALS`](st_equals.md) | Determines whether two geometries are topologically equal. |
| [`ST_EXTERIORRING`](st_exteriorring.md) | Returns the exterior ring of a polygon. |
| [`ST_FRECHETDISTANCE`](st_frechetdistance.md) | Returns the discrete Fréchet distance between two geometries. |
| [`ST_GEOHASH`](st_geohash.md) | Encodes coordinates, a bounding-box center or an enclosing GeoHash cell. |
| [`ST_GEOMCOLLFROMTEXT`](st_geomcollfromtext.md) | Constructs a geometry collection from WKT. |
| [`ST_GEOMCOLLFROMTXT`](st_geomcollfromtxt.md) | Constructs a geometry collection from WKT; an alias of `ST_GEOMCOLLFROMTEXT`. |
| [`ST_GEOMCOLLFROMWKB`](st_geomcollfromwkb.md) | Constructs a geometry collection from WKB. |
| [`ST_GEOMETRYCOLLECTIONFROMTEXT`](st_geometrycollectionfromtext.md) | Constructs a geometry collection from WKT; an alias of `ST_GEOMCOLLFROMTEXT`. |
| [`ST_GEOMETRYCOLLECTIONFROMWKB`](st_geometrycollectionfromwkb.md) | Constructs a geometry collection from WKB; an alias of `ST_GEOMCOLLFROMWKB`. |
| [`ST_GEOMETRYFROMTEXT`](st_geometryfromtext.md) | Constructs a geometry from WKT; an alias of `ST_GEOMFROMTEXT`. |
| [`ST_GEOMETRYFROMWKB`](st_geometryfromwkb.md) | Constructs a geometry from WKB; an alias of `ST_GEOMFROMWKB`. |
| [`ST_GEOMETRYN`](st_geometryn.md) | Returns the Nth geometry in a geometry collection. |
| [`ST_GEOMETRYTYPE`](st_geometrytype.md) | Returns the type name of a geometry. |
| [`ST_GEOMFROMGEOJSON`](st_geomfromgeojson.md) | Constructs a geometry from GeoJSON. |
| [`ST_GEOMFROMTEXT`](st_geomfromtext.md) | Constructs a geometry from WKT. |
| [`ST_GEOMFROMWKB`](st_geomfromwkb.md) | Constructs a geometry from WKB. |
| [`ST_HAUSDORFFDISTANCE`](st_hausdorffdistance.md) | Returns the discrete Hausdorff distance between two geometries. |
| [`ST_INTERIORRINGN`](st_interiorringn.md) | Returns the Nth interior ring of a polygon. |
| [`ST_INTERSECTS`](st_intersects.md) | Determines whether two geometries topologically intersect. |
| [`ST_ISCLOSED`](st_isclosed.md) | Determines whether a linestring or multilinestring is closed. |
| [`ST_ISEMPTY`](st_isempty.md) | Determines whether a geometry is empty. |
| [`ST_ISSIMPLE`](st_issimple.md) | Determines whether a geometry is simple. |
| [`ST_ISVALID`](st_isvalid.md) | Determines whether a geometry is valid. |
| [`ST_LATFROMGEOHASH`](st_latfromgeohash.md) | Decodes the latitude from a geohash. |
| [`ST_LATITUDE`](st_latitude.md) | Returns the latitude of a geographic point. |
| [`ST_LENGTH`](st_length.md) | Returns the length of a linear geometry. |
| [`ST_LINEFROMTEXT`](st_linefromtext.md) | Constructs a linestring from WKT. |
| [`ST_LINEFROMWKB`](st_linefromwkb.md) | Constructs a linestring from WKB. |
| [`ST_LINEINTERPOLATEPOINT`](st_lineinterpolatepoint.md) | Returns the point interpolated along a linestring at a given fraction. |
| [`ST_LINEINTERPOLATEPOINTS`](st_lineinterpolatepoints.md) | Interpolates one or more points at fractional distances along a planar LineString. |
| [`ST_LINESTRINGFROMTEXT`](st_linestringfromtext.md) | Constructs a linestring from WKT; an alias of `ST_LINEFROMTEXT`. |
| [`ST_LINESTRINGFROMWKB`](st_linestringfromwkb.md) | Constructs a linestring from WKB; an alias of `ST_LINEFROMWKB`. |
| [`ST_LONGFROMGEOHASH`](st_longfromgeohash.md) | Decodes the longitude from a geohash. |
| [`ST_LONGITUDE`](st_longitude.md) | Returns the longitude of a geographic point. |
| [`ST_MAKEENVELOPE`](st_makeenvelope.md) | Constructs a rectangular envelope from two corner points. |
| [`ST_MLINEFROMTEXT`](st_mlinefromtext.md) | Constructs a multilinestring from WKT. |
| [`ST_MLINEFROMWKB`](st_mlinefromwkb.md) | Constructs a multilinestring from WKB. |
| [`ST_MPOINTFROMTEXT`](st_mpointfromtext.md) | Constructs a multipoint from WKT. |
| [`ST_MPOINTFROMWKB`](st_mpointfromwkb.md) | Constructs a multipoint from WKB. |
| [`ST_MPOLYFROMTEXT`](st_mpolyfromtext.md) | Constructs a multipolygon from WKT. |
| [`ST_MPOLYFROMWKB`](st_mpolyfromwkb.md) | Constructs a multipolygon from WKB. |
| [`ST_MULTILINESTRINGFROMTEXT`](st_multilinestringfromtext.md) | Constructs a multilinestring from WKT; an alias of `ST_MLINEFROMTEXT`. |
| [`ST_MULTILINESTRINGFROMWKB`](st_multilinestringfromwkb.md) | Constructs a multilinestring from WKB; an alias of `ST_MLINEFROMWKB`. |
| [`ST_MULTIPOINTFROMTEXT`](st_multipointfromtext.md) | Constructs a multipoint from WKT; an alias of `ST_MPOINTFROMTEXT`. |
| [`ST_MULTIPOINTFROMWKB`](st_multipointfromwkb.md) | Constructs a multipoint from WKB; an alias of `ST_MPOINTFROMWKB`. |
| [`ST_MULTIPOLYGONFROMTEXT`](st_multipolygonfromtext.md) | Constructs a multipolygon from WKT; an alias of `ST_MPOLYFROMTEXT`. |
| [`ST_MULTIPOLYGONFROMWKB`](st_multipolygonfromwkb.md) | Constructs a multipolygon from WKB; an alias of `ST_MPOLYFROMWKB`. |
| [`ST_NUMGEOMETRIES`](st_numgeometries.md) | Returns the number of geometries in a geometry collection. |
| [`ST_NUMINTERIORRING`](st_numinteriorring.md) | Returns the number of interior rings of a polygon; an alias of `ST_NUMINTERIORRINGS`. |
| [`ST_NUMINTERIORRINGS`](st_numinteriorrings.md) | Returns the number of interior rings of a polygon. |
| [`ST_NUMPOINTS`](st_numpoints.md) | Returns the number of points in a linestring. |
| [`ST_OVERLAPS`](st_overlaps.md) | Determines whether two geometries topologically overlap. |
| [`ST_POINTATDISTANCE`](st_pointatdistance.md) | Returns the point on a linestring at a given distance from the start point. |
| [`ST_POINTFROMGEOHASH`](st_pointfromgeohash.md) | Constructs a point from a geohash. |
| [`ST_POINTFROMTEXT`](st_pointfromtext.md) | Constructs a point from WKT. |
| [`ST_POINTFROMWKB`](st_pointfromwkb.md) | Constructs a point from WKB. |
| [`ST_POINTN`](st_pointn.md) | Returns the Nth point in a linestring. |
| [`ST_POLYFROMTEXT`](st_polyfromtext.md) | Constructs a polygon from WKT. |
| [`ST_POLYFROMWKB`](st_polyfromwkb.md) | Constructs a polygon from WKB. |
| [`ST_POLYGONFROMTEXT`](st_polygonfromtext.md) | Constructs a polygon from WKT; an alias of `ST_POLYFROMTEXT`. |
| [`ST_POLYGONFROMWKB`](st_polygonfromwkb.md) | Constructs a polygon from WKB; an alias of `ST_POLYFROMWKB`. |
| [`ST_SIMPLIFY`](st_simplify.md) | Simplifies by distance with optional handling of collapsed features. |
| [`ST_CHAIKINSMOOTHING`](st_chaikinsmoothing.md) | Rounds corners of lines and polygon rings using Chaikin subdivision. |
| [`ST_CATMULLROMSMOOTHING`](st_catmullromsmoothing.md) | Interpolates lines and polygon rings through their vertices with a Catmull–Rom spline. |
| [`ST_REMOVESMALLPARTS`](st_removesmallparts.md) | Removes lines and polygon rings whose bounding boxes are too narrow or too short. |
| [`ST_QUANTIZECOORDINATES`](st_quantizecoordinates.md) | Clears low bits of floating-point coordinates according to decimal precision. |
| [`ST_GEOMETRICMEDIAN`](st_geometricmedian.md) | Approximates the point minimizing the sum of XY distances to a set of points. |
| [`ST_SIMPLIFYVW`](st_simplifyvw.md) | Simplifies by effective triangle area. |
| [`ST_SRID`](st_srid.md) | Returns the SRID of a geometry, or returns the geometry with the SRID set. |
| [`ST_STARTPOINT`](st_startpoint.md) | Returns the start point of a linestring. |
| [`ST_SWAPXY`](st_swapxy.md) | Swaps the X and Y coordinates of every point in a geometry. |
| [`ST_TOUCHES`](st_touches.md) | Determines whether two geometries topologically touch. |
| [`ST_INVERSETRANSFORMPIPELINE`](st_inversetransformpipeline.md) | Applies a PROJ coordinate operation in reverse. |
| [`ST_TRANSFORMPIPELINE`](st_transformpipeline.md) | Applies a PROJ coordinate operation in the forward direction. |
| [`ST_TRANSFORM`](st_transform.md) | Transforms a geometry to the target spatial reference system. |
| [`ST_VALIDATE`](st_validate.md) | Returns a topologically valid geometry unchanged, or NULL; no repair/normalization. |
| [`ST_WITHIN`](st_within.md) | Determines whether the first geometry is within the second geometry. |
| [`ST_X`](st_x.md) | Returns the X coordinate of a point, or returns the point with the X coordinate set. |
| [`ST_Y`](st_y.md) | Returns the Y coordinate of a point, or returns the point with the Y coordinate set. |

### Planar constructive functions

With [GEOS configured](../../configuration.md#optional-spatial-libraries),
the four planar set operations use its C API, including mixed collections.
Empty results use an empty geometry collection. Component ordering may vary.
The workspace limits still apply. The built-in implementation has the following scope.

All inputs must be valid and share a non-geographic SRID. The result keeps that SRID. An empty set yields an empty geometry collection. SQL NULL propagates. Overlay accepts points and multipoints, polygon and multipolygon pairs, and line clipping by a polygon. Line overlays retain isolated intersections and subtract collinear overlap intervals. Unsupported combinations raise an error. Intersections include isolated points and shared edges outside any higher-dimensional result. Subtracting a point from a collection removes matching isolated points and preserves lines and polygons. Vertex order, ring orientation and floating-point rounding may differ from MySQL.

The workspace limit is 1,048,576 units per operation. For two inputs of N and M vertices the bound is N + M + N × M. Buffer expansion uses the input vertex count times the greater of 32 and the requested resolution. The query memory budget can reject smaller operations.

## Spatial inputs and diagnostics

Spatial calls accept GEOMETRY values produced by spatial columns/constructors.
The geometry encoding must be valid and its SRID must resolve. Two-input operations
require the same SRID. A GEOMETRY value can have valid encoding but invalid topology;
ST_ISVALID and ST_VALIDATE inspect that topology rather than guaranteeing repair.
SQL NULL, an empty geometry and an unsupported geometry type are distinct inputs.

| Input/result case | Behavior |
| --- | --- |
| SQL NULL ordinary spatial operand | SQL NULL after arity validation |
| NULL member of LINESTRING/POLYGON/Multi/collection constructors | A literal NULL raises 1367. A geometry expression that evaluates to NULL propagates NULL. |
| Empty input to distance/predicates | NULL where no distance/relation exists. ST_EQUALS returns true for two empty geometries and false for one empty geometry. |
| Point/Point ST_TOUCHES or ST_CROSSES | NULL (inapplicable relationship) |
| Wrong type for a component accessor | NULL where inapplicable, or the stated type error |
| Malformed bytes, unknown SRID, mismatched two-input SRIDs | Error |
| Invalid topology in ST_VALIDATE | NULL; valid topology is returned unchanged |

MBR predicates test bounding rectangles. ST predicates test shape topology; boundary
inclusion differs between contains/within and MBR covers/covered-by. A rectangle
relationship is not proof of exact geometry containment.

The supported GIS scope covers geometry construction, properties, Cartesian
measurements, geographic line lengths, topological and MBR predicates, and projection transforms.
Capabilities outside this scope return explicit unsupported errors rather
than silently degraded results:

| Capability | Current support |
| --- | --- |
| Cartesian/projected planar measurements | Supported with stated geometry/unit constraints |
| Geographic [ST_LENGTH](st_length.md) | LineString and MultiLineString lengths in metres or the requested linear unit |
| Geographic ST_AREA/ST_DISTANCE | Explicit unsupported error |
| ST_DISTANCE_SPHERE | Spherical Point/MultiPoint calculation; default radius 6370986 metres |
| ST_TRANSFORM | Built-in 4326 to/from 3857 and additional EPSG and text CRS conversions with PROJ |
| ST_TRANSFORMPIPELINE and ST_INVERSETRANSFORMPIPELINE | Explicit PROJ operations on XY coordinates |
| ST_BUFFER and geometric UNION/INTERSECTION/DIFFERENCE/SYMDIFFERENCE | Planar inputs within the limits described above |
| ST_BUFFER_STRATEGY | Binary strategy token for ST_BUFFER |
| ST_ASGEOJSON precision/options | Coordinate rounding, bounding boxes and short or long CRS names |

Projected SRS unit metadata can support named-unit conversion. SRID 0 has no known
linear unit conversion. Query `information_schema.ST_SPATIAL_REFERENCE_SYSTEMS`
and `ST_UNITS_OF_MEASURE` for available definitions; a registry entry does not
imply every operation is implemented for that SRS. Measurements are not all
ellipsoidal/geodesic calculations.


## Construction and coordinate order

WKT/WKB constructors accept optional srid (default 0) and an axis-order option:
axis-order=srid-defined, axis-order=lat-long or axis-order=long-lat. Invalid options
are rejected. The constructor's requested type must match its WKT/WKB type.
WKB contains standard geometry bytes; wodenbase's internal geometry bytes additionally
carry SRID metadata and are not interchangeable with a bare WKB payload.

EPSG:4326 WKT uses latitude/longitude by default; GeoJSON coordinate arrays use
longitude/latitude. For example ST_GEOMFROMTEXT('POINT(39.9 116.4)',4326) represents
Beijing, while GeoJSON uses [116.4,39.9]. GeoJSON defaults to SRID 4326; an explicit
Cartesian SRID 0 retains X/Y coordinates. GeoJSON options control extra-dimension
handling. All ordinates must be numeric, including any discarded by options 2 through 4.

`ST_ASBINARY`, `ST_ASTEXT`, `ST_ASWKB` and `ST_ASWKT` accept the same
axis-order option as a second argument. It controls geographic output order.
For example, `ST_ASTEXT(ST_GEOMFROMTEXT('POINT(1 2)',4326),'axis-order=long-lat')`
returns `POINT(2 1)`. Invalid keys, values, malformed pairs and duplicate
keys raise errors 3558, 3559, 3560 and 3564 respectively.

ST_X/ST_Y are ordinate accessors. Geographic longitude/latitude accessors obey the
SRS axes and coordinate ranges. Setter overloads return a GEOMETRY; getters return
DOUBLE. ST_SRID assigns an SRS identity with the current axis-order adjustment,
whereas ST_TRANSFORM performs only its supported projection conversions. ST_SWAPXY
exchanges ordinates without projecting.
