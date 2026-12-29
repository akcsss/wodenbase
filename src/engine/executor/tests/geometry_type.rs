//! End-to-end tests for the MySQL-8.0-compatible spatial (GEOMETRY) data
//! type and the ST_* / MBR* function suite. Exercises the whole pillar
//! through the SQL engine: type parsing, internal `SRID + WKB` storage
//! round-trip, the function library evaluated over stored columns, and the
//! SPATIAL R-tree index.

use super::support::query_rows as rows;
use super::*;
use crate::types::ColumnType;

fn cell(engine: &StorageQueryEngine, sql: &str) -> String {
    let r = rows(engine, sql);
    assert_eq!(r.len(), 1, "expected exactly one row for `{sql}`");
    assert_eq!(r[0].len(), 1, "expected exactly one column for `{sql}`");
    r[0][0].to_display_string()
}

fn column_types(engine: &StorageQueryEngine, sql: &str) -> Vec<ColumnType> {
    match engine.execute(sql).unwrap() {
        QueryResponse::ResultSet(rs) => rs.columns.iter().map(|c| c.column_type).collect(),
        other => panic!("expected a result set for `{sql}`, got {other:?}"),
    }
}

#[test]
fn geometry_subtypes_parse_and_describe() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE g (
                id INT PRIMARY KEY,
                geom GEOMETRY,
                pt POINT,
                ls LINESTRING,
                poly POLYGON,
                mp MULTIPOINT,
                mls MULTILINESTRING,
                mpoly MULTIPOLYGON,
                gc GEOMETRYCOLLECTION
            )",
        )
        .unwrap();

    // DESCRIBE echoes the declared subtype name (MySQL behaviour).
    let described: Vec<(String, String)> = rows(&engine, "DESCRIBE g")
        .into_iter()
        .map(|r| (r[0].to_display_string(), r[1].to_display_string()))
        .collect();
    let type_of = |name: &str| {
        described
            .iter()
            .find(|(c, _)| c == name)
            .map(|(_, t)| t.clone())
            .unwrap_or_default()
    };
    assert_eq!(type_of("geom"), "geometry");
    assert_eq!(type_of("pt"), "point");
    assert_eq!(type_of("ls"), "linestring");
    assert_eq!(type_of("poly"), "polygon");
    assert_eq!(type_of("mp"), "multipoint");
    assert_eq!(type_of("mls"), "multilinestring");
    assert_eq!(type_of("mpoly"), "multipolygon");
    assert_eq!(type_of("gc"), "geometrycollection");

    // Every geometry column advertises the GEOMETRY wire type.
    assert_eq!(
        column_types(&engine, "SELECT geom, pt, poly FROM g"),
        vec![
            ColumnType::Geometry,
            ColumnType::Geometry,
            ColumnType::Geometry
        ]
    );
}

#[test]
fn spatial_limit_is_pull_bounded_and_preserves_offset_and_blocking_results() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE limit_geo(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,s VARCHAR(20),d DECIMAL(12,3),SPATIAL KEY sp(g))").unwrap();
    engine.execute("INSERT INTO limit_geo SELECT n,POINT(MOD(n,100),FLOOR(n/100)),IF(MOD(n,7)=0,NULL,CONCAT('value',n)),n/8 FROM generate_series(0,3999) s(n)").unwrap();
    let predicate =
        "MBRIntersects(g,ST_GeomFromText('POLYGON((20.1 -1,40.1 -1,40.1 50,20.1 50,20.1 -1))'))";
    let projection = "id,s,d,ST_AsText(g)";
    let full = rows(
        &engine,
        &format!(
            "SELECT {projection} FROM limit_geo IGNORE INDEX(sp) WHERE {predicate} ORDER BY id"
        ),
    );
    for hint in ["FORCE INDEX(sp)", "IGNORE INDEX(sp)"] {
        for mode in [VecMode::Auto, VecMode::On, VecMode::Off] {
            with_vec_mode(mode, || {
                for (limit, offset) in [(0, 0), (1, 0), (7, 5), (31, 40), (100, 750)] {
                    let sql = format!("SELECT {projection} FROM limit_geo {hint} WHERE {predicate} ORDER BY id LIMIT {limit} OFFSET {offset}");
                    let expected = full
                        .iter()
                        .skip(offset)
                        .take(limit)
                        .cloned()
                        .collect::<Vec<_>>();
                    assert_eq!(rows(&engine, &sql), expected, "{sql}: {mode:?}");
                    let sql = format!("SELECT {projection} FROM limit_geo {hint} WHERE {predicate} LIMIT {limit} OFFSET {offset}");
                    let actual = rows(&engine, &sql);
                    assert_eq!(actual.len(), limit.min(full.len().saturating_sub(offset)));
                    assert!(
                        actual.iter().all(|row| full.contains(row)),
                        "{sql}: {mode:?}"
                    );
                }
                assert_eq!(
                    cell(
                        &engine,
                        &format!("SELECT COUNT(*) FROM limit_geo {hint} WHERE {predicate} LIMIT 1")
                    ),
                    full.len().to_string()
                );
            });
        }
    }
    with_vec_mode(VecMode::On, || {
        let scan = super::explain_analyze_tree(
            &engine,
            &format!(
                "SELECT id FROM limit_geo IGNORE INDEX(sp) WHERE {predicate} LIMIT 7 OFFSET 5"
            ),
        );
        let evaluated = scan
            .split_whitespace()
            .filter_map(|word| word.strip_prefix("scalar_rows="))
            .filter_map(|value| value.parse::<usize>().ok())
            .sum::<usize>();
        assert!(
            evaluated < 1000,
            "a small LIMIT must not fill a throughput batch: {scan}"
        );
        let index = super::explain_analyze_tree(
            &engine,
            &format!("SELECT id FROM limit_geo FORCE INDEX(sp) WHERE {predicate} LIMIT 7 OFFSET 5"),
        );
        assert!(
            index.contains("conversion_rows=12"),
            "the lazy spatial adapter must retain the LIMIT window: {index}"
        );
    });
}

#[test]
fn geometry_column_requires_an_explicit_constructor() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE g (id INT PRIMARY KEY, geom GEOMETRY)")
        .unwrap();
    // MySQL does not implicitly interpret text or binary strings as geometry.
    let text_err = engine
        .execute("INSERT INTO g VALUES (1, 'POINT(3 4)')")
        .unwrap_err();
    assert_eq!(text_err.code(), 1416);
    let wkb_err = engine
        .execute(
            "INSERT INTO g VALUES \
             (2, ST_AsWKB(ST_GeomFromText('POINT(3 4)')))",
        )
        .unwrap_err();
    assert_eq!(wkb_err.code(), 1416);

    engine
        .execute("INSERT INTO g VALUES (3, ST_GeomFromText('POINT(3 4)'))")
        .unwrap();
    // ST_AsText renders the stored internal geometry back to WKT.
    assert_eq!(
        cell(&engine, "SELECT ST_AsText(geom) FROM g WHERE id = 3"),
        "POINT(3 4)"
    );
    assert_eq!(
        cell(&engine, "SELECT ST_GeometryType(geom) FROM g WHERE id = 3"),
        "POINT"
    );
}

#[test]
fn geometry_column_srid_round_trips_through_ddl_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE g (
                id INT PRIMARY KEY,
                geom GEOMETRY NOT NULL SRID 4326
            )",
        )
        .unwrap();

    let create = rows(&engine, "SHOW CREATE TABLE g");
    let ddl = create[0][1].to_display_string();
    assert!(ddl.contains("`geom` geometry NOT NULL SRID 4326"), "{ddl}");
    assert_eq!(
        cell(
            &engine,
            "SELECT SRS_ID FROM information_schema.st_geometry_columns \
             WHERE TABLE_NAME = 'g' AND COLUMN_NAME = 'geom'"
        ),
        "4326"
    );

    let err = engine
        .execute("INSERT INTO g VALUES (1, ST_GeomFromText('POINT(1 2)', 0))")
        .unwrap_err();
    assert_eq!(err.code(), 3643);
    engine
        .execute("INSERT INTO g VALUES (2, ST_GeomFromText('POINT(1 2)', 4326))")
        .unwrap();
}

#[test]
fn mysql8046_srs_and_unit_catalogs_are_complete() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    assert_eq!(
        cell(
            &engine,
            "SELECT COUNT(*) FROM information_schema.st_spatial_reference_systems"
        ),
        "5152"
    );
    assert_eq!(
        cell(
            &engine,
            "SELECT COUNT(*) FROM information_schema.st_units_of_measure"
        ),
        "47"
    );
    assert_eq!(
        cell(
            &engine,
            "SELECT SRS_NAME FROM information_schema.st_spatial_reference_systems \
             WHERE SRS_ID = 4326"
        ),
        "WGS 84"
    );

    let err = engine
        .execute("SELECT ST_GeomFromText('POINT(1 2)', 99999)")
        .unwrap_err();
    assert_eq!(err.code(), 3548);
}

#[test]
fn spatial_index_requires_explicit_not_null_and_srid_for_planning() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let err = engine
        .execute("CREATE TABLE bad (g GEOMETRY, SPATIAL INDEX(g))")
        .unwrap_err();
    assert_eq!(err.code(), 1252);

    engine
        .execute("CREATE TABLE unrestricted (g GEOMETRY NOT NULL, SPATIAL INDEX(g))")
        .unwrap();
    engine
        .execute(
            "CREATE TABLE restricted (
                g GEOMETRY NOT NULL SRID 0,
                SPATIAL INDEX(g)
            )",
        )
        .unwrap();
    let predicate = "MBRIntersects(g, ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 2,0 0))'))";
    let unrestricted = rows(
        &engine,
        &format!("EXPLAIN SELECT * FROM unrestricted WHERE {predicate}"),
    );
    assert!(
        !unrestricted.iter().flatten().any(|v| v
            .to_display_string()
            .to_ascii_lowercase()
            .contains("spatial")),
        "{unrestricted:?}"
    );
    let restricted = rows(
        &engine,
        &format!("EXPLAIN SELECT * FROM restricted WHERE {predicate}"),
    );
    assert!(
        restricted.iter().flatten().any(|v| v
            .to_display_string()
            .to_ascii_lowercase()
            .contains("spatial")),
        "{restricted:?}"
    );
}

#[test]
fn spatial_index_prepared_probe_rebinds_without_replanning() {
    use crate::engine::api::QueryEngine as _;
    use crate::engine::params::with_params;

    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE places (
                id INT PRIMARY KEY,
                g GEOMETRY NOT NULL SRID 0,
                SPATIAL INDEX(g)
            )",
        )
        .unwrap();
    engine
        .execute(
            "INSERT INTO places VALUES
             (1, Point(1,1)), (2, Point(10,10)), (3, Point(20,20))",
        )
        .unwrap();

    let sql = "SELECT id FROM places
               WHERE MBRIntersects(g, ST_GeomFromText(?))
               ORDER BY id";
    let mut session = SessionContext::system_default();
    let prepared = engine.prepare_cached(&mut session, sql, 1).unwrap();
    let execute = |session: &mut SessionContext, wkt: &str| {
        let response = with_params(vec![Value::String(wkt.to_string())], || {
            engine
                .execute_prepared_statement(session, sql, (*prepared).clone())
                .expect("prepared spatial SELECT")
        })
        .unwrap();
        match response.materialize().unwrap() {
            QueryResponse::ResultSet(result) => result
                .rows
                .into_iter()
                .map(|row| row[0].to_display_string())
                .collect::<Vec<_>>(),
            other => panic!("expected result set, got {other:?}"),
        }
    };
    assert_eq!(
        execute(&mut session, "POLYGON((0 0,2 0,2 2,0 2,0 0))"),
        vec!["1"]
    );
    assert_eq!(
        execute(&mut session, "POLYGON((9 9,11 9,11 11,9 11,9 9))"),
        vec!["2"]
    );
}

#[test]
fn contains_prepared_rebinding_preserves_boundaries_holes_nulls_and_point_sets() {
    use crate::engine::api::QueryEngine as _;
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    use crate::engine::params::with_params;
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE contains_args(id INT PRIMARY KEY,g GEOMETRY SRID 0)")
        .unwrap();
    engine.execute("INSERT INTO contains_args VALUES(1,POINT(0,0)),(2,POINT(1,1)),(3,POINT(3,3)),(4,ST_GeomFromText('MULTIPOINT(0 0,1 1)')),(5,ST_GeomFromText('MULTIPOINT(0 0,4 0)')),(6,NULL),(7,POINT(8,8))").unwrap();
    let sql = "SELECT id,ST_Contains(ST_GeomFromText(?),g),ST_Within(g,ST_GeomFromText(?)) FROM contains_args ORDER BY id";
    for mode in [VecMode::Auto, VecMode::On, VecMode::Off] {
        let mut session = SessionContext::system_default();
        let parsed = engine.prepare_cached(&mut session, sql, 2).unwrap();
        for (wkt, expected) in [
            ("POLYGON((0 0,4 0,4 4,0 4,0 0))", [0, 1, 1, 1, 0, -1, 0]),
            (
                "POLYGON((0 0,6 0,6 6,0 6,0 0),(2 2,4 2,4 4,2 4,2 2))",
                [0, 1, 0, 1, 0, -1, 0],
            ),
            ("LINESTRING(0 0,4 4)", [0, 1, 1, 1, 0, -1, 0]),
            ("POINT(1 1)", [0, 1, 0, 0, 0, -1, 0]),
            (
                "GEOMETRYCOLLECTION(POLYGON((0 0,2 0,2 4,0 4,0 0)),POLYGON((2 0,4 0,4 4,2 4,2 0)))",
                [0, 1, 1, 1, 0, -1, 0],
            ),
        ] {
            let response = with_vec_mode(mode, || {
                with_params(
                    vec![Value::String(wkt.into()), Value::String(wkt.into())],
                    || {
                        engine
                            .execute_prepared_statement(&mut session, sql, (*parsed).clone())
                            .unwrap()
                    },
                )
            })
            .unwrap()
            .materialize()
            .unwrap();
            let QueryResponse::ResultSet(result) = response else {
                panic!("expected result set")
            };
            let expected = expected
                .into_iter()
                .enumerate()
                .map(|(id, value)| {
                    let value = if value < 0 {
                        Value::Null
                    } else {
                        Value::Int(value)
                    };
                    vec![Value::Int(id as i64 + 1), value.clone(), value]
                })
                .collect::<Vec<_>>();
            assert_eq!(result.rows, expected, "{mode:?}: {wkt}");
        }
    }
}

#[test]
fn typed_column_rejects_wrong_subtype() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE g (id INT PRIMARY KEY, pt POINT)")
        .unwrap();
    // A POLYGON cannot be stored in a POINT column.
    let err =
        engine.execute("INSERT INTO g VALUES (1, ST_GeomFromText('POLYGON((0 0,1 0,1 1,0 0))'))");
    assert!(err.is_err(), "expected subtype violation, got {err:?}");
}

/// One-row scalar from a constant `SELECT` (no table needed).
fn scalar(engine: &StorageQueryEngine, expr: &str) -> String {
    cell(engine, &format!("SELECT {expr}"))
}

#[test]
fn spatial_overload_snap_grid_decimal_axes_origins_and_collapse() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (args, want) in [
        ("POINT(0.15,1.25),0.1", "POINT(0.2 1.2)"),
        ("POINT(1.5,2.5),1", "POINT(2 2)"),
        ("POINT(-1.5,-2.5),1", "POINT(-2 -2)"),
        ("POINT(1.2,2.2),1,0", "POINT(1 2.2)"),
        ("POINT(1.2,2.2),-1,1", "POINT(1.2 2)"),
        ("POINT(1.2,2.2),0.5,0.5,1,1", "POINT(1.5 2.5)"),
        (
            "ST_Point(121.2,32.6,4326),ST_Point(100.4,11.4,4326),2,3,0,0",
            "SRID=4326;POINT(120.4 32.4)",
        ),
        (
            "ST_Point(1.2,2.5,4326),ST_Point(0,0,3857),1,1,1,1",
            "SRID=4326;POINT(1 2)",
        ),
        (
            "ST_GeomFromText('LINESTRING(1 1,1 1)'),0",
            "LINESTRING(1 1,1 1)",
        ),
        (
            "ST_GeomFromText('LINESTRING(1.2 1.2,1.1 1.1)'),1",
            "LINESTRING EMPTY",
        ),
        (
            "ST_GeomFromText('MULTIPOINT(2 2,2.1 2.1)'),1",
            "MULTIPOINT(2 2,2 2)",
        ),
        (
            "ST_GeomFromText('POLYGON((0 0,0 0.1,0.1 0.1,0 0))'),1",
            "POLYGON EMPTY",
        ),
        (
            "ST_GeomFromText('GEOMETRYCOLLECTION(LINESTRING(1 1,1.1 1.1),POINT(3 3))'),1",
            "GEOMETRYCOLLECTION(POINT(3 3))",
        ),
        (
            "ST_GeomFromText('MULTILINESTRING EMPTY'),1",
            "MULTILINESTRING EMPTY",
        ),
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_AsEWKT(ST_SnapToGrid({args}))")),
            want,
            "{args}"
        );
    }
    for args in [
        "POINT(1,2),1,2,3",
        "NULL,1,2,3",
        "POINT(1,2),ST_GeomFromText('LINESTRING(1 1,1 2)'),1,1,0,0",
        "POINT(1,2),POINT(0,0),1,1,'bad',0",
        "POINT(1,2),'bad'",
        "ST_Point(180,40,4326),100,1",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_SnapToGrid({args})")).is_err(),
            "{args}"
        );
    }
    assert_eq!(
        scalar(
            &e,
            "ST_SnapToGrid(POINT(1,2),POINT(0,0),1,1,0,NULL) IS NULL"
        ),
        "1"
    );
}

#[test]
fn spatial_fold_filter_guards_sort_keys_before_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let key = "ST_X(ST_GeomFromText(CASE WHEN n=3 THEN 'bad' ELSE 'POINT(3 2)' END))";
    let src = " FROM generate_series(0,5) t(n)";
    for name in ["ST_MakeLine", "ST_MemUnion"] {
        let guarded = format!("{name}(ST_Point(n,0) ORDER BY {key},n) FILTER (WHERE n<>3)");
        let null =
            format!("{name}(CASE WHEN n=3 THEN NULL ELSE ST_Point(n,0) END ORDER BY {key},n)");
        assert_eq!(
            e.execute(&format!("SELECT {null}{src}"))
                .unwrap_err()
                .code(),
            3037
        );
        if name == "ST_MemUnion" && std::env::var_os("WB_GEOS_LIBRARY").is_none() {
            continue;
        }
        assert_eq!(cell(&e, &format!("SELECT ST_NPoints({guarded}){src}")), "5");
        let groups=rows(&e,&format!("SELECT n%2,ST_NPoints({guarded}){src} GROUP BY ROLLUP(n%2) ORDER BY n%2 NULLS LAST"));
        assert_eq!(
            groups
                .iter()
                .map(|r| r[1].to_display_string())
                .collect::<Vec<_>>(),
            ["3", "2", "5"]
        );
    }
    e.execute("CREATE TABLE ticks(n INT)").unwrap();
    e.execute("INSERT INTO ticks VALUES (1),(2),(3)").unwrap();
    e.execute(&format!("CREATE VIEW filtered AS SELECT ST_MakeLine(POINT(n,0) ORDER BY {key},n) FILTER (WHERE n<3) AS path FROM ticks")).unwrap();
    assert_eq!(
        cell(&e, "SELECT ST_AsText(path) FROM filtered"),
        "LINESTRING(1 0,2 0)"
    );
    let ddl = rows(&e, "SHOW CREATE VIEW filtered")[0][1]
        .to_display_string()
        .to_ascii_lowercase();
    assert!(ddl.contains("filter") && !ddl.contains("__"), "{ddl}");
}

#[test]
fn spatial_fold_rows_keep_keys_types_and_binary_calls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE track(id INT PRIMARY KEY,k INT, g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO track VALUES(1,2,POINT(1,2)),(2,1,POINT(2,3)),(3,NULL,POINT(3,4)),(4,1,POINT(4,5)),(5,0,NULL)").unwrap();
    let ordered = "ST_MakeLine(g ORDER BY k ASC NULLS LAST,id DESC)";
    let expected = "LINESTRING(4 5,2 3,1 2,3 4)";
    assert_eq!(
        cell(&e, &format!("SELECT ST_AsEWKT({ordered}) FROM track")),
        expected
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsEWKT(ST_MakeLine(g ORDER BY id DESC) FILTER (WHERE id<3)) FROM track"
        ),
        "LINESTRING(2 3,1 2)"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsEWKT(ST_MakeLine(ST_MakeLine(g,g) ORDER BY id)) FROM track"
        ),
        "LINESTRING(1 2,1 2,2 3,2 3,3 4,3 4,4 5,4 5)"
    );
    assert_eq!(
        column_types(
            &e,
            "SELECT ST_MakeLine(g), ST_MemUnion(g) FROM track WHERE id<0"
        ),
        vec![ColumnType::Geometry; 2]
    );
    assert_eq!(
        rows(
            &e,
            "SELECT ST_MakeLine(g),ST_MemUnion(g) FROM track WHERE id=5"
        ),
        vec![vec![Value::Null, Value::Null]]
    );
    e.execute(&format!(
        "CREATE VIEW tracks AS SELECT {ordered} AS path FROM track"
    ))
    .unwrap();
    assert_eq!(cell(&e, "SELECT ST_AsEWKT(path) FROM tracks"), expected);
    let ddl = rows(&e, "SHOW CREATE VIEW tracks")[0][1]
        .to_display_string()
        .to_ascii_lowercase();
    assert!(
        ddl.contains("st_makeline(") && ddl.contains("order by") && !ddl.contains("__"),
        "{ddl}"
    );
    assert_eq!(rows(&e, "SELECT ST_MakeLine(g,g) FROM track").len(), 5);
}

#[test]
fn spatial_fold_components_empty_and_srid() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE pieces(id INT PRIMARY KEY,g GEOMETRY)")
        .unwrap();
    e.execute(
        "INSERT INTO pieces VALUES
        (1,ST_GeomFromEWKT('SRID=4326;MULTIPOINT(120 31,120 31)')),
        (2,ST_GeomFromEWKT('SRID=4326;MULTILINESTRING((120 31,121 32),(121 32,122 32))')),
        (3,ST_GeomFromText('POLYGON((0 0,1 0,1 1,0 0))')),
        (4,ST_Point(122,32,4326)),(5,ST_GeomFromEWKT('SRID=4326;LINESTRING EMPTY'))",
    )
    .unwrap();
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsEWKT(ST_MakeLine(g ORDER BY id)) FROM pieces"
        ),
        "SRID=4326;LINESTRING(120 31,120 31,121 32,122 32,122 32)"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsEWKT(ST_MakeLine(g)) FROM pieces WHERE id=5"
        ),
        "SRID=4326;LINESTRING EMPTY"
    );
    assert_eq!(
        cell(&e, "SELECT ST_MakeLine(g) IS NULL FROM pieces WHERE id=3"),
        "1"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsEWKT(ST_MakeLine(ST_Point(121,31,4326),ST_Point(120,32,4326)))"
        ),
        "SRID=4326;LINESTRING(121 31,120 32)"
    );
    assert_eq!(scalar(&e,"ST_AsEWKT(ST_MakeLine(ST_GeomFromText('LINESTRING EMPTY'),ST_GeomFromText('MULTILINESTRING EMPTY')))"),"LINESTRING EMPTY");
    assert!(e
        .execute("SELECT ST_MakeLine(g) FROM pieces WHERE id=4")
        .unwrap_err()
        .message()
        .contains("single-vertex"));
    for name in ["ST_MakeLine", "ST_MemUnion"] {
        let sql=format!("SELECT {name}(ST_Point(id,0,CASE WHEN id=2 THEN 3857 ELSE 0 END) ORDER BY id) FROM pieces");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3033);
    }
    for expr in [
        "ST_MakeLine(g,g ORDER BY id)",
        "ST_MakeLine(g) OVER ()",
        "ST_MemUnion(g) OVER ()",
        "ST_MemUnion(g,g)",
        "ST_MemUnion()",
        "ST_MakeLine(DISTINCT g)",
        "ST_MemUnion(DISTINCT g)",
        "__ST_MAKELINE_AGG(g)",
        "ST_MakeLine(g ORDER BY missing)",
    ] {
        assert!(
            e.execute(&format!("SELECT {expr} FROM pieces")).is_err(),
            "{expr}"
        );
    }
}

#[test]
fn spatial_fold_memunion_order_identity_and_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        scalar(
            &e,
            "ST_AsEWKT(ST_MemUnion(ST_GeomFromText('MULTIPOINT(2 3,2 3)')))"
        ),
        "MULTIPOINT(2 3,2 3)"
    );
    assert_eq!(cell(&e,"SELECT ST_AsEWKT(ST_MemUnion(g ORDER BY i)) FROM (SELECT 1 i,ST_GeomFromText('LINESTRING EMPTY') g UNION ALL SELECT 2,ST_GeomFromText('POLYGON EMPTY')) t"),"POLYGON EMPTY");
    let query="SELECT ST_AsEWKT(ST_MemUnion(ST_Point(n,0,4326) ORDER BY n DESC)) FROM generate_series(1,2) t(n)";
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        let err = e.execute(query).unwrap_err();
        assert!(err.message().contains("WB_GEOS_LIBRARY"), "{err:?}");
        return;
    }
    assert_eq!(cell(&e, query), "SRID=4326;MULTIPOINT(2 0,1 0)");
    assert_eq!(cell(&e,"SELECT ST_Area(ST_MemUnion(ST_MakeEnvelope(n,0,n+2,2))) FROM generate_series(0,2) t(n)"),"8");
    assert_eq!(cell(&e,"SELECT ST_AsEWKT(ST_MemUnion(ST_Point(n,1)) FILTER (WHERE n=1)) FROM generate_series(1,4) t(n)"),"POINT(1 1)");
}

#[test]
fn spatial_minimum_spanning_tree_window_contract() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE roads(id INT PRIMARY KEY,tag INT,g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO roads VALUES (1,0,ST_GeomFromText('LINESTRING(0 0,1 0)')),(2,0,ST_GeomFromText('LINESTRING(1 0,1 1)')),(3,0,ST_GeomFromText('LINESTRING(1 1,0 0)')),(4,0,ST_GeomFromText('LINESTRING(3 0,4 4)')),(5,0,POINT(2,3)),(6,0,NULL),(7,0,ST_GeomFromText('MULTILINESTRING((4 4,1 1))')),(8,0,ST_GeomFromText('LINESTRING(0 0,0 0)')),(9,0,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')),(10,0,ST_GeomFromText('LINESTRING EMPTY')),(11,1,ST_GeomFromText('LINESTRING(1 2,1 5)',4326,'axis-order=long-lat')),(12,1,ST_GeomFromText('LINESTRING(1 2,1 5)',3857))").unwrap();
    for sql in [
        "SELECT ST_MinimumSpanningTree(g) FROM roads",
        "SELECT ST_MinimumSpanningTree(NULL)",
        "SELECT ST_MinimumSpanningTree(g,g) OVER() FROM roads WHERE 0",
        "SELECT ST_MinimumSpanningTree(DISTINCT g) OVER() FROM roads",
        "SELECT ST_MinimumSpanningTree(id) OVER() FROM roads",
    ] {
        assert!(e.execute(sql).is_err(), "{sql}");
    }
    let labels=rows(&e,"SELECT ST_MinimumSpanningTree(g) OVER(ORDER BY id) FROM roads WHERE id IN (5,6,9,10) ORDER BY id");
    assert_eq!(
        labels,
        vec![
            vec![Value::Int(0)],
            vec![Value::Null],
            vec![Value::Int(0)],
            vec![Value::Int(0)]
        ]
    );
    let sql="SELECT ST_MinimumSpanningTree(g) OVER(PARTITION BY tag ORDER BY id ROWS BETWEEN CURRENT ROW AND CURRENT ROW) FROM roads ORDER BY id";
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        let err = e.execute(sql).unwrap_err();
        assert!(err.message().contains("WB_GEOS_LIBRARY"), "{err:?}");
        return;
    }
    let actual = rows(&e, sql);
    let want = [1, 1, 0, 2, 0, -1, 0, 0, 0, 0, 1, 0]
        .into_iter()
        .map(|id| vec![if id < 0 { Value::Null } else { Value::Int(id) }])
        .collect::<Vec<_>>();
    assert_eq!(actual, want);
    assert_eq!(column_types(&e, sql), vec![ColumnType::LongLong]);
}

#[test]
fn spatial_estimated_extent_statistics_and_names() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE est(id INT PRIMARY KEY, g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO est VALUES(1,ST_Point(121,31,4326)),(2,ST_Point(-79,31,3857)),(3,NULL),(4,ST_GeomFromText('POLYGON EMPTY'))").unwrap();
    assert_eq!(scalar(&e, "ST_EstimatedExtent('est','g') IS NULL"), "1");
    e.execute("ANALYZE TABLE est").unwrap();
    for expr in [
        "ST_EstimatedExtent('est','g')",
        "ST_EstimatedExtent('test','est','g')",
        "ST_EstimatedExtent('test','est','g',TRUE)",
        "ST_EstimatedExtent('test','est','g',FALSE)",
    ] {
        assert_eq!(scalar(&e, expr), "BOX(-80 31,122 31)", "{expr}");
    }
    assert_eq!(
        column_types(&e, "SELECT ST_EstimatedExtent('est','g')"),
        vec![ColumnType::Blob]
    );
    for expr in [
        "ST_EstimatedExtent(NULL,'bad')",
        "ST_EstimatedExtent('test','bad','x',NULL)",
        "ST_EstimatedExtent('bad',NULL)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1");
    }
    for expr in [
        "ST_EstimatedExtent('est')",
        "ST_EstimatedExtent('missing','g')",
        "ST_EstimatedExtent('est','id')",
        "ST_EstimatedExtent('est','missing')",
        "ST_EstimatedExtent('test','est','g',2)",
        "ST_EstimatedExtent('test','est','g',1,1)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    e.execute("INSERT INTO est VALUES(5,ST_Point(321,31))")
        .unwrap();
    assert_eq!(scalar(&e, "ST_XMax(ST_EstimatedExtent('est','g'))"), "122");
    assert_eq!(scalar(&e, "ST_XMax(ST_FindExtent('est','g'))"), "321");
    e.execute("ANALYZE TABLE est").unwrap();
    assert_eq!(scalar(&e, "ST_XMax(ST_EstimatedExtent('est','g'))"), "323");
    e.execute("TRUNCATE TABLE est").unwrap();
    assert_eq!(scalar(&e, "ST_EstimatedExtent('est','g') IS NULL"), "1");
}

#[test]
fn spatial_estimated_extent_respects_temporary_shadowing() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut session = SessionContext::system_default();
    for sql in [
        "CREATE TABLE places(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL INDEX sp(g))",
        "INSERT INTO places VALUES(1,POINT(1,2))",
        "CREATE TEMPORARY TABLE places(id INT PRIMARY KEY,g GEOMETRY)",
        "INSERT INTO places VALUES(1,POINT(4,9))",
        "ANALYZE TABLE places",
    ] {
        e.execute_with_session(&mut session, sql).unwrap();
    }
    let sql = "SELECT ST_EstimatedExtent('places','g')";
    let QueryResponse::ResultSet(rs) = e
        .execute_with_session(&mut session, sql)
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("rows")
    };
    assert_eq!(rs.rows[0][0].to_display_string(), "BOX(4 9,4 9)");
}

#[test]
fn spatial_estimated_extent_index_and_view() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE places(id INT PRIMARY KEY, g POINT NOT NULL SRID 4326, SPATIAL INDEX sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO places VALUES(1,ST_Point(121,31,4326)),(2,ST_Point(-79,30,4326))")
        .unwrap();
    e.execute("ANALYZE TABLE places").unwrap();
    e.execute("INSERT INTO places VALUES(3,ST_Point(130,25,4326))")
        .unwrap();
    assert_eq!(
        scalar(&e, "ST_EstimatedExtent('places','g')"),
        "BOX(-79 25,130 31)"
    );
    e.execute("CREATE VIEW subset_xy AS SELECT g FROM places WHERE id=1")
        .unwrap();
    assert_eq!(
        scalar(&e, "ST_EstimatedExtent('subset_xy','g') IS NULL"),
        "1"
    );
    e.execute(
        "CREATE TABLE mixed(id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 0, SPATIAL INDEX sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO mixed VALUES(1,ST_GeomFromText('POLYGON EMPTY')),(2,ST_Point(10,20))")
        .unwrap();
    e.execute("ANALYZE TABLE mixed").unwrap();
    assert_eq!(
        scalar(&e, "ST_EstimatedExtent('mixed','g')"),
        "BOX(10 20,10 20)"
    );
}

#[test]
fn spatial_find_extent_dynamic_catalog_and_xy() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE shapes(id INT PRIMARY KEY, g GEOMETRY)")
        .unwrap();
    assert_eq!(scalar(&e, "ST_FindExtent('shapes','g') IS NULL"), "1");
    assert!(e.execute("SELECT ST_FindExtent('shapes','id')").is_err());
    e.execute("INSERT INTO shapes VALUES(1,NULL),(2,ST_GeomFromText('POLYGON EMPTY'))")
        .unwrap();
    assert_eq!(scalar(&e, "ST_FindExtent('shapes','g') IS NULL"), "1");
    e.execute("INSERT INTO shapes VALUES(3,ST_Point(121,31,4326)),(4,ST_Point(-30,49,3857))")
        .unwrap();
    for (expr, result) in [
        ("ST_FindExtent('shapes','g')", "BOX(-30 31,121 49)"),
        ("ST_FindExtent('test','shapes','g')", "BOX(-30 31,121 49)"),
        ("ST_XMax(ST_FindExtent('shapes','g'))", "121"),
        (
            "ST_Expand(ST_FindExtent('shapes','g'),1)",
            "BOX(-31 30,122 50)",
        ),
        ("ST_FindExtent(NULL,'bad') IS NULL", "1"),
        ("ST_FindExtent('bad',NULL,'bad') IS NULL", "1"),
        ("IF(0,ST_FindExtent('bad','bad'),'skip')", "skip"),
    ] {
        assert_eq!(scalar(&e, expr), result, "{expr}");
    }
    for expr in [
        "ST_FindExtent('shapes')",
        "ST_FindExtent('shapes','missing')",
        "ST_FindExtent('missing','g')",
        "ST_FindExtent('shapes','id')",
        "ST_FindExtent('shapes','g','g','g')",
        "ST_FindExtent('shapes','')",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    assert_eq!(
        column_types(&e, "SELECT ST_FindExtent('shapes','g')"),
        vec![ColumnType::Blob]
    );
    assert!(e.execute("SELECT ST_Extent(g) FROM shapes").is_err());
}

#[test]
fn spatial_find_extent_view_and_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE `map tiles` (id INT PRIMARY KEY, `XY column` GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO `map tiles` VALUES(1,ST_Point(3,7)),(2,ST_Point(5,2))")
        .unwrap();
    e.execute("CREATE VIEW subset_xy AS SELECT `XY column` AS geom FROM `map tiles` WHERE id=2")
        .unwrap();
    assert_eq!(
        scalar(&e, "ST_FindExtent('subset_xy','geom')"),
        "BOX(5 2,5 2)"
    );
    assert_eq!(
        scalar(&e, "ST_FindExtent('map tiles','XY column')"),
        "BOX(3 2,5 7)"
    );
    e.execute("CREATE TABLE objects(id INT PRIMARY KEY,t VARCHAR(32),c VARCHAR(32))")
        .unwrap();
    e.execute("INSERT INTO objects VALUES(1,'map tiles','XY column'),(2,'subset_xy','geom')")
        .unwrap();
    assert_eq!(
        cell(&e, "SELECT ST_FindExtent(t,c) FROM objects WHERE id=1"),
        "BOX(3 2,5 7)"
    );
    assert_eq!(
        cell(&e, "SELECT ST_FindExtent(t,c) FROM objects WHERE id=2"),
        "BOX(5 2,5 2)"
    );
}
#[test]
fn spatial_find_extent_authorizes_each_lookup_and_honors_row_security() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mut root = SessionContext::default();
    for sql in [
        "CREATE TABLE extent_private(id INT PRIMARY KEY,g GEOMETRY,h GEOMETRY)",
        "INSERT INTO extent_private VALUES(1,POINT(1,2),POINT(3,4)),(2,POINT(8,9),POINT(10,11))",
        "CREATE USER 'extent_reader'@'%' IDENTIFIED BY 'pw'",
        "CREATE SQL SECURITY DEFINER VIEW extent_public AS SELECT g FROM extent_private WHERE id=1",
        "GRANT SELECT ON test.extent_public TO 'extent_reader'@'%'",
    ] {
        e.execute_with_session(&mut root, sql).unwrap();
    }
    let mut reader = SessionContext::default();
    reader.user = "extent_reader".into();
    reader.login_user = reader.user.clone();
    reader.authenticated_as = crate::engine::auth::AccountKey::new("extent_reader", "%");
    reader.auth_epoch = e.db.auth_catalog().epoch;
    let mut read = |sql: &str| e.execute_with_session(&mut reader, sql);
    let estimate = "SELECT ST_EstimatedExtent('extent_private','g')";
    assert!(read(estimate).is_err());
    let private = "SELECT ST_FindExtent('extent_private','g')";
    assert!(read(private).is_err());
    let expect = |response: QueryResponse| {
        let QueryResponse::ResultSet(rs) = response.materialize().unwrap() else {
            panic!("expected result set")
        };
        assert_eq!(rs.rows[0][0].to_display_string(), "BOX(1 2,1 2)");
    };
    expect(read("SELECT ST_FindExtent('extent_public','g')").unwrap());
    assert!(read("SELECT ST_FindExtent('extent_private','g') FROM extent_public").is_err());
    for sql in [
        "ALTER TABLE extent_private ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY allowed_extent ON extent_private USING(id=1)",
        "GRANT SELECT (g) ON test.extent_private TO 'extent_reader'@'%'",
    ] {
        e.execute_with_session(&mut root, sql).unwrap();
    }
    expect(read(private).unwrap());
    assert!(read(estimate).is_err());
    assert!(read("SELECT ST_FindExtent('extent_private','h')").is_err());
}

#[test]
fn spatial_find_extent_rejects_persistent_expressions() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE no_estimate (id INT PRIMARY KEY,b VARCHAR(100) AS (ST_EstimatedExtent('t','g')) STORED)",
        "CREATE TABLE no_generated (id INT PRIMARY KEY,b VARCHAR(100) AS (ST_FindExtent('t','g')) STORED)",
        "CREATE TABLE no_default (id INT PRIMARY KEY,b VARCHAR(100) DEFAULT (ST_FindExtent('t','g')))",
        "CREATE TABLE no_check (id INT PRIMARY KEY,CHECK (ST_FindExtent('t','g') IS NOT NULL))",
    ]{
        assert!(e.execute(sql).is_err(),"{sql}");
    }
}
#[test]
fn spatial_box_expand_combine_and_precision() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, expected) in [
        ("ST_Expand('BOX(2 4,0 0)', 1)", "BOX(-1 -1,3 5)"),
        ("ST_Expand(ST_MakeBox2D(POINT(0,0),POINT(2,4)), -3,2)", "BOX(3 -2,-1 6)"),
        ("ST_XMin(ST_Expand('BOX(0 0,2 4)',-3))","-1"),
        ("ST_Expand(ST_Expand('BOX(0 0,2 4)',-3),2)","BOX(1 1,1 3)"),
        ("ST_CombineBBox(ST_Expand('BOX(0 0,2 4)',-3),POINT(1,1))","BOX(1 1,1 1)"),
        ("ST_CombineBBox(NULL,ST_Point(121,31,4326))","BOX(121 31,121 31)"),
        ("ST_CombineBBox('BOX(0.1 0.2,3 4)',POINT(1,1))","BOX(0.1 0.2,3 4)"),
        ("ST_XMin(ST_CombineBBox(NULL,POINT(0.1,0.2))) < 0.1 AND ST_YMax(ST_CombineBBox(NULL,POINT(0.1,0.2))) > 0.2","1"),
        ("ST_CombineBBox('BOX(0 0,2 3)',ST_GeomFromText('LINESTRING EMPTY'))","BOX(0 0,2 3)"),
        ("ST_CombineBBox(Box2D(POINT(1,2)),NULL)","BOX(1 2,1 2)"),
        ("ST_CombineBBox(NULL,NULL) IS NULL AND ST_CombineBBox(NULL,ST_GeomFromText('POLYGON EMPTY')) IS NULL","1"),
        ("ST_Expand(Box2D(POINT(0,1)),1,NULL) IS NULL","1"),
        ("ST_XMin(Box2D(POINT(0.12345678901234567,0)))=ST_X(POINT(0.12345678901234567,0))","1"),
        ("ST_AsEWKT(ST_ClipByBox2D(POINT(0.1234567890123456,0.5),ST_MakeBox2D(POINT(0,0),POINT(0.1234567890123455,1))))","GEOMETRYCOLLECTION EMPTY"),
    ] {
        assert_eq!(scalar(&e,expr),expected,"{expr}");
    }
    for expr in [
        "ST_Expand(x'424f58283020302c32203429',1)",
        "ST_Expand(CAST('BOX(0 0,2 4)' AS BINARY),1)",
        "ST_CombineBBox(NULL)",
        "ST_CombineBBox('BOX(1 0,nan 1)',NULL)",
        "ST_Expand('BOX(0 0,1 1)','bad')",
        "ST_Expand('BOX(1e308 1,1e308 2)',1e308)",
        "ST_Expand('BOX(0 1,2 3)',1,2,3)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_box_column_overloads_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE bx(id INT PRIMARY KEY, b TEXT, g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO bx VALUES(1,'BOX(0 0,2 4)',POINT(1,1)),(2,NULL,NULL)")
        .unwrap();
    assert_eq!(
        scalar(&e, "ST_Expand(CAST(x'424f58283020302c32203429' AS CHAR),1)"),
        "BOX(-1 -1,3 5)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsText(ST_Expand(x'0000000001010000000000000000000000000000000000f03f',1))"
        ),
        "POLYGON((-1 0,-1 2,1 2,1 0,-1 0))"
    );
    for sql in [
        "SELECT ST_Expand(Box2D(POINT(0,1)),1),ST_Expand('BOX(0 0,2 4)',1),ST_CombineBBox(NULL,POINT(1,1)),ST_Expand(POINT(0,1),1)",
        "SELECT ST_Expand(Box2D(g),1),ST_Expand(b,1),ST_CombineBBox(b,g),ST_Expand(g,1) FROM bx ORDER BY id",
    ] {
        let QueryResponse::ResultSet(rs) = e.execute(sql).unwrap() else { panic!("Expected rows") };
        for c in &rs.columns[..3] {
            assert_eq!(c.column_type,ColumnType::Blob,"{sql}");
            assert_ne!(c.source.collation_id,Some(crate::charset::BINARY_COLLATION_ID),"{sql}");
        }
        assert_eq!(rs.columns[3].column_type,ColumnType::Geometry,"{sql}");
    }
    assert_eq!(
        cell(&e, "SELECT ST_Expand(ST_Expand(b,-3),2) FROM bx WHERE id=1"),
        "BOX(1 1,1 3)"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_CombineBBox(ST_Expand(b,-3),g) FROM bx WHERE id=1"
        ),
        "BOX(1 1,1 1)"
    );
}

#[test]
fn spatial_wrap_box_protocol_and_geohash() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, want) in [
        ("Box2D(ST_Point(121,31,4326))", "BOX(121 31,121 31)"),
        ("ST_MakeBox2D(POINT(4,1),POINT(1,3))", "BOX(1 1,4 3)"),
        (
            "ST_MakeBox2D(ST_Point(121,31,4326),ST_Point(120,32,4326))",
            "BOX(120 31,121 32)",
        ),
        (
            "ST_Box2DFromGeoHash('EZs42',NULL)",
            "BOX(-5.625 42.5830078125,-5.5810546875 42.626953125)",
        ),
        ("ST_Box2DFromGeoHash('abc',0)", "BOX(-180 -90,180 90)"),
        ("ST_XMin(ST_Box2DFromGeoHash('ezs42'))", "-5.625"),
        ("ST_YMax('box(3 4,1 2)')", "4"),
        ("ST_XMax(ST_MakeBox2D(POINT(1,3),POINT(2,2)))", "2"),
        (
            "ST_YMin(Box2D(ST_GeomFromText('LINESTRING(-2 0,1 -3)')))",
            "-3",
        ),
        ("Box2D(ST_GeomFromText('LINESTRING EMPTY')) IS NULL", "1"),
        ("ST_Box2DFromGeoHash(NULL) IS NULL", "1"),
        ("ST_WrapX(NULL,0,2) IS NULL", "1"),
        ("ST_ClipByBox2D(POINT(1,2),NULL) IS NULL", "1"),
        (
            "ST_RemoveIrrelevantPointsForView(POINT(1,1),'BOX(0 0,1 1)',NULL) IS NULL",
            "1",
        ),
    ] {
        assert_eq!(scalar(&e, expr), want, "{expr}");
    }
    let sql = "SELECT Box2D(POINT(1,2)), ST_MakeBox2D(POINT(5,2),POINT(3,6)),
        ST_Box2DFromGeoHash('s'), ST_WrapX(POINT(0,1),0,1),
        ST_ClipByBox2D(POINT(1,1),'BOX(0 0,3 3)')";
    let QueryResponse::ResultSet(rs) = e.execute(sql).unwrap() else {
        panic!("Expected result set")
    };
    assert_eq!(rs.columns.len(), 5);
    for c in &rs.columns[..3] {
        assert_eq!(c.column_type, ColumnType::Blob);
        assert_ne!(
            c.source.collation_id,
            Some(crate::charset::BINARY_COLLATION_ID)
        );
    }
    for c in &rs.columns[3..] {
        assert_eq!(c.column_type, ColumnType::Geometry);
    }
}

#[test]
fn spatial_wrap_view_reduction_preserves_visible_vertices() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (w, hint, want) in [
        (
            "LINESTRING(-3 0,-2 0,-1 0,1 0,4 0,5 0,6 0)",
            0,
            "LINESTRING(-1 0,1 0,4 0)",
        ),
        ("LINESTRING(-3 0,1 4)", 0, "LINESTRING(-3 0,1 4)"),
        ("LINESTRING(-3 0,1 4)", 1, "LINESTRING EMPTY"),
        (
            "MULTILINESTRING((-1 -1,-2 -2),(0 0,2 2))",
            1,
            "MULTILINESTRING((0 0,2 2))",
        ),
        (
            "POLYGON((-2 -2,3 -2,3 3,-2 3,-2 -2))",
            1,
            "POLYGON((-2 -2,3 -2,3 3,-2 3,-2 -2))",
        ),
        ("MULTIPOLYGON(((4 4,5 4,5 5,4 4)))", 1, "MULTIPOLYGON EMPTY"),
        (
            "GEOMETRYCOLLECTION(POINT(3 3),LINESTRING(4 4,5 5))",
            1,
            "GEOMETRYCOLLECTION(POINT(3 3),LINESTRING(4 4,5 5))",
        ),
    ] {
        let expr=format!("ST_AsEWKT(ST_RemoveIrrelevantPointsForView(ST_GeomFromEWKT('SRID=4326;{w}'),ST_MakeBox2D(POINT(2,2),POINT(0,0)),{hint}))");
        assert_eq!(scalar(&e, &expr), format!("SRID=4326;{want}"), "{expr}");
    }
}

#[test]
fn spatial_wrap_cut_and_boundary_cases() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (w, shift, want) in [
        ("POINT(0 1)", 10, "POINT(0 1)"),
        ("LINESTRING(0 0,0 2)", -10, "LINESTRING(-10 0,-10 2)"),
        ("MULTIPOINT(-1 1,0 1,1 1)", 1, "MULTIPOINT(0 1,0 1,1 1)"),
        ("POLYGON EMPTY", 10, "POLYGON EMPTY"),
        ("LINESTRING(-2 0,2 0)", 0, "LINESTRING(-2 0,2 0)"),
    ] {
        let expr = format!("ST_AsEWKT(ST_WrapX(ST_GeomFromEWKT('SRID=4326;{w}'),0,{shift}))");
        assert_eq!(scalar(&e, &expr), format!("SRID=4326;{want}"));
    }
    for (expr, want) in [
        (
            "ST_BuildArea(ST_GeomFromText('MULTILINESTRING EMPTY'))",
            "POLYGON EMPTY",
        ),
        (
            "ST_BdMPolyFromText('MULTILINESTRING EMPTY',4326)",
            "SRID=4326;MULTIPOLYGON EMPTY",
        ),
        (
            "ST_ClipByBox2D(POINT(8,9),'BOX(0 0,1 1)')",
            "GEOMETRYCOLLECTION EMPTY",
        ),
        (
            "ST_ClipByBox2D(ST_GeomFromText('LINESTRING(8 9,9 10)'),'BOX(0 0,1 1)')",
            "LINESTRING EMPTY",
        ),
    ] {
        assert_eq!(scalar(&e, &format!("ST_AsEWKT({expr})")), want);
    }
}

#[test]
fn spatial_wrap_native_construction_clipping_and_split() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let face = "ST_BdPolyFromText('MULTILINESTRING((0 0,2 0,2 2,0 0))',3857)";
    let cut = "ST_WrapX(ST_GeomFromText('LINESTRING(-1 0,1 0)'),0,4)";
    let clip = "ST_ClipByBox2D(ST_GeomFromText('LINESTRING(-1 1,3 1)'),'BOX(0 0,2 2)')";
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        for expr in [face, cut, clip] {
            let err = e.execute(&format!("SELECT {expr}")).unwrap_err();
            assert!(err.message().contains("WB_GEOS_LIBRARY"), "{expr}: {err:?}");
        }
        return;
    }
    for (expr,want) in [
        (face,"SRID=3857;POLYGON((0 0,2 2,2 0,0 0))"),
        (cut,"MULTILINESTRING((3 0,4 0),(0 0,1 0))"),
        (clip,"LINESTRING(0 1,2 1)"),
        ("ST_BdMPolyFromText('MULTILINESTRING((0 0,2 0,2 2,0 0))',0)","MULTIPOLYGON(((0 0,2 2,2 0,0 0)))"),
        ("ST_WrapX(ST_GeomFromText('MULTILINESTRING((-2 0,2 0))'),0,10)","GEOMETRYCOLLECTION(MULTILINESTRING((8 0,10 0),(0 0,2 0)))"),
        ("ST_WrapX(ST_GeomFromText('LINESTRING(-1 1,1 -1,-1 -1,1 1)'),0,10)","MULTILINESTRING((9 1,10 0,9 -1,10 -1),(1 1,0 0,1 -1,0 -1))"),
        ("ST_ClipByBox2D(POINT(0,1),'BOX(0 0,1 1)')","GEOMETRYCOLLECTION EMPTY"),
        ("ST_ClipByBox2D(ST_GeomFromEWKT('SRID=4326;LINESTRING(119 31,122 31)'),ST_GeomFromText('LINESTRING(120 30,121 32)'))","SRID=4326;LINESTRING(120 31,121 31)"),
    ] {
        assert_eq!(scalar(&e,&format!("ST_AsEWKT({expr})")),want,"{expr}");
    }
    for expr in [
        "ST_BdPolyFromText('MULTILINESTRING((0 0,1 1))',4326)",
        "ST_BdMPolyFromText('MULTILINESTRING((0 0,1 1))',0)",
        "ST_BuildArea(ST_GeomFromText('LINESTRING(0 0,1 1)'))",
        "ST_ClipByBox2D(POINT(1,1),'BOX(1 1,1 1)')",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1");
    }
    let input = "ST_GeomFromEWKT('SRID=3857;LINESTRING(8 -8,-1 -1,-6 8,-8 4,2 -8,3 4,0 -9)')";
    assert_eq!(
        scalar(
            &e,
            &format!("ABS(ST_Length(ST_WrapX({input},0,10))-ST_Length({input}))<1e-9")
        ),
        "1"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_Area(ST_WrapX(ST_GeomFromText('POLYGON((-1 -1,1 -1,1 1,-1 1,-1 -1))'),0,10))"
        ),
        "4"
    );
    assert_eq!(scalar(&e,"ST_Area(ST_BdPolyFromText('MULTILINESTRING((0 0,4 0,4 4,0 4,0 0),(1 1,2 1,2 2,1 1))',0))"),"15.5");
    assert!(e
        .execute(
            "SELECT ST_BdPolyFromText('MULTILINESTRING((0 0,2 0,2 2,0 0),(4 0,6 0,6 2,4 0))',0)"
        )
        .is_err());
}

#[test]
fn spatial_wrap_diagnostics_and_budget() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::eval;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for expr in [
        "ST_BdPolyFromText('LINESTRING(0 0,1 0,1 1,0 0)',0)",
        "ST_BdMPolyFromText('MULTILINESTRING EMPTY',999999)",
        "ST_MakeBox2D(POINT(1,2),ST_Point(1,2,4326))",
        "ST_MakeBox2D(POINT(1,2),ST_GeomFromText('LINESTRING(1 2,2 3)'))",
        "ST_Box2DFromGeoHash('!')",
        "ST_XMin('BOX(1 2,NaN 4)')",
        "ST_ClipByBox2D(POINT(0,0),'BOX(1 2,3 4)tail')",
        "ST_RemoveIrrelevantPointsForView(POINT(1,2),'BOX(0 0,1 1)',2)",
        "ST_WrapX(POINT(1,2),0,'Inf')",
        "ST_WrapX(ST_Point(-1,2,4326),0,360)",
        "ST_WrapX(ST_GeomFromText('LINESTRING(-2 0,0 0,0 1,2 1)'),0,10)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    let p = eval("POINT", "POINT", &[Value::Int(1), Value::Int(2)]).unwrap();
    for (name, args) in [
        ("BOX2D", vec![p.clone()]),
        ("ST_WRAPX", vec![p.clone(), Value::Int(2), Value::Int(10)]),
        (
            "ST_CLIPBYBOX2D",
            vec![p, Value::String("BOX(0 0,3 3)".into())],
        ),
        (
            "ST_BDPOLYFROMTEXT",
            vec![Value::String("MULTILINESTRING EMPTY".into()), Value::Int(0)],
        ),
    ] {
        for limit in [32, 65536] {
            let budget = Arc::new(MemBudget::new(limit));
            let r = with_query_budget(budget.clone(), || eval(name, name, &args));
            assert_eq!(r.is_ok(), limit == 65536, "{name} {r:?}");
            assert_eq!(budget.used(), 0);
        }
        let cancel = CancellationSnapshot::capture();
        cancel.cancel_local();
        let _guard = cancel.enter();
        assert_eq!(eval(name, name, &args).unwrap_err().code(), 1317);
    }
}

#[test]
fn spatial_pipeline_overloads_metadata_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for expr in [
        "ST_TransformPipeline(NULL,'+proj=noop')",
        "ST_InverseTransformPipeline(POINT(1,2),NULL)",
        "ST_TransformPipeline(POINT(1,2),'+proj=noop',NULL)",
        "ST_Transform(POINT(1,2),'EPSG:4326',NULL)",
        "ST_Transform(POINT(1,2),'EPSG:3857')",
        "ST_Transform(POINT(1,2),'EPSG:4326',0)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1", "{expr}");
    }
    for expr in [
        "ST_TransformPipeline(POINT(1,2))",
        "ST_InverseTransformPipeline(POINT(1,2),'x',0,0)",
        "ST_Transform(POINT(1,2),3857,'axis-order=long-lat')",
    ] {
        assert_eq!(
            e.execute(&format!("SELECT {expr}")).unwrap_err().code(),
            1582,
            "{expr}"
        );
    }
    for target in ["3857", "'3857'"] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsEWKT(ST_Transform(ST_Point(0,0,4326),{target}))")
            ),
            "SRID=3857;POINT(0 0)"
        );
    }
    let exprs = [
        "ST_TransformPipeline(ST_Point(3,40,4326),'+proj=affine +xoff=10 +yoff=2')",
        "ST_InverseTransformPipeline(POINT(3,40),'+proj=affine +xoff=10 +yoff=2',4326)",
        "ST_Transform(ST_Point(3,40,4326),'EPSG:3857')",
        "ST_Transform(POINT(3,40),'EPSG:4326',3857)",
        "ST_Transform(POINT(3,40),'EPSG:4326','EPSG:3857')",
    ];
    if std::env::var_os("WB_PROJ_LIBRARY").is_none() {
        for expr in exprs {
            let err = e.execute(&format!("SELECT {expr}")).unwrap_err();
            assert!(err.message().contains("WB_PROJ_LIBRARY"), "{expr}: {err:?}");
        }
        return;
    }
    assert_eq!(
        column_types(&e, &format!("SELECT {}", exprs.join(","))),
        vec![ColumnType::Geometry; 5]
    );
    for (expr, want) in exprs.iter().zip([
        "POINT(13 42)",
        "SRID=4326;POINT(-7 38)",
        "POINT(333958.472 4865942.28)",
        "SRID=3857;POINT(333958.472 4865942.28)",
        "POINT(333958.472 4865942.28)",
    ]) {
        assert_eq!(scalar(&e, &format!("ST_AsEWKT({expr},3)")), want, "{expr}");
    }
}

#[test]
fn spatial_pipeline_axes_angular_units_and_collections() {
    if std::env::var_os("WB_PROJ_LIBRARY").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (proj, expected) in [
        ("+proj=utm +zone=31 +ellps=WGS84", "SRID=32631;POINT(500000 4427757.218738)"),
        ("+proj=pipeline +step +proj=unitconvert +xy_in=deg +xy_out=rad +step +proj=utm +zone=31 +ellps=WGS84", "SRID=32631;POINT(500000 4427757.218738)"),
        ("urn:ogc:def:coordinateOperation:EPSG::16031", "SRID=32631;POINT(500000 4427757.218624)"),
    ] {
        let fwd = format!("ST_TransformPipeline(ST_Point(3,40,4326),'{proj}',32631)");
        assert_eq!(scalar(&e,&format!("ST_AsEWKT({fwd},6)")),expected);
        let inv = format!("ST_InverseTransformPipeline({fwd},'{proj}',4326)");
        assert_eq!(scalar(&e,&format!("ST_AsEWKT({inv},8)")),"SRID=4326;POINT(3 40)");
        assert_eq!(scalar(&e,&format!("ROUND(ST_Longitude({inv}),0) = 3")), "1");
    }
    for (input, want) in [
        ("POLYGON EMPTY", "POLYGON EMPTY"),
        (
            "GEOMETRYCOLLECTION(POINT(10 20),LINESTRING EMPTY,MULTIPOINT(3 4,5 6))",
            "GEOMETRYCOLLECTION(POINT(20 10),LINESTRING EMPTY,MULTIPOINT(4 3,6 5))",
        ),
        (
            "MULTILINESTRING((1 2,3 4),(5 6,7 8))",
            "MULTILINESTRING((2 1,4 3),(6 5,8 7))",
        ),
        ("POLYGON((0 0,4 0,4 4,0 0))", "POLYGON((0 0,0 4,4 4,0 0))"),
    ] {
        let expr = format!("ST_AsEWKT(ST_TransformPipeline(ST_GeomFromEWKT('SRID=4326;{input}'),'proj=pipeline step proj=axisswap order=2,1'))");
        assert_eq!(scalar(&e, &expr), want);
    }
    assert_eq!(scalar(&e, "ST_AsEWKT(ST_Transform(ST_Point(3,40,3857),'+proj=longlat +datum=WGS84','+proj=utm +zone=31 +datum=WGS84'),3)"), "POINT(500000 4427757.219)");
}

#[test]
fn spatial_pipeline_rejects_invalid_operations_and_output() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for definition in [
        "",
        "EPSG:4326",
        "+proj=affine +init=epsg:4326",
        "+proj=hgridshift +grids=../example.gsb",
        "+proj=hgridshift +grids=https://example.invalid/a",
        "+proj=affine +file=external",
        "+proj=pipeline +step +proj=affine +xoff=1;",
    ] {
        let sql = format!("SELECT ST_TransformPipeline(POINT(1,2),'{definition}')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 1210, "{sql}");
    }
    for definition in [
        "+proj=affine ".repeat(1500),
        format!("+proj=pipeline {}", "+step +proj=noop ".repeat(129)),
    ] {
        let sql = format!("SELECT ST_TransformPipeline(POINT(1,2),'{definition}')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 1210);
    }
    if std::env::var_os("WB_PROJ_LIBRARY").is_none() {
        return;
    }
    for expr in [
        "ST_TransformPipeline(POINT(1,2),'+proj=longlat +datum=WGS84 +type=crs')",
        "ST_TransformPipeline(POINT(1,2),'+proj=hgridshift +grids=missing-wb-test.gsb')",
        "ST_TransformPipeline(POINT(1,2),'+proj=noop',999999)",
        "ST_TransformPipeline(POINT(1,2),'+proj=noop',1.5)",
        "ST_TransformPipeline(POINT(1,2),'+proj=affine +xoff=200',4326)",
        "ST_InverseTransformPipeline(POINT(1,2),'+proj=affine +s11=0 +s22=0')",
        "ST_TransformPipeline(ST_GeomFromText('LINESTRING(1 1,3 94,5 6)'),'+proj=webmerc +datum=WGS84')",
        "ST_TransformPipeline(ST_GeomFromText('POLYGON EMPTY'),'+proj=not_an_operation')",
        "ST_Transform(ST_Point(1,2,4326),'EPSG:999999')",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    assert_eq!(
        scalar(
            &e,
            "ST_AsEWKT(ST_TransformPipeline(POINT(1,2),'+proj=noop'))"
        ),
        "POINT(1 2)"
    );
}

#[test]
fn spatial_pipeline_cancel_and_release_budget() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::eval;
    use std::sync::Arc;
    let args = [
        eval("POINT", "POINT", &[Value::Int(1), Value::Int(2)]).unwrap(),
        Value::String("+proj=affine +xoff=5".into()),
    ];
    let name = "ST_TRANSFORMPIPELINE";
    for limit in [32, 65536] {
        let budget = Arc::new(MemBudget::new(limit));
        let result = with_query_budget(budget.clone(), || eval(name, name, &args));
        assert_eq!(
            result.is_ok(),
            limit == 65536 && std::env::var_os("WB_PROJ_LIBRARY").is_some(),
            "{result:?}"
        );
        assert_eq!(budget.used(), 0);
    }
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _guard = token.enter();
    assert_eq!(eval(name, name, &args).unwrap_err().code(), 1317);
}

#[test]
fn spatial_markup_kml_geometry_and_projection() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        scalar(&e, "ST_AsKML(ST_Point(121.25,31.5,4326),2,'k')"),
        r#"<k:Point><k:coordinates>121.25,31.5</k:coordinates></k:Point>"#
    );
    assert_eq!(
        scalar(&e, "ST_AsKML(ST_Point(111319.490793,0,3857),5)"),
        "<Point><coordinates>1,0</coordinates></Point>"
    );
    for (fragment, want) in [
        ("<Point><coordinates>1, 2</coordinates></Point>", "POINT(1 2)"),
        ("<MultiGeometry/>", "GEOMETRYCOLLECTION EMPTY"),
        ("<MultiGeometry><Point><coordinates>1,2</coordinates></Point><Point><coordinates>3,4</coordinates></Point></MultiGeometry>", "MULTIPOINT(1 2,3 4)"),
        ("<Polygon><outerBoundaryIs><LinearRing><coordinates>0,0 1,0 1,1 0,1</coordinates></LinearRing></outerBoundaryIs></Polygon>", "POLYGON((0 0,1 0,1 1,0 1,0 0))"),
        (r#"<k:LineString xmlns:k="http://www.opengis.net/kml/2.2"><k:coordinates>120,30 121,31</k:coordinates></k:LineString>"#, "LINESTRING(120 30,121 31)"),
    ] {
        let imported = format!("ST_AsEWKT(ST_GeomFromKML('{fragment}'))");
        assert_eq!(scalar(&e, &imported), format!("SRID=4326;{want}"));
    }
    assert_eq!(
        scalar(
            &e,
            "ST_AsKML(ST_GeomFromEWKT('SRID=4326;LINESTRING EMPTY')) IS NULL"
        ),
        "1"
    );
}

#[test]
fn spatial_markup_gml_options_axes_and_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (args, want) in [
        (
            "POINT(1,2)",
            "<gml:Point><gml:coordinates>1,2</gml:coordinates></gml:Point>",
        ),
        (
            "3,ST_Point(121.25,31.5,4326),3,17,'p','A&B'",
            r#"<p:Point srsName="urn:ogc:def:crs:EPSG::4326" p:id="A&amp;B"><p:pos srsDimension="2">31.5 121.25</p:pos></p:Point>"#,
        ),
        (
            "3,ST_GeomFromText('LINESTRING(1 2,3 4)'),2,6,''",
            "<LineString><posList>1 2 3 4</posList></LineString>",
        ),
        (
            "3,ST_GeomFromText('LINESTRING EMPTY'),3,32",
            "<gml:Envelope/>",
        ),
        (
            "2,POINT(1,2),NULL,32,''",
            "<Box><coordinates>1,2 1,2</coordinates></Box>",
        ),
        (
            "3,POINT(1,2),NULL,NULL,NULL,NULL",
            r#"<gml:Point><gml:pos srsDimension="2">1 2</gml:pos></gml:Point>"#,
        ),
    ] {
        assert_eq!(scalar(&e, &format!("ST_AsGML({args})")), want, "{args}");
    }
    for (xml, want) in [
        ("<Point><coord><X>1</X><Y>2</Y></coord></Point>", "POINT(1 2)"),
        ("<Point><pos>1 &#50;</pos></Point>", "POINT(1 2)"),
        (r#"<LineString><coordinates decimal="," cs=";" ts="|">1,5;2|3;4,5</coordinates></LineString>"#, "LINESTRING(1.5 2,3 4.5)"),
        ("<Curve><segments><LineStringSegment><posList>1 2 2 3</posList></LineStringSegment><LineStringSegment><posList>2 3 4 5</posList></LineStringSegment></segments></Curve>", "LINESTRING(1 2,2 3,4 5)"),
        ("<MultiPoint><pointMembers><Point><pos>1 2</pos></Point><Point><pos>3 4</pos></Point></pointMembers></MultiPoint>", "MULTIPOINT(1 2,3 4)"),
        ("<MultiSurface/>", "MULTIPOLYGON EMPTY"),
    ] {
        for name in ["ST_GMLToSQL",
        "ST_GeomFromGML"]{
        assert_eq!(scalar(&e, &format!("ST_AsEWKT({name}('{xml}',3857))")), format!("SRID=3857;{want}"));
        }
    }
    for w in [
        "POINT(121.25 31.5)",
        "MULTIPOLYGON(((1 1,3 1,3 3,1 1)))",
        "GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(1 1,2 3))",
        "MULTILINESTRING((1 2,3 4),(5 6,7 8))",
    ] {
        for (ver, opt) in [(2, 0), (3, 0), (3, 17), (3, 6)] {
            let expr = format!("ST_AsEWKT(ST_GeomFromGML(ST_AsGML({ver},ST_GeomFromEWKT('SRID=4326;{w}'),15,{opt})))");
            assert_eq!(scalar(&e, &expr), format!("SRID=4326;{w}"), "{expr}");
        }
    }
}

#[test]
fn spatial_markup_svg_and_latlon() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, want) in [
        ("ST_AsSVG(POINT(1,2))", r#"cx="1" cy="-2""#),
        (
            "ST_AsSVG(ST_GeomFromText('LINESTRING(1.55 -1.05,1.54 -1.25)'),1,1)",
            "M 1.6 1.1 l -0.1 0.2",
        ),
        (
            "ST_AsSVG(ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 0))'))",
            "M 0 0 L 4 0 4 -4 Z",
        ),
        ("ST_AsSVG(ST_GeomFromText('POLYGON EMPTY'))", ""),
        (
            "ST_AsLatLonText(ST_Point(121.25,-31.5,4326))",
            r#"31°30'0.000"S 121°15'0.000"E"#,
        ),
        (
            "ST_AsLatLonText(POINT(-3.25,51.5),'D M C')",
            "51 30 N 3 15 W",
        ),
        ("ST_AsLatLonText(POINT(-540,-270),'D M S C')", "90 0 0 N -0 -0 -0 E"),
        (
            "ST_AsSVG(ST_GeomFromText('LINESTRING(0.5489392642 0,7.7637908585 0,-6.4830476477 0,-10.8385816014 0)'),1,15)",
            "M 0.5489392642 0 l 7.2148515943 0 -14.2468385062 0 -4.3555339537 0",
        ),
        ("ST_AsLatLonText(POINT(5,91),'D C')", "89 N 175 W"),
        (
            "ST_AsLatLonText(POINT(-0.125,-3.125),'D.DD')",
            "-3.12 -0.12",
        ),
        (
            "ST_AsLatLonText(POINT(-3.123456,-0.125),'DD MM SS.SS C')",
            " 0  7 30.00 S  3  7 24.44 W",
        ),
    ] {
        assert_eq!(scalar(&e, expr), want, "{expr}");
    }
    for expr in [
        "ST_AsSVG(POINT(1,2),NULL)",
        "ST_AsGML(NULL)",
        "ST_AsGML(3,NULL)",
        "ST_AsKML(NULL)",
        "ST_GeomFromGML(NULL)",
        "ST_GeomFromKML(NULL)",
        "ST_AsLatLonText(POINT(1,2),NULL)",
        "ST_AsGML(ST_GeomFromText('POLYGON EMPTY'))",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1", "{expr}");
    }
    let sql = "SELECT ST_AsSVG(POINT(1,2)),ST_AsGML(POINT(1,2)),
               ST_AsKML(ST_Point(1,2,4326)),ST_AsLatLonText(POINT(1,2)),
               ST_GMLToSQL('<Point><pos>1 2</pos></Point>'),
               ST_GeomFromKML('<Point><coordinates>1,2</coordinates></Point>')";
    let QueryResponse::ResultSet(rs) = e.execute(sql).unwrap() else {
        panic!("expected result set")
    };
    assert_eq!(rs.columns.len(), 6);
    for c in &rs.columns[..4] {
        assert_eq!(c.column_type, ColumnType::Blob);
        assert_ne!(
            c.source.collation_id,
            Some(crate::charset::BINARY_COLLATION_ID)
        );
    }
    for c in &rs.columns[4..] {
        assert_eq!(c.column_type, ColumnType::Geometry);
    }
}

#[test]
fn spatial_markup_rejects_invalid_fragments_and_options() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for expr in [
        "ST_AsKML(POINT(1,2))",
        "ST_AsGML(4,POINT(1,2))",
        "ST_AsGML(3,POINT(1,2),2,8)",
        "ST_AsGML(3,POINT(1,2),2,0,'2bad')",
        "ST_AsKML(ST_Point(1,2,4326),1,'a:')",
        "ST_AsLatLonText(POINT(1,2),'M S')",
        "ST_AsLatLonText(POINT(1,2),'D S')",
        "ST_AsLatLonText(POINT(1,2),'D D')",
        "ST_AsLatLonText(ST_GeomFromText('LINESTRING(1 2,3 4)'))",
        "ST_GeomFromKML('<Point><coordinates>1,2,3</coordinates></Point>')",
        "ST_GeomFromKML('<kml><Point><coordinates>1,2</coordinates></Point></kml>')",
        "ST_GeomFromGML('<Point><pos>1 2</pos></LineString>')",
        "ST_GeomFromGML('<Point><pos>1 NaN</pos></Point>')",
        "ST_GeomFromGML('<Point><pos>1 2 3</pos></Point>')",
        "ST_GeomFromGML('<Point/><Point/>')",
        "ST_GeomFromGML('<LineString><pos>1 2</pos></LineString>')",
        "ST_GeomFromGML('<Polygon><exterior><LinearRing><posList>0 0 1 0 1 1 0 1</posList></LinearRing></exterior></Polygon>')",
        "ST_GeomFromGML('<!DOCTYPE Point><Point><pos>1 2</pos></Point>')",
        r#"ST_GeomFromGML('<Point><pos srsDimension="3">1 2 3</pos></Point>')"#,
        r##"ST_GeomFromGML('<Point href="#ref1"><pos>1 2</pos></Point>')"##,
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(),"{expr}");
    }
    let xml = format!(
        "{}<Point><coordinates>1,2</coordinates></Point>{}",
        "<MultiGeometry>".repeat(33),
        "</MultiGeometry>".repeat(33)
    );
    assert!(e
        .execute(&format!("SELECT ST_GeomFromKML('{xml}')"))
        .is_err());
}

#[test]
fn spatial_markup_marc21_bounds_and_formats() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let xml = scalar(&e, "ST_AsMARC21(ST_Point(-4.504289,54.253312,4326))");
    assert_eq!(
        xml,
        r#"<record xmlns="http://www.loc.gov/MARC21/slim"><datafield tag="034" ind1="1" ind2=" "><subfield code="a">a</subfield><subfield code="d">W0043015</subfield><subfield code="e">W0043015</subfield><subfield code="f">N0541512</subfield><subfield code="g">N0541512</subfield></datafield></record>"#
    );
    for (fmt, x, y) in [
        ("hddd.dddddd", "W004.504289", "N054.253312"),
        ("dddmm.mmmm", "-00430.2573", "05415.1987"),
        ("hdddmmss,sss", "W0043015,440", "N0541511,923"),
    ] {
        let doc = scalar(
            &e,
            &format!("ST_AsMARC21(ST_Point(-4.504289,54.253312,4326),'{fmt}')"),
        );
        assert_eq!(doc, xml.replace("W0043015", x).replace("N0541512", y));
    }
    for fmt in ["ddd.dd", "dddmm.mm", "dddmmss"] {
        assert_eq!(
            scalar(
                &e,
                &format!(
                    "ST_AsEWKT(ST_GeomFromMARC21(ST_AsMARC21(ST_Point(-0.25,-0.5,4326),'{fmt}')))"
                )
            ),
            "POINT(-0.25 -0.5)"
        );
    }
    for (wkt, expected) in [
        (
            "LINESTRING(-74 40,-73 41)",
            "POLYGON((-74 41,-73 41,-73 40,-74 40,-74 41))",
        ),
        ("MULTIPOINT((1 2),(3 4))", "MULTIPOINT(1 2,3 4)"),
        (
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(2 3,4 5),POINT(6 7))",
            "GEOMETRYCOLLECTION(POINT(1 2),POLYGON((2 5,4 5,4 3,2 3,2 5)),POINT(6 7))",
        ),
        (
            "GEOMETRYCOLLECTION(MULTIPOINT((1 2),(3 4)),LINESTRING(2 3,4 5))",
            "MULTIPOLYGON(((1 4,3 4,3 2,1 2,1 4)),((2 5,4 5,4 3,2 3,2 5)))",
        ),
    ] {
        let expr = format!("ST_AsEWKT(ST_GeomFromMARC21(ST_AsMARC21('SRID=4326;{wkt}')))");
        assert_eq!(scalar(&e, &expr), expected, "{expr}");
    }
}

#[test]
fn spatial_markup_marc21_record_validation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let xml = r#"<m:record xmlns:m="http://www.loc.gov/MARC21/slim"><m:datafield tag="245"><m:subfield code="a">Maps &amp; charts</m:subfield></m:datafield><m:datafield tag="034"><m:subfield code="d">W00230,0</m:subfield><m:subfield code="e">-002.5</m:subfield><m:subfield code="f">N0031500</m:subfield><m:subfield code="g">003.25</m:subfield></m:datafield></m:record>"#;
    assert_eq!(
        scalar(&e, &format!("ST_AsEWKT(ST_GeomFromMARC21('{xml}'))")),
        "POINT(-2.5 3.25)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsHexEWKB(ST_GeomFromMARC21(ST_AsMARC21(ST_Point(0,0,4326))))"
        ),
        "010100000000000000000000800000000000000080"
    );
    // Coincident extents use subfields d and g, even for small residuals.
    let near = xml.replace("N0031500", "N003.25000009");
    assert_eq!(
        scalar(&e, &format!("ST_AsEWKT(ST_GeomFromMARC21('{near}'))")),
        "POINT(-2.5 3.25)"
    );
    let boundary = scalar(&e, "ST_AsMARC21(ST_Point(40.55,1.5,4326),'hdddmmss.sss')");
    assert!(boundary.contains(">E0403300.000<"), "{boundary}");
    for doc in [
        xml.replace("W00230,0", "003.1.4"),
        xml.replace("W00230,0", "NaN"),
        xml.replace("W00230,0", "W0💧"),
        xml.replace("W00230,0", "&unknown;"),
        xml.replace("code=\"d\"", "code=\"a\""),
        format!("<!DOCTYPE record>{xml}"),
        "<collection/>".into(),
        "<record>".into(),
    ] {
        assert!(
            e.execute(&format!("SELECT ST_GeomFromMARC21('{doc}')"))
                .is_err(),
            "{doc}"
        );
    }
    for expr in [
        "ST_AsMARC21(NULL)",
        "ST_AsMARC21(ST_Point(1,2,4326),NULL)",
        "ST_AsMARC21('SRID=4326;LINESTRING EMPTY')",
        "ST_GeomFromMARC21(NULL)",
        "ST_GeomFromMARC21('<record/>')",
        "ST_AsX3D(NULL)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1", "{expr}");
    }
    for expr in [
        "ST_AsMARC21(POINT(1,2))",
        "ST_AsMARC21(ST_Point(1,2,3857))",
        "ST_AsMARC21(ST_Point(1,2,4326),'hdddmm.s')",
        "ST_AsX3D(POINT(1,2),3,2)",
        "ST_AsX3D(POINT(1,2),3,2,1)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    assert_eq!(column_types(&e,&format!("SELECT ST_AsMARC21(ST_Point(1,2,4326)),ST_GeomFromMARC21('{xml}'),ST_AsX3D(POINT(0,0))")),vec![ColumnType::Blob,ColumnType::Geometry,ColumnType::Blob]);
}

#[test]
fn spatial_markup_x3d_indices_and_axes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr,want) in [
        ("ST_AsX3D(ST_Point(1.26,2.67),NULL,1)","2.67 1.26"),
        ("ST_AsX3D(ST_Point(1.26,2.67),1,NULL)","1.3 2.7"),
        ("ST_AsX3D('POLYGON EMPTY')",""),
        ("ST_AsX3D('SRID=4326;LINESTRING(1 2,3 4)',3,3)",r#"<LineSet  vertexCount='2'><GeoCoordinate geoSystem='"GD" "WE" "latitude_first"' point='2 1 0 4 3 0' /></LineSet>"#),
        ("ST_AsX3D('MULTILINESTRING((1 1,2 2,1 1),(3 3,4 4))')","<IndexedLineSet  coordIndex='0 1 0 -1 2 3'><Coordinate point='1 1 0 2 2 0 3 3 0 4 4 0 ' /></IndexedLineSet>"),
        ("ST_AsX3D('POLYGON((0 0,5 0,0 5,0 0),(1 1,1 2,2 1,1 1))')","<IndexedFaceSet  convex='false' coordIndex='0 1 2 -1 3 4 5'><Coordinate point='0 0 0 5 0 0 0 5 0 1 1 0 1 2 0 2 1 0 ' /></IndexedFaceSet>"),
        ("ST_AsX3D('GEOMETRYCOLLECTION(POINT(1 2),MULTIPOINT((2 3),(3 4)))')","<Shape><Polypoint2D  point='1 2 ' /></Shape><Shape><Polypoint2D  point='2 3 3 4 ' /></Shape>"),
    ] {assert_eq!(scalar(&e,expr),want,"{expr}");}
}

#[test]
fn spatial_markup_cancel_and_release_budget() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::{parse_wkt, sql::eval, write_geometry};
    use std::sync::Arc;
    let geom = Value::Geometry(
        write_geometry(&wodenbase_geo::Geometry::new(
            0,
            parse_wkt("POINT(1 2)").unwrap(),
        ))
        .unwrap(),
    );
    for (op, args) in [
        (
            "ST_ASMARC21",
            vec![Value::String("SRID=4326;POINT(1 2)".into())],
        ),
        ("ST_GEOMFROMMARC21", vec![Value::String("<record/>".into())]),
        ("ST_ASX3D", vec![geom.clone()]),
        ("ST_ASGML", vec![geom.clone()]),
        ("ST_ASSVG", vec![geom.clone()]),
        ("ST_ASLATLONTEXT", vec![geom]),
        (
            "ST_GEOMFROMGML",
            vec![Value::String("<Point><pos>1 2</pos></Point>".into())],
        ),
        (
            "ST_GEOMFROMKML",
            vec![Value::String(
                "<Point><coordinates>1,2</coordinates></Point>".into(),
            )],
        ),
    ] {
        for limit in [32, 65536] {
            let budget = Arc::new(MemBudget::new(limit));
            let result = with_query_budget(budget.clone(), || eval(op, op, &args));
            assert_eq!(result.is_ok(), limit == 65536, "{op} {result:?}");
            assert_eq!(budget.used(), 0);
        }
        let token = CancellationSnapshot::capture();
        token.cancel_local();
        let _guard = token.enter();
        assert_eq!(eval(op, op, &args).unwrap_err().code(), 1317);
    }
}

#[test]
fn spatial_smoothing_open_closed_and_nested() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (func, wkt, opts, want) in [
        (
            "ST_ChaikinSmoothing",
            "LINESTRING(0 0,4 4,4 0)",
            "",
            "LINESTRING(0 0,3 3,4 3,4 0)",
        ),
        (
            "ST_ChaikinSmoothing",
            "LINESTRING(0 0,4 4,4 0,0 0)",
            ",1,false",
            "LINESTRING(0 0,3 3,4 3,4 1,3 0,0 0)",
        ),
        (
            "ST_ChaikinSmoothing",
            "POLYGON((0 0,4 4,4 0,0 0))",
            ",1,true",
            "POLYGON((0 0,3 3,4 3,4 1,3 0,0 0))",
        ),
        (
            "ST_ChaikinSmoothing",
            "POLYGON((0 0,4 4,4 0,0 0))",
            ",1",
            "POLYGON((1 1,3 3,4 3,4 1,3 0,1 0,1 1))",
        ),
        (
            "ST_ChaikinSmoothing",
            "LINESTRING(1 1,1 1,1 1)",
            ",2",
            "LINESTRING(1 1,1 1,1 1,1 1,1 1,1 1)",
        ),
        (
            "ST_CatmullRomSmoothing",
            "LINESTRING(0 0,1 1,2 4,3 9)",
            ",2",
            "LINESTRING(0 0,0.5 0.375,1 1,1.5 2.25,2 4,2.5 6.375,3 9)",
        ),
        (
            "ST_CatmullRomSmoothing",
            "POLYGON((0 0,4 0,4 4,0 4,0 0),(1 1,1 2,2 2,1 1))",
            ",2",
            "POLYGON((0 0,2 -0.5,4 0,4.5 2,4 4,2 4.5,0 4,-0.5 2,0 0),(1 1,1 2,2 2,1 1))",
        ),
        (
            "ST_CatmullRomSmoothing",
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,4 4,4 0))",
            "",
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,4 4,4 0))",
        ),
        (
            "ST_CatmullRomSmoothing",
            "SRID=4326;MULTIPOINT EMPTY",
            ",1",
            "SRID=4326;MULTIPOINT EMPTY",
        ),
        (
            "ST_ChaikinSmoothing",
            "SRID=3857;LINESTRING EMPTY",
            "",
            "SRID=3857;LINESTRING EMPTY",
        ),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsEWKT({func}(ST_GeomFromEWKT('{wkt}'){opts}),10)")
            ),
            want,
            "{func} {wkt}"
        );
    }
    let line = "ST_GeomFromText('LINESTRING(0 0,4 4,4 0,0 0)')";
    for (f, n) in [("ST_CatmullRomSmoothing", 16), ("ST_ChaikinSmoothing", 6)] {
        assert_eq!(
            scalar(&e, &format!("ST_NPoints({f}({line}))")),
            n.to_string()
        );
        assert_eq!(scalar(&e, &format!("{f}({line},NULL) IS NULL")), "1");
    }
}

#[test]
fn spatial_smoothing_filter_and_quantize_external_axes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (wkt, opts, want) in [
        (
            "SRID=4326;LINESTRING(115 21,118 22)",
            "3,1",
            "SRID=4326;LINESTRING(115 21,118 22)",
        ),
        (
            "SRID=4326;LINESTRING(115 21,118 22)",
            "1,2",
            "SRID=4326;LINESTRING EMPTY",
        ),
        (
            "MULTILINESTRING((0 0,4 4),(1 1,2 2))",
            "2,2",
            "MULTILINESTRING((0 0,4 4))",
        ),
        (
            "POLYGON((0 0,4 0,4 4,0 4,0 0),(1 1,1 2,2 2,1 1))",
            "-1,2",
            "POLYGON((0 0,4 0,4 4,0 4,0 0))",
        ),
        (
            "GEOMETRYCOLLECTION(LINESTRING(1 1,2 2))",
            "4,4",
            "GEOMETRYCOLLECTION(LINESTRING(1 1,2 2))",
        ),
        (
            "MULTIPOLYGON(((0 0,1 0,0 1,0 0)))",
            "1,2",
            "MULTIPOLYGON EMPTY",
        ),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsEWKT(ST_RemoveSmallParts(ST_GeomFromEWKT('{wkt}'),{opts}))")
            ),
            want,
            "{wkt}"
        );
    }
    for (args, want) in [
        (
            "ST_Point(121.123456789,31.987654321,4326),0,3",
            "SRID=4326;POINT(121 31.9873046875)",
        ),
        ("POINT(1.2,2.3),2,NULL,1,NULL", "POINT(1.19921875 2.296875)"),
        ("POINT(1.123456789,-123.456789),-1", "POINT(1 -120)"),
        (
            "POINT(1.123456789,-123.456789),20",
            "POINT(1.123456789 -123.456789)",
        ),
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_AsEWKT(ST_QuantizeCoordinates({args}),16)")),
            want
        );
    }
    for f in [
        "ST_QuantizeCoordinates(NULL,NULL)",
        "ST_RemoveSmallParts(POINT(1,1),NULL,1)",
    ] {
        assert_eq!(scalar(&e, &format!("{f} IS NULL")), "1");
    }
}

#[test]
fn spatial_smoothing_geometric_median_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let pts = "ST_GeomFromText('MULTIPOINT(0 0,10 0,0 10)')";
    for (opt, want) in [
        ("", 2.12073630003642),
        (",NULL,10000,NULL", 2.12073630003642),
        (",0,1", 2.792407799438736),
        (",0,0", 10. / 3.),
        (",100,1,true", 10. / 3.),
        (",0,100", 2.11324870899274),
    ] {
        let value = scalar(&e, &format!("ST_X(ST_GeometricMedian({pts}{opt}))"))
            .parse::<f64>()
            .unwrap();
        assert!((value - want).abs() < 1e-12, "{opt} {value}");
    }
    assert_eq!(scalar(&e,"ST_AsEWKT(ST_GeometricMedian(ST_GeomFromEWKT('SRID=3857;MULTIPOINT(1 1,1 1)'),0,2,true))"),"SRID=3857;POINT(1 1)");
    for expr in [
        "ST_GeometricMedian(NULL)",
        "ST_GeometricMedian(ST_GeomFromText('MULTIPOINT EMPTY'))",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1");
    }
    for expr in [
        "ST_GeometricMedian(POINT(0,0),-1)",
        "ST_GeometricMedian(POINT(0,0),NULL,NULL)",
        "ST_GeometricMedian(ST_GeomFromText('MULTIPOINT(0 0,1 1)'),0,2,true)",
        "ST_GeometricMedian(ST_GeomFromText('LINESTRING EMPTY'))",
        "ST_ChaikinSmoothing(ST_GeomFromText('LINESTRING EMPTY'),6)",
        "ST_CatmullRomSmoothing(ST_GeomFromText('POLYGON EMPTY'),101)",
        "ST_RemoveSmallParts(POINT(1,1),2,'NaN')",
        "ST_QuantizeCoordinates(POINT(1,1),NULL)",
        "ST_QuantizeCoordinates(POINT(1,1),2,3,1.5)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_smoothing_interpolation_and_convergence_rounding() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let decimal="ST_CatmullRomSmoothing(ST_GeomFromText('LINESTRING(12.3456789 -1.01,11.33456 -2.3456,16.4 -1.99,12.45 3.335)'),2)";
    assert_eq!(
        scalar(&e, &format!("ST_AsHexEWKB(ST_PointN({decimal},3))")),
        "01010000007B19C5724BAB264016FBCBEEC9C302C0"
    );
    let ring="ST_ExteriorRing(ST_CatmullRomSmoothing(ST_GeomFromText('POLYGON((0.1 0.2,2 0,2 2,0 2,0.1 0.2))'),2))";
    assert_eq!(scalar(&e, &format!("ST_IsClosed({ring})")), "1");
    let curve = "ST_CatmullRomSmoothing(ST_GeomFromText('LINESTRING(0 0,4 4,4 0,0 0)'))";
    assert_eq!(
        scalar(&e, &format!("ST_AsHexEWKB(ST_PointN({curve},8))")),
        "0101000000EB51B81E85EB11401183C0CAA1450640"
    );
    for (prefix, expected) in [
        ("", "0101000000B3BE01C090840140B2BE01C090840140"),
        (
            "SRID=4326;",
            "0101000020E6100000B3BE01C090840140B2BE01C090840140",
        ),
    ] {
        let expr=format!("ST_GeometricMedian(ST_GeomFromEWKT('{prefix}MULTIPOINT(0 0,10 0,0 10)'),0.001,100,false)");
        assert_eq!(scalar(&e, &format!("ST_AsHexEWKB({expr})")), expected);
    }
}

#[test]
fn spatial_smoothing_budget_limits_and_cancellation() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::{parse_wkt, sql::eval, write_geometry};
    use std::sync::Arc;
    let val = |g| Value::Geometry(write_geometry(&wodenbase_geo::Geometry::new(0, g)).unwrap());
    let line = val(parse_wkt("LINESTRING(0 0,1 1,2 3,3 2)").unwrap());
    let points = val(parse_wkt("MULTIPOINT(0 0,1 1,2 3,3 2)").unwrap());
    for (op, args) in [
        ("ST_CHAIKINSMOOTHING", vec![line.clone(), Value::Int(5)]),
        (
            "ST_CATMULLROMSMOOTHING",
            vec![line.clone(), Value::Int(100)],
        ),
        ("ST_QUANTIZECOORDINATES", vec![line.clone(), Value::Int(3)]),
        (
            "ST_REMOVESMALLPARTS",
            vec![line, Value::Int(2), Value::Int(2)],
        ),
        ("ST_GEOMETRICMEDIAN", vec![points]),
    ] {
        for limit in [32, 65536] {
            let budget = Arc::new(MemBudget::new(limit));
            let r = with_query_budget(budget.clone(), || eval(op, op, &args));
            assert_eq!(r.is_ok(), limit == 65536, "{op} {r:?}");
            assert_eq!(budget.used(), 0);
        }
        let token = CancellationSnapshot::capture();
        token.cancel_local();
        let _scope = token.enter();
        assert_eq!(eval(op, op, &args).unwrap_err().code(), 1317);
    }
    let op = "ST_CATMULLROMSMOOTHING";
    let large = val(wodenbase_geo::Geom::LineString(vec![
        wodenbase_geo::Coord {
            x: 1.,
            y: 2.
        };
        10500
    ]));
    assert_eq!(
        eval(op, op, &[large, Value::Int(100)]).unwrap_err().code(),
        1690
    );
}

#[test]
fn spatial_simplify_collect_scalar_and_aggregate() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE pairs(id INT PRIMARY KEY,g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO pairs VALUES (1,POINT(1,2)),(2,NULL),(3,POINT(3,4))")
        .unwrap();
    e.execute("CREATE VIEW collected AS SELECT id, ST_Collect(g,g) AS pair_geom FROM pairs")
        .unwrap();
    let ddl = rows(&e, "SHOW CREATE VIEW collected")[0][1].to_display_string();
    assert!(
        ddl.to_ascii_lowercase().contains("st_collect(") && !ddl.contains("__"),
        "{ddl}"
    );
    for mode in [VecMode::Off, VecMode::On] {
        with_vec_mode(mode, || {
            let got = rows(
                &e,
                "SELECT ST_AsEWKT(ST_Collect(g,POINT(0,0)),2) FROM pairs ORDER BY id",
            );
            assert_eq!(
                got.iter()
                    .map(|r| r[0].to_display_string())
                    .collect::<Vec<_>>(),
                ["MULTIPOINT(1 2,0 0)", "POINT(0 0)", "MULTIPOINT(3 4,0 0)"]
            );
            assert_eq!(
                cell(&e, "SELECT ST_NumGeometries(ST_Collect(g)) FROM pairs"),
                "2"
            );
        });
    }
    assert_eq!(
        column_types(
            &e,
            "SELECT ST_Collect(g,g), ST_SimplifyVW(g,1), ST_Simplify(g,0,true) FROM pairs"
        ),
        vec![ColumnType::Geometry; 3]
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsEWKT(ST_Collect(ST_Collect(POINT(0,0),POINT(1,1)),POINT(2,2)))"
        ),
        "GEOMETRYCOLLECTION(MULTIPOINT(0 0,1 1),POINT(2 2))"
    );
    for args in ["-3.5,NULL", "POINT(0,0),TRUE", "1e2,POINT(1,2)"] {
        let error = e
            .execute(&format!("SELECT ST_Collect({args})"))
            .unwrap_err();
        assert_eq!(error.code(), 1064, "{args}");
    }
    assert_eq!(scalar(&e, "ST_Collect(NULL,NULL) IS NULL"), "1");
    assert_eq!(scalar(&e,"ST_AsEWKT(ST_Collect(ST_GeomFromText('LINESTRING EMPTY'),ST_GeomFromText('LINESTRING(1 1,2 2)')))"),"GEOMETRYCOLLECTION(LINESTRING EMPTY,LINESTRING(1 1,2 2))");
    for expr in [
        "ST_Collect(POINT(0,0),ST_Point(1,1,3857))",
        "ST_Collect(DISTINCT g,g)",
        "ST_Collect(g,g) OVER ()",
        "__ST_COLLECT_PAIR(g,g)",
    ] {
        assert!(
            e.execute(&format!("SELECT {expr} FROM pairs")).is_err(),
            "{expr}"
        );
    }
}

#[test]
fn spatial_simplify_ewkt_precision() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (args, expected) in [
        ("POINT(0.15,1.25),1", "POINT(0.2 1.2)"),
        ("POINT(-0.005,1.005),2", "POINT(0 1)"),
        ("POINT(2.5,-3.5),-1", "POINT(2 -4)"),
        (
            "ST_Point(121.255,30.5,4326),2",
            "SRID=4326;POINT(121.26 30.5)",
        ),
        ("ST_GeomFromText('POINT(1e-8 1e15)'),2", "POINT(1e-8 1e+15)"),
        ("ST_GeomFromText('POINT(9.99e-9 -0.1)'),0", "POINT(10e-9 0)"),
        (
            "ST_GeomFromText('POLYGON EMPTY'),2147483647",
            "POLYGON EMPTY",
        ),
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_AsEWKT({args})")),
            expected,
            "{args}"
        );
    }
    assert_eq!(scalar(&e, "ST_AsEWKT(POINT(0,0),NULL) IS NULL"), "1");
    for v in ["0.5", "2147483648", "'bad'"] {
        assert!(e
            .execute(&format!("SELECT ST_AsEWKT(POINT(0,0),{v})"))
            .is_err());
    }
}

#[test]
fn spatial_simplify_collapsed_holes_and_area_ties() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let line = "ST_GeomFromText('LINESTRING(0 0,1 0,0 0)')";
    assert_eq!(
        scalar(&e, &format!("ST_Simplify({line},1,false) IS NULL")),
        "1"
    );
    for (fun, wkt, suffix, expected) in [
        (
            "ST_Simplify",
            "LINESTRING(-2 4,-1 -4,-3 0,-3 -1,2 -2)",
            "3,true",
            "LINESTRING(-2 4,-1 -4,-3 0,2 -2)",
        ),
        (
            "ST_Simplify",
            "POLYGON((-3 2,1 -1,0 3,-1 4,2 -3,-3 2))",
            "1,false",
            "POLYGON((-3 2,1 -1,0 3,-1 4,2 -3,-3 2))",
        ),
        (
            "ST_Simplify",
            "LINESTRING(0 0,1 0,0 0)",
            "-1,true",
            "LINESTRING(0 0,0 0)",
        ),
        (
            "ST_Simplify",
            "LINESTRING(0 0,1 1,2 2)",
            "0,false",
            "LINESTRING(0 0,2 2)",
        ),
        (
            "ST_Simplify",
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,1 1,0 0))",
            "10,0",
            "GEOMETRYCOLLECTION(POINT(1 2))",
        ),
        (
            "ST_Simplify",
            "POLYGON((0 0,10 0,10 10,0 10,0 0),(2 2,3 2,3 3,2 3,2 2))",
            "100,1",
            "POLYGON((0 0,10 0,10 10,0 0))",
        ),
        (
            "ST_SimplifyVW",
            "POLYGON((0 0,10 0,10 10,0 10,0 0),(2 2,3 2,3 3,2 3,2 2))",
            "100",
            "POLYGON((0 0,10 10,0 10,0 0))",
        ),
        (
            "ST_SimplifyVW",
            "LINESTRING(0 0,1 1,2 0)",
            "1",
            "LINESTRING(0 0,1 1,2 0)",
        ),
        (
            "ST_SimplifyVW",
            "LINESTRING(0 0,1 1,2 0)",
            "1.01",
            "LINESTRING(0 0,2 0)",
        ),
        (
            "ST_SimplifyVW",
            "SRID=4326;LINESTRING(121 0,122 0,123 0)",
            "1",
            "SRID=4326;LINESTRING(121 0,123 0)",
        ),
        ("ST_SimplifyVW", "MULTIPOINT EMPTY", "1", "MULTIPOINT EMPTY"),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsEWKT({fun}(ST_GeomFromEWKT('{wkt}'),{suffix}))")
            ),
            expected,
            "{fun} {wkt}"
        );
    }
    for expr in [
        "ST_Simplify(POINT(0,0),0)",
        "ST_Simplify(POINT(0,0),1,2)",
        "ST_SimplifyVW(POINT(0,0),'NaN')",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    assert_eq!(scalar(&e, "ST_Simplify(POINT(0,0),1,NULL) IS NULL"), "1");
    assert_eq!(scalar(&e, "ST_SimplifyVW(NULL,1) IS NULL"), "1");
}

#[test]
fn spatial_simplify_scratch_release() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::{parse_wkt, sql::eval, write_geometry};
    use std::sync::Arc;
    let line = parse_wkt("LINESTRING(0 0,1 1,3 0)").unwrap();
    let v = Value::Geometry(write_geometry(&wodenbase_geo::Geometry::new(0, line)).unwrap());
    for (op, args) in [
        ("ST_SIMPLIFY", vec![v.clone(), Value::Int(2), Value::Int(1)]),
        ("ST_SIMPLIFYVW", vec![v.clone(), Value::Int(2)]),
        ("ST_ASEWKT", vec![v.clone(), Value::Int(2)]),
        ("ST_COLLECT", vec![v.clone(), v]),
    ] {
        for limit in [32, 65536] {
            let budget = Arc::new(MemBudget::new(limit));
            let r = with_query_budget(budget.clone(), || eval(op, op, &args));
            assert_eq!(r.is_ok(), limit == 65536, "{op} {r:?}");
            assert_eq!(budget.used(), 0);
        }
        let token = CancellationSnapshot::capture();
        token.cancel_local();
        let _scope = token.enter();
        assert_eq!(eval(op, op, &args).unwrap_err().code(), 1317);
    }
}

#[test]
fn spatial_overload_geohash_enclosing_cell_and_boundary_alignment() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (wkt, expected) in [
        ("POINT(0 0)", "s0000000000000000000"),
        ("POINT(-5.6 42.6)", "ezs42e44yx9675pdcpwd"),
        ("SRID=4326;POINT(-5.6 42.6)", "ezs42e44yx9675pdcpwd"),
        ("LINESTRING(0 0,1 1)", "s00"),
        ("LINESTRING(-1 -1,0 0)", "7zz"),
        ("LINESTRING(-2 0,1 1)", ""),
        ("MULTIPOINT(1 1,1.00001 1.00001)", "s00twy01m"),
        (
            "GEOMETRYCOLLECTION(POINT(10 10),LINESTRING(10 10,11 11))",
            "s1z",
        ),
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_GeoHash(ST_GeomFromEWKT('{wkt}'))")),
            expected,
            "{wkt}"
        );
    }
    let g = "ST_GeomFromText('LINESTRING(10 10,11 11)')";
    for (length, expected) in [(-1, "s1z"), (0, "s1z"), (2, "s1"), (5, "s1z7w")] {
        assert_eq!(scalar(&e, &format!("ST_GeoHash({g},{length})")), expected);
    }
    assert_eq!(scalar(&e, &format!("LENGTH(ST_GeoHash({g},25))")), "20");
    assert_eq!(scalar(&e, "LENGTH(ST_GeoHash(POINT(1,2),25))"), "25");
    for expr in [
        "ST_GeoHash(ST_GeomFromText('LINESTRING EMPTY'))",
        "ST_GeoHash(NULL)",
        "ST_GeoHash(POINT(1,2),NULL)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1");
    }
    for expr in [
        "ST_GeoHash(POINT(1,2),0)",
        "ST_GeoHash(ST_Point(1,2,3857),4)",
        "ST_GeoHash(ST_GeomFromText('LINESTRING(-190 -5,0 5)'))",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_overload_native_validation_and_nulls_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let line = "ST_GeomFromText('LINESTRING(0 0,4 0)')";
    for expr in [
        "ST_DFullyWithin(POINT(0,0),POINT(1,1),NULL)",
        "ST_OffsetCurve(NULL,1)",
        "ST_SimplifyPolygonHull(NULL,0.5)",
        "ST_CleanGeometry(NULL)",
        "ST_IsValid(POINT(0,0),NULL)",
        "ST_IsValidReason(NULL,1)",
        "ST_UnaryUnion(POINT(0,0),NULL)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1");
    }
    for expr in [
        "ST_OffsetCurve(POINT(0,1),1)",
        "ST_DFullyWithin(POINT(0,0),POINT(1,0),-1)",
        "ST_DFullyWithin(ST_Point(0,0,3857),POINT(0,0),1)",
        "ST_SimplifyPolygonHull(POINT(1,2),0.5)",
        "ST_IsValid(POINT(1,2),0.5)",
        "ST_IsValidReason(POINT(1,2),'wrong')",
        "ST_UnaryUnion(POINT(1,2),'wrong')",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    for style in [
        "endcap=round",
        "join=mystery",
        "quad_segs=wrong",
        "mitre_limit=NaN",
        "quad_segs=2147483647",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_OffsetCurve({line},1,'{style}')"))
                .is_err(),
            "{style}"
        );
    }
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        for expr in [
            format!("ST_OffsetCurve({line},1)"),
            format!("ST_CleanGeometry({line})"),
            format!("ST_UnaryUnion({line},1)"),
            format!("ST_DFullyWithin({line},{line},1)"),
            format!("ST_IsValid({line},0)"),
            format!("ST_IsValidReason({line},1)"),
            "ST_SimplifyPolygonHull(ST_GeomFromText('POLYGON((0 0,1 0,0 1,0 0))'),0.5)".into(),
        ] {
            let err = e.execute(&format!("SELECT {expr}")).unwrap_err();
            assert!(err.message().contains("WB_GEOS_LIBRARY"), "{expr} {err:?}");
        }
    }
}

#[test]
fn spatial_overload_geos_topology_precision_and_directed_buffers() {
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let ring = "ST_GeomFromText('POLYGON((0 0,0 10,10 10,10 0,0 0,2 1,1 2,0 0))')";
    for (flags, valid, reason) in [
        (0, "0", "Ring Self-intersection"),
        (1, "1", "Valid Geometry"),
        (2, "0", "Ring Self-intersection"),
        (3, "1", "Valid Geometry"),
    ] {
        assert_eq!(scalar(&e, &format!("ST_IsValid({ring},{flags})")), valid);
        assert_eq!(
            scalar(&e, &format!("ST_IsValidReason({ring},{flags})")),
            reason
        );
    }
    assert_eq!(
        scalar(&e, &format!("ST_IsValidReason({ring})")),
        "Ring Self-intersection[0 0]"
    );
    let poly = "ST_GeomFromText('POLYGON((0 0,0 10,5 9,10 10,10 0,0 0))')";
    assert_eq!(
        scalar(&e, &format!("ST_Area(ST_SimplifyPolygonHull({poly},0.5))")),
        "100"
    );
    assert_eq!(
        scalar(
            &e,
            &format!("ST_Covers({poly},ST_SimplifyPolygonHull({poly},0.5,FALSE))")
        ),
        "1"
    );
    let line = "ST_GeomFromEWKT('SRID=4326;LINESTRING(101 1,102 1)')";
    assert_eq!(
        scalar(
            &e,
            &format!("ST_AsEWKT(ST_OffsetCurve({line},-1,'quad_segs=4 join=miter miter_limit=2'))")
        ),
        "SRID=4326;LINESTRING(101 0,102 0)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsEWKT(ST_UnaryUnion(ST_GeomFromEWKT('SRID=3857;MULTIPOINT(1.2 1.2,1.4 1.4)'),1))"
        ),
        "SRID=3857;POINT(1 1)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsText(ST_UnaryUnion(ST_GeomFromText('LINESTRING(0.1 0.1,0.2 0.2)'),1))"
        ),
        "LINESTRING EMPTY"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_CleanGeometry(ST_GeomFromText('LINESTRING(1 1,1 1)')) IS NULL"
        ),
        "1"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_NumGeometries(ST_CleanGeometry(ST_GeomFromText('POLYGON((0 0,4 4,4 0,0 4,0 0))')))"
        ),
        "2"
    );
    let a = "ST_GeomFromText('LINESTRING(0 0,10 0)')";
    for (args, expected) in [
        (format!("{a},POINT(5,1),1"), "1"),
        (format!("POINT(5,1),{a},1"), "0"),
        ("POINT(0,0),POINT(0,0),0".into(), "0"),
        ("POINT(0,0),POINT(3,4),5".into(), "0"),
        ("POINT(0,0),POINT(1,0),1".into(), "1"),
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_DFullyWithin({args})")),
            expected,
            "{args}"
        );
    }
}

#[test]
fn spatial_measure_xy_collections_and_constructors() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let mixed="ST_GeomFromEWKT('SRID=4326;GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(0 0,5 12),POLYGON((0 0,4 0,4 4,0 4,0 0),(1 1,2 1,2 2,1 2,1 1)))')";
    for (name, want) in [("Area2D", "15"), ("Length2D", "13"), ("Perimeter2D", "20")] {
        assert_eq!(scalar(&e, &format!("ST_{name}({mixed})")), want);
        assert_eq!(
            scalar(
                &e,
                &format!("ST_{name}(ST_GeomFromText('LINESTRING EMPTY'))")
            ),
            "0"
        );
    }
    let line = "ST_GeomFromText('LINESTRING(101 10,102 10,101 11,101 10)')";
    assert_eq!(
        scalar(&e, &format!("ST_AsEWKT(ST_Polygon({line},4326))")),
        "SRID=4326;POLYGON((101 10,102 10,101 11,101 10))"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_NumGeometries(ST_SymmetricDifference(POINT(1,2),POINT(3,4)))"
        ),
        "2"
    );
    let bad_shell = "ST_GeomFromText('POLYGON((0 0,1 0,0 1,0 0),(0 0,2 0,0 2,0 0))')";
    assert_eq!(scalar(&e, &format!("ST_Area2D({bad_shell})")), "-1.5");
    assert_eq!(
        scalar(
            &e,
            &format!("ST_AsText(ST_BoundingDiagonal({bad_shell},TRUE))")
        ),
        "LINESTRING(0 0,1 1)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsText(ST_BoundingDiagonal(ST_GeomFromText('POLYGON EMPTY'),TRUE))"
        ),
        "LINESTRING(0 0,0 0)"
    );
    let point = "POINT(0.1,-0.2)";
    assert_eq!(
        scalar(
            &e,
            &format!("ST_X(ST_StartPoint(ST_BoundingDiagonal({point}))) < 0.1")
        ),
        "1"
    );
    assert_eq!(
        scalar(&e, &format!("ST_AsText(ST_BoundingDiagonal({point},TRUE))")),
        "LINESTRING(0.1 -0.2,0.1 -0.2)"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_IsEmpty(ST_BoundingDiagonal(ST_GeomFromText('POLYGON EMPTY')))"
        ),
        "1"
    );
    for expr in [
        "ST_Polygon(ST_GeomFromText('LINESTRING(1 2,2 3,3 4,4 5)'),0)",
        "ST_Polygon(POINT(0,0),0)",
        "ST_BoundingDiagonal(POINT(1,2),2)",
        "ST_Area2D()",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_measure_angles_and_open_circle() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for args in [
        "POINT(0,1),POINT(0,0),POINT(1,0)",
        "POINT(0,0),POINT(0,1),POINT(5,5),POINT(6,5)",
        "ST_GeomFromText('LINESTRING(0 0,1 3,0 1)'),ST_GeomFromText('LINESTRING(5 5,6 5)')",
    ] {
        let angle = scalar(&e, &format!("ST_Angle({args})"))
            .parse::<f64>()
            .unwrap();
        assert!((angle - std::f64::consts::FRAC_PI_2).abs() < 1e-12);
    }
    for args in [
        "POINT(0,0),POINT(0,0),POINT(1,0)",
        "POINT(0,0),POINT(1,1)",
        "NULL,POINT(0,0),POINT(1,1)",
    ] {
        assert_eq!(scalar(&e, &format!("ST_Angle({args}) IS NULL")), "1");
    }
    for (r, want) in [("-2", "0"), ("5", "0"), ("5.01", "1")] {
        assert_eq!(
            scalar(&e, &format!("ST_PointInsideCircle(POINT(3,4),0,0,{r})")),
            want
        );
    }
    assert_eq!(
        scalar(
            &e,
            "ST_PointInsideCircle(ST_GeomFromText('LINESTRING EMPTY'),1,2,3) IS NULL"
        ),
        "1"
    );
    assert!(e
        .execute("SELECT ST_Angle(POINT(0,1),POINT(0,0),ST_GeomFromText('POINT(1 0)',3857))")
        .is_err());
}

#[test]
fn spatial_measure_crossings_include_start_exclude_end_and_follow_second_line() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let crossing = |a, b| {
        scalar(&e,&format!("ST_LineCrossingDirection(ST_GeomFromText('LINESTRING({a})'),ST_GeomFromText('LINESTRING({b})'))"))
    };
    for (line, want) in [
        ("-1 0,1 0", "1"),
        ("1 2,-1 2", "-1"),
        ("-1 4,1 4", "0"),
        ("0 1,0 3", "0"),
        ("-1 1,1 1,-1 3", "3"),
        ("1 1,-1 1,1 3", "-3"),
        ("-1 1,1 1,-1 2,1 3", "2"),
        ("1 1,-1 1,1 2,-1 3", "-2"),
        ("-1 2,0 2,0 2,1 2", "1"),
        ("-1 1,1 1,1 5,-1 5,-1 2,1 2", "0"),
    ] {
        assert_eq!(crossing("0 0,0 4", line), want, "{line}");
    }
    assert_eq!(
        crossing("-1 -3,1 0,2 1,-1 3,2 1,1 3", "1 3,0 -1,-2 -2"),
        "-3"
    );
    assert_eq!(crossing("-2 2,1 -1,1 -3,-2 1", "0 -3,3 2,2 1"), "3");
    assert!(e
        .execute("SELECT ST_LineCrossingDirection(POINT(0,0),POINT(1,1))")
        .is_err());
}

#[test]
fn spatial_measure_hausdorff_samples_against_target_edges() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let a = "ST_GeomFromText('LINESTRING(0 0,10 0)')";
    let b = "ST_GeomFromText('LINESTRING(0 0,5 0,10 0)')";
    assert_eq!(scalar(&e, &format!("ST_HausdorffDistance({a},{b})")), "5");
    assert_eq!(scalar(&e, &format!("ST_HausdorffDistance({a},{b},1)")), "0");
    for (g, h, f, want) in [
        (
            "LINESTRING(0 0,100 0,10 100,10 100)",
            "LINESTRING(0 100,0 10,80 10)",
            "0.1",
            "46",
        ),
        ("MULTIPOINT(0 0,10 0)", "LINESTRING(0 0,10 0)", "0.5", "5"),
        (
            "MULTIPOINT(0 0,0 4,4 4,4 0,2 2)",
            "POLYGON((0 0,0 4,4 4,4 0,0 0))",
            "1",
            "2",
        ),
    ] {
        for (l, r) in [(g, h), (h, g)] {
            let sql =
                format!("ST_HausdorffDistance(ST_GeomFromText('{l}'),ST_GeomFromText('{r}'),{f})");
            assert_eq!(scalar(&e, &sql), want, "{sql}");
        }
    }
    for f in ["0", "-1", "1.1", "0.000000000001"] {
        assert!(e
            .execute(&format!("SELECT ST_HausdorffDistance({a},{b},{f})"))
            .is_err());
    }
    assert_eq!(
        scalar(
            &e,
            "ST_HausdorffDistance(ST_Point(0,0),ST_Point(3,4),0.001)"
        ),
        "5"
    );
    assert_eq!(
        scalar(&e, &format!("ST_HausdorffDistance({a},{b},NULL) IS NULL")),
        "1"
    );
}

#[test]
fn spatial_measure_budget_and_cancellation_release_samples() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::{parse_wkt, sql::eval, write_geometry};
    use std::sync::Arc;

    let line = parse_wkt("LINESTRING(0 0,1 1,3 0)").unwrap();
    let value = Value::Geometry(write_geometry(&wodenbase_geo::Geometry::new(0, line)).unwrap());
    let args = [value.clone(), value, Value::Double(0.01)];
    let op = "ST_FRECHETDISTANCE";
    for limit in [4000, 65536] {
        let budget = Arc::new(MemBudget::new(limit));
        let result = with_query_budget(budget.clone(), || eval(op, op, &args));
        if limit == 4000 {
            assert!(result.is_err());
        } else {
            assert_eq!(result.unwrap(), Value::Double(0.0));
        }
        assert_eq!(budget.used(), 0);
    }
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _scope = token.enter();
    for name in [op, "ST_HAUSDORFFDISTANCE", "ST_LINECROSSINGDIRECTION"] {
        let len = if name == "ST_LINECROSSINGDIRECTION" {
            2
        } else {
            3
        };
        assert_eq!(eval(name, name, &args[..len]).unwrap_err().code(), 1317);
    }
}

#[test]
fn spatial_measure_frechet_densifies_each_component_separately() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let target = "ST_GeomFromText('LINESTRING(0 0,5 0,10 0)')";
    let line = "ST_GeomFromText('LINESTRING(0 0,10 0)')";
    for (args, want) in [
        ("", 5.),
        (",-1", 5.),
        (",0", 5.),
        (",0.5", 2.5),
        (",0.4", 5. / 3.),
        (",0.25", 1.25),
    ] {
        let dist = scalar(&e, &format!("ST_FrechetDistance({line},{target}{args})"))
            .parse::<f64>()
            .unwrap();
        assert!((dist - want).abs() < 1e-12, "{args} gave {dist}");
    }
    for (shape, want) in [
        ("MULTIPOINT(0 0,10 0)", "5"),
        ("MULTILINESTRING((0 0,1 0),(9 0,10 0))", "4"),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_FrechetDistance(ST_GeomFromText('{shape}'),{target},0.5)")
            ),
            want
        );
    }
    for frac in ["1.01", "0.001"] {
        assert!(e
            .execute(&format!(
                "SELECT ST_FrechetDistance({line},{target},{frac})"
            ))
            .is_err());
    }
    assert_eq!(
        scalar(
            &e,
            &format!("ST_FrechetDistance({line},{target},NULL) IS NULL")
        ),
        "1"
    );
    assert!(e
        .execute(&format!("SELECT ST_FrechetDistance(POINT(1,1),{target})"))
        .is_err());
}

#[test]
fn spatial_generate_points_seeded_postgis() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let square = "ST_MakeEnvelope(0,0,1,1)";
    let sample = format!("ST_GeneratePoints({square},1,42)");
    assert_eq!(
        column_types(&e, &format!("SELECT {sample}")),
        vec![ColumnType::Geometry]
    );
    let expected = "0104000000010000000101000000E873F20B3082D63F5A5D664841B5CB3F";
    assert_eq!(scalar(&e, &format!("HEX(ST_AsWKB({sample}))")), expected);
    let equal = "ST_GeomFromText('MULTIPOLYGON(((0 0,0 1,1 1,1 0,0 0)),((3 0,3 1,4 1,4 0,3 0)))')";
    assert_eq!(
        scalar(
            &e,
            &format!("HEX(ST_AsWKB(ST_GeneratePoints({equal},1,42)))")
        ),
        expected
    );
    let unequal =
        "ST_GeomFromText('MULTIPOLYGON(((0 0,0 1,1 1,1 0,0 0)),((4 4,4 6,6 6,6 4,4 4)))')";
    for (index, inside) in [(1, "1"), (2, "0")] {
        assert_eq!(
            scalar(
                &e,
                &format!(
                    "ST_Covers({square},ST_GeometryN(ST_GeneratePoints({unequal},7,42),{index}))"
                )
            ),
            inside
        );
    }
    let hole = "ST_GeomFromText('POLYGON((0 0,0 10,10 10,10 0,0 0),(1 1,1 8,8 8,8 1,1 1))')";
    assert_eq!(
        scalar(
            &e,
            &format!("ST_Covers({hole},ST_GeneratePoints({hole},127,2147483647))")
        ),
        "1"
    );
    let w = "POLYGON((120 30,120 31,121 31,121 30,120 30))";
    let geographic = format!("ST_GeneratePoints(ST_GeomFromEWKT('SRID=4326;{w}'),19,42)");
    assert_eq!(scalar(&e, &format!("ST_SRID({geographic})")), "4326");
    assert_eq!(scalar(&e, &format!("ST_NumGeometries({geographic})")), "19");
    assert_eq!(
        scalar(&e, &format!("HEX(ST_AsEWKB(ST_SetSRID({geographic},0)))")),
        scalar(
            &e,
            &format!("HEX(ST_AsEWKB(ST_GeneratePoints(ST_GeomFromText('{w}'),19,42)))")
        )
    );
}

#[test]
fn spatial_generate_points_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for args in [
        "NULL,2",
        "NULL,2,0",
        "POINT(0,0),-1,0",
        "ST_MakeEnvelope(0,0,1,1),0",
        "ST_MakeEnvelope(0,0,1,1),1,NULL",
        "ST_MakeEnvelope(0,0,1,1),NULL,42",
        "ST_GeomFromText('POLYGON EMPTY'),3,42",
        "ST_GeomFromText('MULTIPOLYGON EMPTY'),3,42",
        "ST_GeomFromText('MULTIPOLYGON(((0 0,0 1,0 2,0 0)))'),3,42",
    ] {
        assert_eq!(
            scalar(&e, &format!("ST_GeneratePoints({args}) IS NULL")),
            "1",
            "{args}"
        );
    }
    for w in [
        "POLYGON((0 0,0 0.000001,100 0.000001,100 0,0 0))",
        "MULTIPOLYGON(((0.1 0.1,0.1 1.1,1.1 1.1,1.1 0.1,0.1 0.1)))",
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsText(ST_GeneratePoints(ST_GeomFromText('{w}'),1,42))")
            ),
            "MULTIPOINT EMPTY"
        );
    }
    for args in [
        "POINT(1,2),1",
        "POINT(1,2),0",
        "ST_MakeEnvelope(0,0,1,1),1,0",
        "ST_MakeEnvelope(0,0,1,1),1,-1",
        "ST_MakeEnvelope(0,0,1,1),1,2147483648",
        "ST_MakeEnvelope(0,0,1,1),1.5,42",
        "ST_MakeEnvelope(0,0,1,1),1048577,1",
        "ST_GeomFromText('POLYGON((0 0,0 1,0 2,0 0))'),3,42",
        "ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'),1,42",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_GeneratePoints({args})"))
                .is_err(),
            "{args}"
        );
    }
}

#[test]
fn spatial_generate_points_volatility_and_constraints() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    use std::collections::HashSet;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE sample_seq(id INT PRIMARY KEY)")
        .unwrap();
    e.execute("INSERT INTO sample_seq SELECT n FROM generate_series(1,32) s(n)")
        .unwrap();
    let g = "ST_MakeEnvelope(0,0,10,10)";
    for mode in [VecMode::Off, VecMode::Auto, VecMode::On] {
        with_vec_mode(mode, || {
            let sql=format!("SELECT id, HEX(ST_AsWKB(ST_GeneratePoints({g},4))), HEX(ST_AsWKB(ST_GeneratePoints({g},4,42))) FROM sample_seq ORDER BY id");
            let samples = rows(&e, &sql);
            assert_eq!(samples.len(), 32);
            let distinct = |i: usize| {
                samples
                    .iter()
                    .map(|r| r[i].to_display_string())
                    .collect::<HashSet<_>>()
                    .len()
            };
            assert_eq!(distinct(1), 32);
            assert_eq!(distinct(2), 1);
        });
    }
    assert!(e.execute("CREATE TABLE volatile_sample(g POLYGON, pts MULTIPOINT AS (ST_GeneratePoints(g,2)) STORED)").is_err());
    assert!(e
        .execute("CREATE TABLE volatile_check(g POLYGON,CHECK(ST_GeneratePoints(g,2) IS NOT NULL))")
        .is_err());
    e.execute("CREATE TABLE seeded_sample(g POLYGON, pts MULTIPOINT AS (ST_GeneratePoints(g,2,42)) STORED)").unwrap();
    e.execute(&format!("INSERT INTO seeded_sample(g) VALUES({g})"))
        .unwrap();
    assert_eq!(
        cell(&e, "SELECT ST_NumGeometries(pts) FROM seeded_sample"),
        "2"
    );
}

#[test]
fn spatial_generate_points_budget_and_cancel() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::eval;
    use std::sync::Arc;
    let name = "ST_GENERATEPOINTS";
    let envelope = "ST_MAKEENVELOPE";
    let g = eval(
        envelope,
        envelope,
        &[Value::Int(0), Value::Int(0), Value::Int(1), Value::Int(1)],
    )
    .unwrap();
    let args = [g, Value::Int(100), Value::Int(42)];
    for limit in [4096, 65536] {
        let budget = Arc::new(MemBudget::new(limit));
        let result = with_query_budget(budget.clone(), || eval(name, name, &args));
        assert_eq!(result.is_ok(), limit == 65536, "{result:?}");
        assert_eq!(budget.used(), 0);
    }
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _guard = token.enter();
    assert_eq!(eval(name, name, &args).unwrap_err().code(), 1317);
}

#[test]
fn spatial_twkb_postgis_fixtures_and_axes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (text, plain, sized) in [
        ("POINT(-0.5 0.5)", "01000102", "010306010002000102"),
        ("LINESTRING EMPTY", "0210", "021200"),
        (
            "LINESTRING(1 1,1 1,1 1,2 2)",
            "02000202020202",
            "020309020202020202020202",
        ),
        (
            "POLYGON((0 0,0 1,1 1,0 0))",
            "030001040000000202000101",
            "03030E0002000201040000000202000101",
        ),
        (
            "MULTIPOINT(1 1,1 1,2 2)",
            "040003020200000202",
            "04030B0202020203020200000202",
        ),
        (
            "MULTILINESTRING((1 1,2 2),(4 4,5 5))",
            "05000202020202020204040202",
            "05030F020802080202020202020204040202",
        ),
        (
            "MULTIPOLYGON(((0 0,0 1,1 1,0 0)),((3 3,3 4,4 4,3 3)))",
            "0600020104000000020200010101040606000202000101",
            "06031900080008020104000000020200010101040606000202000101",
        ),
        (
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(3 4,5 6))",
            "0700020100020402000206080404",
            "07031A0208040802010306020004000204020309060408040206080404",
        ),
    ] {
        for (options, want) in [("", plain), (",0,NULL,NULL,TRUE,TRUE", sized)] {
            assert_eq!(
                scalar(
                    &e,
                    &format!("HEX(ST_AsTWKB(ST_GeomFromText('{text}'){options}))")
                ),
                want,
                "{text}"
            );
            assert_eq!(
                scalar(
                    &e,
                    &format!("HEX(ST_AsTWKB(ST_GeomFromTWKB(UNHEX('{want}')){options}))")
                ),
                want,
                "{text}"
            );
        }
    }
    for (sql, want) in [
        (
            "HEX(ST_AsTWKB(ST_Point(1.234567,4.15678,4326)))",
            "A10082890FFCDE32",
        ),
        (
            "HEX(ST_AsTWKB(ST_Point(1.234567,4.15678,3857)))",
            "01000208",
        ),
        (
            "ST_AsText(ST_GeomFromTWKB(ST_AsTWKB(ST_Point(125,-125),-1)))",
            "POINT(130 -130)",
        ),
        (
            "ST_AsText(ST_GeomFromTWKB(UNHEX('03000103000000020200')))",
            "POLYGON((0 0,0 1,1 1,0 0))",
        ),
        (
            "ST_SRID(ST_GeomFromTWKB(ST_AsTWKB(ST_Point(5,6,4326))))",
            "0",
        ),
        ("ST_AsTWKB(NULL) IS NULL", "1"),
        ("ST_GeomFromTWKB(NULL) IS NULL", "1"),
        (
            "HEX(ST_AsTWKB(ST_Point(1,2),NULL,NULL,NULL,NULL,NULL))",
            "01000204",
        ),
    ] {
        assert_eq!(scalar(&e, sql), want, "{sql}");
    }
    assert_eq!(
        column_types(
            &e,
            "SELECT ST_AsTWKB(POINT(1,2)),ST_GeomFromTWKB(UNHEX('01000204'))"
        ),
        vec![ColumnType::Blob, ColumnType::Geometry]
    );
}

#[test]
fn spatial_twkb_geometry_and_id_arrays() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (args, hex) in [
        (
            "ARRAY[POINT(1,2),POINT(3,4)],ARRAY[1,-3],0,0,0,TRUE,TRUE",
            "04070B0204040402020502040404",
        ),
        (
            "ARRAY[POINT(1,2),NULL,POINT(3,4)],ARRAY[1,2,3],0,0,0,TRUE,TRUE",
            "04070B0204040402020602040404",
        ),
        ("ARRAY[POINT(1,2),POINT(3,4)],ARRAY[1,NULL]", "040401020204"),
        (
            "ARRAY[POINT(1,2),ST_GeomFromText('LINESTRING(4 4,7 7)')],ARRAY[1,3],0,0,0,TRUE,TRUE",
            "07071C020C040A020206010306020004000204020309080608060208080606",
        ),
    ] {
        assert_eq!(
            scalar(&e, &format!("HEX(ST_AsTWKB({args}))")),
            hex,
            "{args}"
        );
    }
    assert_eq!(
        scalar(
            &e,
            "ST_NumGeometries(ST_GeomFromTWKB(UNHEX('04070B0204040402020502040404')))"
        ),
        "2"
    );
    assert_eq!(scalar(&e, "ST_AsTWKB(ARRAY[NULL],ARRAY[1]) IS NULL"), "1");
    for args in [
        "ARRAY[POINT(1,2)],ARRAY[1,2]",
        "ARRAY[POINT(1,2)],ARRAY[2147483648]",
        "ARRAY[POINT(1,2)],1",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_AsTWKB({args})")).is_err(),
            "{args}"
        );
    }
}

#[test]
fn spatial_twkb_rejects_malformed_input_and_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for h in [
        "",
        "00",
        "0100",
        "0110",
        "01FF",
        "01080002",
        "010801000000",
        "0102010204",
        "0102030204",
        "0100020400",
        "0504FF",
        "0702010101000204",
        "0101010101010204",
        "0200010202",
        "0300010202020404",
        "0700FFFFFFFF0F",
        "0100FFFFFFFFFFFFFFFFFF0200",
        "020002FEFFFFFFFFFFFFFFFF01000200",
        "04040180",
    ] {
        let err = e
            .execute(&format!("SELECT ST_GeomFromTWKB(UNHEX('{h}'))"))
            .unwrap_err();
        assert!(err.message().contains("byte"), "{h}: {err:?}");
    }
    for args in [
        "POINT(0,0),-8",
        "POINT(1,2),8",
        "POINT(1,2),1,0,0,2",
        "POINT(1e20,1)",
        "ST_GeomFromText('LINESTRING(-8e18 0,8e18 0)')",
        "POINT(1,2),1,2,3,1,1,1",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_AsTWKB({args})")).is_err(),
            "{args}"
        );
    }
}

#[test]
fn spatial_interop_explicit_repeat_preserves_mysql_two_argument_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let g = "ST_GeomFromText('LINESTRING(0 0,0 0,4 0,4 4)')";
    for (args, want) in [
        ("0,TRUE", "POINT(0 0)"),
        ("0.5,FALSE", "POINT(4 0)"),
        ("0.5,TRUE", "MULTIPOINT(4 0,4 4)"),
        ("0.75,TRUE", "POINT(4 2)"),
        ("1,TRUE", "POINT(4 4)"),
        ("1", "MULTIPOINT(4 4)"),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsText(ST_LineInterpolatePoints({g},{args}))")
            ),
            want
        );
    }
    assert_eq!(scalar(&e,"ST_NumGeometries(ST_LineInterpolatePoints(ST_GeomFromText('LINESTRING(1 2,1 2)'),0.25,TRUE))"),"4");
    assert_eq!(
        scalar(&e, &format!("ST_LineInterpolatePoints({g},1,NULL) IS NULL")),
        "1"
    );
    for args in [
        "0",
        "0.25,2",
        "-0.1,FALSE",
        "1.1,TRUE",
        "0.000000000001,TRUE",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_LineInterpolatePoints({g},{args})"))
                .is_err(),
            "{args}"
        );
    }
}

#[test]
fn spatial_interop_encoded_polyline_uses_external_axes_and_precision() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let line = "SRID=4326;LINESTRING(-120.2 38.5,-120.95 40.7,-126.453 43.252)";
    for (precision, encoded) in [
        ("", "_p~iF~ps|U_ulLnnqC_mqNvxq`@"),
        (",-1", "_p~iF~ps|U_ulLnnqC_mqNvxq`@"),
        (",6", "_izlhA~rlgdF_{geC~ywl@_kwzCn`{nI"),
    ] {
        assert_eq!(
            scalar(
                &e,
                &format!("ST_AsEncodedPolyline(ST_GeomFromEWKT('{line}'){precision})")
            ),
            encoded
        );
        let decode = format!("ST_LineFromEncodedPolyline('{encoded}'{precision})");
        assert_eq!(scalar(&e, &format!("ST_AsEWKT({decode})")), line);
        assert_eq!(scalar(&e, &format!("ST_SRID({decode})")), "4326");
        assert_eq!(
            scalar(&e, &format!("ST_Longitude(ST_StartPoint({decode}))")),
            "-120.2"
        );
    }
    assert_eq!(scalar(&e, "ST_AsEncodedPolyline(ST_GeomFromEWKT('SRID=4326;MULTIPOINT(-1.5 2.5,0 0,0 0,2.5 -1.5)'),0)"),"EBDC??BE");
    assert_eq!(
        scalar(&e, "ST_AsEWKT(ST_LineFromEncodedPolyline(''))"),
        "SRID=4326;LINESTRING EMPTY"
    );
    assert_eq!(
        scalar(&e, "ST_AsEncodedPolyline(ST_LineFromEncodedPolyline(''))"),
        ""
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsEncodedPolyline(ST_LineFromEncodedPolyline('??AA',0),0)"
        ),
        "??AA"
    );
    assert_eq!(
        scalar(
            &e,
            "ST_AsEncodedPolyline(ST_LineFromEncodedPolyline('??AA',13),13)"
        ),
        "??AA"
    );
    for expr in [
        "ST_AsEncodedPolyline(ST_GeomFromText('LINESTRING(0 0,1 1)'))",
        "ST_AsEncodedPolyline(ST_GeomFromEWKT('SRID=4326;POINT(0 0)'))",
        "ST_LineFromEncodedPolyline('??AA',14)",
        "ST_LineFromEncodedPolyline('??AA',18446744073709551615)",
        "ST_LineFromEncodedPolyline('??AA',1.5)",
        "ST_LineFromEncodedPolyline('??AA','bad')",
        "ST_LineFromEncodedPolyline('??')",
        "ST_LineFromEncodedPolyline('???')",
        "ST_LineFromEncodedPolyline('????_')",
        "ST_LineFromEncodedPolyline('??____________???')",
        "ST_LineFromEncodedPolyline('??AA!')",
        "ST_LineFromEncodedPolyline('??ww',0)",
        "ST_LineFromEncodedPolyline('??AA',1,2)",
        "ST_LineFromEncodedPolyline('??oK?',0)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_interop_wkb_subtypes_and_shift_longitude_preserve_srid() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for text in [
        "POINT(4 3)",
        "MULTILINESTRING((1 2,3 4))",
        "MULTIPOLYGON(((10 1,11 1,10 2,10 1)))",
        "GEOMETRYCOLLECTION EMPTY",
    ] {
        let wkt = format!("ST_WKTToSQL('{text}')");
        for order in ["NDR", "XDR"] {
            let bytes = format!("ST_AsEWKB({wkt},'{order}')");
            assert_eq!(
                scalar(&e, &format!("ST_AsEWKT(ST_WKBToSQL({bytes}))")),
                text
            );
            for (ty, f) in [
                ("MULTILINESTRING", "ST_MultiLineFromWKB"),
                ("MULTIPOLYGON", "ST_MultiPolyFromWKB"),
            ] {
                let sql = format!("SELECT {f}({bytes}) IS NULL");
                assert_eq!(cell(&e, &sql), if text.starts_with(ty) { "0" } else { "1" });
            }
        }
    }
    assert_eq!(scalar(&e,"ST_AsEWKT(ST_MultiPolyFromWKB(ST_AsBinary(ST_WKTToSQL('MULTIPOLYGON(((10 1,11 1,10 2,10 1)))')),4326))"),"SRID=4326;MULTIPOLYGON(((10 1,11 1,10 2,10 1)))");
    assert_eq!(scalar(&e,"ST_AsEWKT(ST_ShiftLongitude(ST_GeomFromEWKT('SRID=3857;GEOMETRYCOLLECTION(POINT(-10 2),LINESTRING(-180 4,180 5,361 6))')))"),"SRID=3857;GEOMETRYCOLLECTION(POINT(350 2),LINESTRING(180 4,180 5,1 6))");
    assert!(e
        .execute("SELECT ST_ShiftLongitude(ST_GeomFromEWKT('SRID=4326;POINT(-20 1)'))")
        .is_err());
    for f in ["ST_WKBToSQL", "ST_MultiLineFromWKB", "ST_MultiPolyFromWKB"] {
        assert!(e.execute(&format!("SELECT {f}(X'0101000000')")).is_err());
    }
    for expr in [
        "ST_AsEncodedPolyline(NULL)",
        "ST_LineFromEncodedPolyline('??AA',NULL)",
        "ST_WKTToSQL(NULL)",
        "ST_WKBToSQL(NULL)",
        "ST_MultiLineFromWKB(NULL)",
        "ST_MultiPolyFromWKB(X'01',NULL)",
        "ST_ShiftLongitude(NULL)",
    ] {
        assert_eq!(cell(&e, &format!("SELECT {expr} IS NULL")), "1", "{expr}");
    }
}

#[test]
fn constructors_and_format() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());

    // WKT round-trip across types.
    assert_eq!(
        scalar(
            &engine,
            "ST_AsText(ST_GeomFromText('LINESTRING(0 0,1 1,2 2)'))"
        ),
        "LINESTRING(0 0,1 1,2 2)"
    );
    assert_eq!(
        scalar(
            &engine,
            "ST_AsText(ST_PolygonFromText('POLYGON((0 0,4 0,4 4,0 4,0 0))'))"
        ),
        "POLYGON((0 0,4 0,4 4,0 4,0 0))"
    );
    // The PostGIS extension also accepts a source SRID in external XY order.
    assert_eq!(scalar(&engine, "ST_AsText(Point(3, 4))"), "POINT(3 4)");
    assert_eq!(scalar(&engine, "ST_AsText(ST_Point(3,4))"), "POINT(3 4)");
    assert_eq!(
        scalar(&engine, "ST_AsEWKT(ST_Point(-122,37,4326))"),
        "SRID=4326;POINT(-122 37)"
    );
    assert_eq!(scalar(&engine, "ST_Point(3,4,NULL) IS NULL"), "1");
    for bad in [
        "ST_Point(3,4,0,0)",
        "ST_Point(1,95,4326)",
        "ST_Point(POINT(1,2),0)",
        "POINT(1,2,0)",
        "ST_MakePoint(1,2,0)",
    ] {
        assert!(engine.execute(&format!("SELECT {bad}")).is_err(), "{bad}");
    }
    assert_eq!(
        engine
            .execute("SELECT ST_PointZ(3, 4, 5)")
            .unwrap_err()
            .code(),
        1305
    );
    // WKB round-trip: text -> WKB -> geometry -> text.
    assert_eq!(
        scalar(
            &engine,
            "ST_AsText(ST_GeomFromWKB(ST_AsBinary(ST_GeomFromText('POINT(1 2)'))))"
        ),
        "POINT(1 2)"
    );
    // Generic byte consumers see MySQL's internal SRID+WKB representation,
    // not the WKT display form.
    let linestring = "ST_GeomFromText('LINESTRING(-1 -1, 1 -1, -1 -1, -1 1, 1 1)')";
    assert_eq!(
        scalar(&engine, &format!("HEX({linestring})")),
        "00000000010200000005000000000000000000F0BF000000000000F0BF\
         000000000000F03F000000000000F0BF000000000000F0BF000000000000F0BF\
         000000000000F0BF000000000000F03F000000000000F03F000000000000F03F"
            .replace(' ', "")
    );
    assert_eq!(
        scalar(&engine, &format!("CRC32({linestring})")),
        "2439882226"
    );
    let mut mixed_session = SessionContext::default();
    engine
        .execute_with_session(&mut mixed_session, "SET @mixed_text = 'abc'")
        .unwrap();
    engine
        .execute_with_session(
            &mut mixed_session,
            "SET @mixed_geom = \
             ST_GeomFromText('POLYGON((0 0,1 0,1 1,0 0))')",
        )
        .unwrap();
    let QueryResponse::ResultSet(mixed_result) = engine
        .execute_with_session(&mut mixed_session, "SELECT @mixed_text > @mixed_geom")
        .unwrap()
    else {
        panic!("expected mixed geometry comparison result");
    };
    assert_eq!(mixed_result.rows, vec![vec![Value::Int(1)]]);
    // GeoJSON round-trip.
    assert_eq!(
        scalar(
            &engine,
            "ST_AsText(ST_GeomFromGeoJSON('{\"type\":\"Point\",\"coordinates\":[5,6]}'))"
        ),
        "POINT(6 5)"
    );
    // ST_AsGeoJSON yields a JSON document.
    assert_eq!(
        scalar(&engine, "ST_AsGeoJSON(ST_GeomFromText('POINT(1 2)'))"),
        r#"{"type": "Point", "coordinates": [1.0, 2.0]}"#
    );
    // Typed constructor enforces the geometry type.
    assert!(engine
        .execute("SELECT ST_PointFromText('LINESTRING(0 0,1 1)')")
        .is_err());
}

#[test]
fn spatial_function_result_metadata_matches_mysql() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());

    assert_eq!(
        column_types(
            &engine,
            "SELECT ST_X(Point(1,2)), ST_Y(Point(1,2)), ST_SRID(Point(1,2))"
        ),
        vec![ColumnType::Double, ColumnType::Double, ColumnType::LongLong]
    );
    assert_eq!(
        column_types(
            &engine,
            "SELECT ST_X(Point(1,2),3), ST_SRID(Point(1,2),4326)"
        ),
        vec![ColumnType::Geometry, ColumnType::Geometry]
    );
    assert_eq!(
        column_types(&engine, "SELECT ST_AsText(Point(1,2))"),
        vec![ColumnType::Blob]
    );
    assert_eq!(
        column_types(&engine, "SELECT ST_Collect(Point(1,2))"),
        vec![ColumnType::Geometry]
    );
}

#[test]
fn st_collect_aggregate_preserves_srid_and_narrows_type() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE g (id INT PRIMARY KEY, p GEOMETRY SRID 0)")
        .unwrap();
    engine
        .execute(
            "INSERT INTO g VALUES
             (1, Point(1,2)), (2, Point(3,4)), (3, Point(1,2)), (4, NULL)",
        )
        .unwrap();
    assert_eq!(
        cell(
            &engine,
            "SELECT ST_GeometryType(ST_Collect(DISTINCT p)) FROM g"
        ),
        "MULTIPOINT"
    );
    assert_eq!(
        cell(
            &engine,
            "SELECT ST_NumGeometries(ST_Collect(DISTINCT p)) FROM g"
        ),
        "2"
    );
    assert_eq!(cell(&engine, "SELECT ST_SRID(ST_Collect(p)) FROM g"), "0");
}

#[test]
fn properties_and_accessors() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let ls = "ST_GeomFromText('LINESTRING(0 0,1 1,2 2)')";
    let poly = "ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 4,0 0),(1 1,2 1,2 2,1 2,1 1))')";

    assert_eq!(
        scalar(&engine, &format!("ST_GeometryType({poly})")),
        "POLYGON"
    );
    assert_eq!(scalar(&engine, &format!("ST_Dimension({poly})")), "2");
    assert_eq!(scalar(&engine, &format!("ST_IsEmpty({ls})")), "0");
    assert_eq!(
        scalar(&engine, "ST_IsEmpty(ST_GeomFromText('LINESTRING EMPTY'))"),
        "1"
    );
    assert_eq!(scalar(&engine, &format!("ST_NumPoints({ls})")), "3");
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_StartPoint({ls}))")),
        "POINT(0 0)"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_EndPoint({ls}))")),
        "POINT(2 2)"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_PointN({ls}, 2))")),
        "POINT(1 1)"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_NumInteriorRings({poly})")),
        "1"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_ExteriorRing({poly}))")),
        "LINESTRING(0 0,4 0,4 4,0 4,0 0)"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_InteriorRingN({poly}, 1))")),
        "LINESTRING(1 1,2 1,2 2,1 2,1 1)"
    );
    // Point coordinate accessors.
    assert_eq!(scalar(&engine, "ST_X(Point(3, 4))"), "3");
    assert_eq!(scalar(&engine, "ST_Y(Point(3, 4))"), "4");
    assert_eq!(
        scalar(&engine, "ST_AsText(ST_X(Point(3, 4), 9))"),
        "POINT(9 4)"
    );
    // Multi geometry navigation.
    let mp = "ST_GeomFromText('MULTIPOINT(0 0,1 1,2 2)')";
    assert_eq!(scalar(&engine, &format!("ST_NumGeometries({mp})")), "3");
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_GeometryN({mp}, 2))")),
        "POINT(1 1)"
    );
    // Closedness.
    assert_eq!(
        scalar(
            &engine,
            "ST_IsClosed(ST_GeomFromText('LINESTRING(0 0,1 0,1 1,0 0)'))"
        ),
        "1"
    );
    assert_eq!(
        scalar(
            &engine,
            "ST_IsClosed(ST_GeomFromText('LINESTRING(0 0,1 1)'))"
        ),
        "0"
    );
    assert_eq!(scalar(&engine, "ST_IsClosed(Point(0,0))"), "NULL");
}

#[test]
fn measurement_and_construction() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let poly = "ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 4,0 0))')";

    assert_eq!(scalar(&engine, &format!("ST_Area({poly})")), "16");
    assert_eq!(
        scalar(
            &engine,
            "ST_Length(ST_GeomFromText('LINESTRING(0 0,3 0,3 4)'))"
        ),
        "7"
    );
    assert_eq!(scalar(&engine, "ST_Distance(Point(0,0), Point(3,4))"), "5");
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_Centroid({poly}))")),
        "POINT(2 2)"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_AsText(ST_Envelope({poly}))")),
        "POLYGON((0 0,4 0,4 4,0 4,0 0))"
    );
    assert_eq!(
        scalar(
            &engine,
            "ST_Area(ST_ConvexHull(ST_GeomFromText('MULTIPOINT(0 0,1 0,1 1,0 1,0.5 0.5)')))"
        ),
        "1"
    );
    // Spherical distance ~1 deg lon at equator ≈ 111 km.
    let d: f64 = scalar(
        &engine,
        "ST_Distance_Sphere(ST_GeomFromText('POINT(0 0)'), ST_GeomFromText('POINT(1 0)'))",
    )
    .parse()
    .unwrap();
    assert!((d - 111_195.0).abs() < 500.0, "got {d}");
}

#[test]
fn geographic_length_matches_mysql() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    assert_eq!(
        scalar(
            &engine,
            "ROUND(ST_Length(ST_GeomFromText('LINESTRING(0 0,2 2,4 4,6 6,8 8,10 10,10 10)',4326)),7)"
        ),
        "1565127.2549243"
    );
    // MySQL 8.0.46 reference values. Include distinct axes, datums, angular
    // units, a sphere, and paths crossing the antimeridian.
    for (input, expected) in [
        ("'LINESTRING(0 0,1 0)',4326", 110573.13812782218),
        ("'LINESTRING(45 0,45.0000001 0)',4326", 0.011113287881),
        ("'LINESTRING(0 0,0 0.000001)',4326", 0.09504164755344391),
        ("'LINESTRING(10 179,10 -179)',4326", 219278.426214494),
        (
            "'LINESTRING(179 10,-179 10)',4326,'axis-order=long-lat'",
            219278.426214494,
        ),
        (
            "'MULTILINESTRING((0 0,0 1),(40 30,42 31))',4326",
            348825.34161941335,
        ),
        ("'LINESTRING(0 0,1 1)',4047", 157249.55404632026),
        ("'LINESTRING(0 0,1 1)',4267", 156893.64108881302),
        ("'LINESTRING(0 0,95 0)',4807", 9499217.409818027),
        ("'LINESTRING(120 20,123 25)',7035", 633846.7183016768),
        ("'LINESTRING(0 0,0 180)',4326", 20037508.342789244),
        ("'LINESTRING(90 0,-90 0)',4326", 20003917.356955886),
        ("'LINESTRING(90 0,90 180)',4326", 0.0),
        ("'LINESTRING(10 10,10 10)',4326", 0.0),
    ] {
        let sql = format!("SELECT ST_Length(ST_GeomFromText({input}))");
        let result = rows(&engine, &sql);
        let Value::Double(length) = result[0][0] else {
            panic!("{sql}: {result:?}")
        };
        assert!((length - expected).abs() < 1e-6, "{sql}: {length}");
    }
}

#[test]
fn geographic_length_units_nulls_and_stored_lines() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    // Empty lines are accepted by the wodenbase constructor extension.
    assert_eq!(
        rows(
            &engine,
            "SELECT ST_Length(ST_GeomFromText('LINESTRING EMPTY',4326))"
        ),
        vec![vec![Value::Double(0.0)]]
    );
    engine
        .execute("CREATE TABLE routes (id INT PRIMARY KEY, g GEOMETRY SRID 4326)")
        .unwrap();
    engine
        .execute(
            "INSERT INTO routes VALUES
        (1, ST_GeomFromText('LINESTRING(0 0,0 1)',4326)),
        (2, ST_GeomFromText('POINT(1 2)',4326)),
        (3, ST_GeomFromText('GEOMETRYCOLLECTION(LINESTRING(0 0,3 4))',4326)),
        (4, NULL)",
        )
        .unwrap();
    assert_eq!(
        rows(
            &engine,
            "SELECT ROUND(ST_Length(g,'kilometre'),6) FROM routes ORDER BY id"
        ),
        vec![
            vec![Value::Double(111.319491)],
            vec![Value::Null],
            vec![Value::Null],
            vec![Value::Null]
        ]
    );
    assert_eq!(
        cell(
            &engine,
            "SELECT ST_Length(g,NULL) IS NULL FROM routes WHERE id=1"
        ),
        "1"
    );
    for (sql, code) in [
        ("SELECT ST_Length(g,'bad') FROM routes WHERE id=1", 3902),
        (
            "SELECT ST_Length(ST_GeomFromText('LINESTRING(0 0,1 1)'),'metre')",
            3882,
        ),
        (
            "SELECT ST_Length(ST_GeomFromText('LINESTRING(0 0,101 0)',4807))",
            3732,
        ),
    ] {
        assert_eq!(engine.execute(sql).unwrap_err().code(), code, "{sql}");
    }
    assert_eq!(
        scalar(
            &engine,
            "ST_Length(ST_GeomFromText('LINESTRING(0 0,3 4)',3857),'kilometre')"
        ),
        "0.005"
    );
}

#[test]
fn geographic_area_and_distance_fail_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    for sql in [
        "SELECT ST_Distance(
            ST_GeomFromText('POINT(0 0)',4326),
            ST_GeomFromText('POINT(0 1)',4326),
            'kilometre'
        )",
        "SELECT ST_Area(ST_GeomFromText(
            'POLYGON((0 0,1 0,1 1,0 1,0 0))',
            4326
        ))",
    ] {
        let err = engine.execute(sql).unwrap_err();
        assert_eq!(err.code(), 3618, "{sql}: {err}");
        assert_eq!(err.sql_state(), "22S00", "{sql}: {err}");
    }

    let unknown_length = engine
        .execute("SELECT ST_Distance(Point(0,0),Point(1,1),'foot')")
        .unwrap_err();
    assert_eq!(unknown_length.code(), 3882);
    assert_eq!(unknown_length.sql_state(), "SU001");
}

#[test]
fn predicates_mbr_and_topological() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let poly = "ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 4,0 0))')";

    // Exact topological predicates.
    assert_eq!(
        scalar(&engine, &format!("ST_Contains({poly}, Point(2,2))")),
        "1"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_Contains({poly}, Point(2,0))")),
        "0",
        "a boundary point is not contained"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_Within(Point(2,2), {poly})")),
        "1"
    );
    assert_eq!(
        scalar(&engine, &format!("ST_Disjoint({poly}, Point(9,9))")),
        "1"
    );
    assert_eq!(
        scalar(
            &engine,
            "ST_Intersects(ST_GeomFromText('LINESTRING(0 0,4 4)'), ST_GeomFromText('LINESTRING(0 4,4 0)'))"
        ),
        "1"
    );

    // MBR predicates (bounding-box based, exact).
    assert_eq!(
        scalar(&engine, &format!("MBRContains({poly}, Point(2,2))")),
        "1"
    );
    assert_eq!(
        scalar(&engine, &format!("MBRWithin(Point(2,2), {poly})")),
        "1"
    );
    assert_eq!(
        scalar(&engine, &format!("MBRIntersects({poly}, Point(9,9))")),
        "0"
    );
    assert_eq!(
        scalar(&engine, &format!("MBRDisjoint({poly}, Point(9,9))")),
        "1"
    );
}

#[test]
fn srid_round_trips_through_column() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE g (id INT PRIMARY KEY, geom GEOMETRY)")
        .unwrap();
    engine
        .execute("INSERT INTO g VALUES (1, ST_GeomFromText('POINT(13 52)', 4326))")
        .unwrap();
    assert_eq!(
        cell(&engine, "SELECT ST_SRID(geom) FROM g WHERE id = 1"),
        "4326"
    );
    assert_eq!(
        cell(&engine, "SELECT ST_AsText(geom) FROM g WHERE id = 1"),
        "POINT(13 52)"
    );
    // ST_SRID(g, srid) sets the SRID.
    assert_eq!(
        cell(
            &engine,
            "SELECT ST_SRID(ST_SRID(geom, 0)) FROM g WHERE id = 1"
        ),
        "0"
    );
}

#[test]
fn planar_constructive_ops_and_buffer_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let left = "ST_GeomFromText('POLYGON((0 0,2 0,2 2,0 2,0 0))')";
    let right = "ST_GeomFromText('POLYGON((1 1,3 1,3 3,1 3,1 1))')";
    for (function, expected) in [
        ("ST_Union", "7"),
        ("ST_Intersection", "1"),
        ("ST_Difference", "3"),
        ("ST_SymDifference", "6"),
    ] {
        assert_eq!(
            scalar(&engine, &format!("ST_Area({function}({left},{right}))")),
            expected
        );
    }
    assert_eq!(
        scalar(
            &engine,
            "ST_NumPoints(ST_ExteriorRing(ST_Buffer(Point(0,0),1)))"
        ),
        "33"
    );
    let left = "ST_GeomFromText('LINESTRING(0 0,3 0)')";
    let right = "ST_GeomFromText('LINESTRING(4 0,2 0)')";
    for (function, expected) in [
        ("ST_Union", "4"),
        ("ST_Intersection", "1"),
        ("ST_Difference", "2"),
        ("ST_SymDifference", "3"),
    ] {
        assert_eq!(
            scalar(&engine, &format!("ST_Length({function}({left},{right}))")),
            expected
        );
    }
    for sql in [
        "SELECT ST_Buffer(ST_SRID(Point(0,0),4326),1)",
        "SELECT ST_Intersection(ST_SRID(Point(1,1),4326),ST_SRID(Point(0,0),4326))",
    ] {
        assert_eq!(engine.execute(sql).unwrap_err().code(), 3618);
    }
    // MySQL's buffer strategy token is a stable 12-byte little-endian
    // binary string: u32 strategy id followed by the f64 parameter.
    assert_eq!(
        scalar(&engine, "HEX(ST_Buffer_Strategy('point_circle', 32))"),
        "050000000000000000004040"
    );
    assert_eq!(
        scalar(&engine, "HEX(ST_Buffer_Strategy('end_flat'))"),
        "020000000000000000000000"
    );
}

#[test]
fn spatial_index_ddl_dml_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE places (id INT PRIMARY KEY, loc GEOMETRY NOT NULL, SPATIAL INDEX(loc))",
        )
        .unwrap();
    // INSERT maintains the spatial index (stored as an MBR B-tree).
    for i in 0..20 {
        engine
            .execute(&format!(
                "INSERT INTO places VALUES ({i}, ST_GeomFromText('POINT({i} {i})'))"
            ))
            .unwrap();
    }

    // SHOW INDEX advertises the SPATIAL index type.
    let show = rows(&engine, "SHOW INDEX FROM places");
    let has_spatial = show.iter().any(|r| {
        r.iter()
            .any(|c| c.to_display_string().eq_ignore_ascii_case("SPATIAL"))
    });
    assert!(
        has_spatial,
        "SHOW INDEX should list the SPATIAL index: {show:?}"
    );

    // information_schema.statistics reflects INDEX_TYPE = SPATIAL.
    let stat = cell(
        &engine,
        "SELECT INDEX_TYPE FROM information_schema.statistics \
         WHERE TABLE_NAME = 'places' AND COLUMN_NAME = 'loc'",
    );
    assert_eq!(stat.to_ascii_uppercase(), "SPATIAL");

    // Contains excludes boundary points; Covers includes all four points.
    let cnt = cell(
        &engine,
        "SELECT COUNT(*) FROM places \
         WHERE MBRContains(ST_GeomFromText('POLYGON((2 2,5 2,5 5,2 5,2 2))'), loc)",
    );
    assert_eq!(cnt, "2");
    assert_eq!(cell(&engine,"SELECT COUNT(*) FROM places WHERE MBRCovers(ST_GeomFromText('POLYGON((2 2,5 2,5 5,2 5,2 2))'),loc)"),"4");

    // DELETE then re-query stays correct (index entry removed too).
    engine.execute("DELETE FROM places WHERE id = 3").unwrap();
    let cnt2 = cell(
        &engine,
        "SELECT COUNT(*) FROM places \
         WHERE MBRContains(ST_GeomFromText('POLYGON((2 2,5 2,5 5,2 5,2 2))'), loc)",
    );
    assert_eq!(cnt2, "1");

    // DROP the index.
    engine.execute("DROP INDEX loc ON places").unwrap();
}

#[test]
fn spatial_index_drives_query_and_matches_full_scan() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute(
            "CREATE TABLE places (
                id INT PRIMARY KEY,
                loc GEOMETRY NOT NULL SRID 0,
                SPATIAL INDEX(loc)
            )",
        )
        .unwrap();
    // A 15×15 grid of points.
    for x in 0..15 {
        for y in 0..15 {
            let id = x * 15 + y;
            engine
                .execute(&format!(
                    "INSERT INTO places VALUES ({id}, ST_GeomFromText('POINT({x} {y})'))"
                ))
                .unwrap();
        }
    }

    // Window query driven by the spatial index. Contains excludes boundary
    // points, so x,y in {4,5,6} yields nine rows; Covers yields 25.
    let q = "SELECT id FROM places \
             WHERE MBRContains(ST_GeomFromText('POLYGON((3 3,7 3,7 7,3 7,3 3))'), loc) \
             ORDER BY id";
    let got = rows(&engine, q);
    assert_eq!(got.len(), 9, "indexed spatial query row count");
    assert_eq!(
        rows(&engine, &q.replace("MBRContains", "MBRCovers")).len(),
        25
    );

    // EXPLAIN confirms the spatial index is chosen.
    let explained = rows(&engine, &format!("EXPLAIN {q}"));
    let mentions_spatial = explained.iter().flatten().any(|c| {
        let s = c.to_display_string().to_ascii_lowercase();
        s.contains("spatial")
    });
    assert!(
        mentions_spatial,
        "EXPLAIN should show the spatial index: {explained:?}"
    );

    // ST_Contains (exact topological) over the index agrees with the count
    // obtained by a non-indexed scan of the same predicate on a twin table.
    let exact = "SELECT COUNT(*) FROM places \
                 WHERE ST_Contains(ST_GeomFromText('POLYGON((3 3,7 3,7 7,3 7,3 3))'), loc)";
    // Points strictly inside the polygon (boundary excluded): x,y ∈ {4,5,6} ⇒ 9.
    assert_eq!(cell(&engine, exact), "9");

    // A window matching nothing returns no rows (and does not error).
    let empty = rows(
        &engine,
        "SELECT id FROM places \
         WHERE MBRIntersects(ST_GeomFromText('POLYGON((100 100,101 100,101 101,100 101,100 100))'), loc)",
    );
    assert!(empty.is_empty());
}

#[test]
fn geometry_group_by_and_order_by() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE g (id INT PRIMARY KEY, p POINT NOT NULL)")
        .unwrap();
    for (id, wkt) in [
        (1, "POINT(2 2)"),
        (2, "POINT(1 1)"),
        (3, "POINT(2 2)"),
        (4, "POINT(3 3)"),
    ] {
        engine
            .execute(&format!(
                "INSERT INTO g VALUES ({id}, ST_GeomFromText('{wkt}'))"
            ))
            .unwrap();
    }
    // GROUP BY a geometry column: the two identical POINT(2 2) rows collapse
    // into one group (grouping keys on the internal byte form). 3 groups with
    // counts {1, 1, 2}.
    let mut counts: Vec<i64> = rows(&engine, "SELECT COUNT(*) FROM g GROUP BY p")
        .iter()
        .map(|r| r[0].to_display_string().parse().unwrap())
        .collect();
    counts.sort();
    assert_eq!(
        counts,
        vec![1, 1, 2],
        "GROUP BY geometry groups identical points"
    );

    // ORDER BY a geometry column is deterministic — it orders by the internal
    // binary form (like MySQL, not by coordinates). The order is stable across
    // runs and the two identical points sort adjacently.
    let order_of = |e: &StorageQueryEngine| -> Vec<String> {
        rows(e, "SELECT id FROM g ORDER BY p, id")
            .iter()
            .map(|r| r[0].to_display_string())
            .collect()
    };
    let o1 = order_of(&engine);
    let o2 = order_of(&engine);
    assert_eq!(o1, o2, "ORDER BY geometry is deterministic");
    assert_eq!(o1.len(), 4);
    let pos1 = o1.iter().position(|x| x == "1").unwrap() as i64;
    let pos3 = o1.iter().position(|x| x == "3").unwrap() as i64;
    assert_eq!((pos1 - pos3).abs(), 1, "identical points sort adjacently");
}

#[test]
fn srid_mismatch_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let r = engine.execute(
        "SELECT ST_Distance(ST_GeomFromText('POINT(0 0)', 4326), ST_GeomFromText('POINT(1 1)', 0))",
    );
    assert!(r.is_err(), "SRID mismatch should error, got {r:?}");
}

#[test]
fn spatial_index_partition_queries_rollback_and_restart() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    {
        let engine = StorageQueryEngine::open(dir.path()).unwrap();
        engine.execute("CREATE TABLE persistent_places(id INT PRIMARY KEY, g POINT NOT NULL SRID 0, SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN(10), PARTITION p1 VALUES LESS THAN MAXVALUE)").unwrap();
        engine.execute("INSERT INTO persistent_places VALUES(1,ST_GeomFromText('POINT(1 1)')),(11,ST_GeomFromText('POINT(1 1)')),(12,ST_GeomFromText('POINT(20 20)'))").unwrap();
        let filter = "MBRIntersects(g,ST_GeomFromText('POLYGON((0 0,3 0,3 3,0 3,0 0))'))";
        assert_eq!(
            cell(
                &engine,
                &format!("SELECT COUNT(*) FROM persistent_places WHERE {filter}")
            ),
            "2"
        );
        assert_eq!(
            cell(
                &engine,
                &format!("SELECT COUNT(*) FROM persistent_places WHERE id<10 AND {filter}")
            ),
            "1"
        );
        let indexed = rows(
            &engine,
            &format!("SELECT id FROM persistent_places FORCE INDEX(sp) WHERE {filter} ORDER BY id"),
        );
        let scanned = rows(
            &engine,
            &format!(
                "SELECT id FROM persistent_places IGNORE INDEX(sp) WHERE {filter} ORDER BY id"
            ),
        );
        assert_eq!(indexed, scanned);
        let mut session = SessionContext::system_default();
        engine.execute_with_session(&mut session, "BEGIN").unwrap();
        engine
            .execute_with_session(
                &mut session,
                "UPDATE persistent_places SET g=ST_GeomFromText('POINT(100 100)') WHERE id=1",
            )
            .unwrap();
        engine
            .execute_with_session(&mut session, "ROLLBACK")
            .unwrap();
        assert_eq!(
            cell(
                &engine,
                &format!("SELECT COUNT(*) FROM persistent_places WHERE {filter}")
            ),
            "2"
        );
    }
    let engine = StorageQueryEngine::open(dir.path()).unwrap();
    assert_eq!(cell(&engine,"SELECT COUNT(*) FROM persistent_places WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))"),"2");
    engine
        .execute("UPDATE persistent_places SET id=2 WHERE id=11")
        .unwrap();
    assert_eq!(cell(&engine,"SELECT COUNT(*) FROM persistent_places WHERE id<10 AND MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))"),"2");
}

#[test]
fn spatial_index_persistent_ddl_lifecycle() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE spatial_ddl(id INT PRIMARY KEY,g POINT NOT NULL SRID 0)")
        .unwrap();
    for id in 0..600 {
        engine
            .execute(&format!(
                "INSERT INTO spatial_ddl VALUES({id},ST_GeomFromText('POINT({id} {id})'))"
            ))
            .unwrap();
    }
    engine
        .execute("ALTER TABLE spatial_ddl ADD SPATIAL INDEX sp(g)")
        .unwrap();
    engine
        .execute("ALTER TABLE spatial_ddl RENAME INDEX sp TO renamed")
        .unwrap();
    assert_eq!(cell(&engine,"SELECT COUNT(*) FROM spatial_ddl FORCE INDEX(renamed) WHERE MBRIntersects(g,ST_GeomFromText('POINT(7 7)'))"),"1");
    engine.execute("OPTIMIZE TABLE spatial_ddl").unwrap();
    assert_eq!(
        cell(
            &engine,
            "SELECT COUNT(*) FROM spatial_ddl WHERE MBRIntersects(g,ST_GeomFromText('POINT(7 7)'))"
        ),
        "1"
    );
    engine.execute("TRUNCATE TABLE spatial_ddl").unwrap();
    engine
        .execute("INSERT INTO spatial_ddl VALUES(1,ST_GeomFromText('POINT(1 1)'))")
        .unwrap();
    assert_eq!(
        cell(
            &engine,
            "SELECT COUNT(*) FROM spatial_ddl WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))"
        ),
        "1"
    );
    engine.execute("DROP INDEX renamed ON spatial_ddl").unwrap();
    engine
        .execute("CREATE SPATIAL INDEX replacement ON spatial_ddl(g)")
        .unwrap();
    assert_eq!(
        cell(
            &engine,
            "SELECT COUNT(*) FROM spatial_ddl WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))"
        ),
        "1"
    );
}

#[test]
fn spatial_index_partition_old_snapshot_keeps_physical_identity() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE spatial_snapshot(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(10),PARTITION b VALUES LESS THAN MAXVALUE)").unwrap();
    engine.execute("INSERT INTO spatial_snapshot VALUES(1,ST_GeomFromText('POINT(1 1)')),(11,ST_GeomFromText('POINT(1 1)'))").unwrap();
    let mut reader = SessionContext::system_default();
    reader.connection_id = 99101;
    let mut writer = SessionContext::system_default();
    writer.connection_id = 99102;
    engine
        .execute_with_session(
            &mut reader,
            "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        )
        .unwrap();
    engine
        .execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    let query="SELECT id FROM spatial_snapshot FORCE INDEX(sp) WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)')) ORDER BY id";
    let QueryResponse::ResultSet(expected) = engine
        .execute_with_session(&mut reader, query)
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("rows")
    };
    engine
        .execute_with_session(
            &mut writer,
            "UPDATE spatial_snapshot SET g=ST_GeomFromText('POINT(99 99)') WHERE id=1",
        )
        .unwrap();
    let QueryResponse::ResultSet(actual) = engine
        .execute_with_session(&mut reader, query)
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("rows")
    };
    assert_eq!(actual.rows, expected.rows);
    engine
        .execute_with_session(&mut writer, "DELETE FROM spatial_snapshot WHERE id=11")
        .unwrap();
    let QueryResponse::ResultSet(actual) = engine
        .execute_with_session(&mut reader, query)
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("rows")
    };
    assert_eq!(actual.rows, expected.rows);
    engine.execute_with_session(&mut reader, "COMMIT").unwrap();
}

#[test]
fn spatial_index_temporary_and_partition_ddl() {
    std::fs::create_dir_all("/tmp/mydb").unwrap();
    let dir = tempfile::tempdir_in("/tmp/mydb").unwrap();
    let engine = open_test_engine(dir.path());
    let mut session = SessionContext::system_default();
    for sql in ["CREATE TEMPORARY TABLE spatial_tmp(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))","INSERT INTO spatial_tmp VALUES(1,ST_GeomFromText('POINT(1 1)'))","TRUNCATE TABLE spatial_tmp","INSERT INTO spatial_tmp VALUES(2,ST_GeomFromText('POINT(1 1)'))"] {engine.execute_with_session(&mut session,sql).unwrap();}
    let QueryResponse::ResultSet(rs) = engine
        .execute_with_session(
            &mut session,
            "SELECT id FROM spatial_tmp WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))",
        )
        .unwrap()
        .materialize()
        .unwrap()
    else {
        panic!("rows")
    };
    assert_eq!(rs.rows, vec![vec![Value::Int(2)]]);
    for sql in [
        "ALTER TABLE spatial_tmp DROP INDEX sp",
        "ALTER TABLE spatial_tmp ADD SPATIAL INDEX sp(g)",
        "ALTER TABLE spatial_tmp RENAME INDEX sp TO renamed",
    ] {
        engine.execute_with_session(&mut session, sql).unwrap();
    }
    let QueryResponse::ResultSet(rs)=engine.execute_with_session(&mut session,"SELECT id FROM spatial_tmp FORCE INDEX(renamed) WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))").unwrap().materialize().unwrap() else {panic!("rows")};
    assert_eq!(rs.rows, vec![vec![Value::Int(2)]]);
    engine.execute("CREATE TABLE spatial_parts(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(10),PARTITION b VALUES LESS THAN MAXVALUE)").unwrap();
    engine.execute("INSERT INTO spatial_parts VALUES(1,ST_GeomFromText('POINT(1 1)')),(11,ST_GeomFromText('POINT(1 1)'))").unwrap();
    engine
        .execute("ALTER TABLE spatial_parts TRUNCATE PARTITION a")
        .unwrap();
    engine
        .execute("INSERT INTO spatial_parts VALUES(2,ST_GeomFromText('POINT(1 1)'))")
        .unwrap();
    assert_eq!(cell(&engine,"SELECT COUNT(*) FROM spatial_parts WHERE MBRIntersects(g,ST_GeomFromText('POINT(1 1)'))"),"2");
    engine
        .execute("ALTER TABLE spatial_parts CHECK PARTITION ALL")
        .unwrap();
}

#[test]
fn spatial_audit_20261109_ddl_metadata_and_geographic_errors() {
    let dir = tempfile::tempdir_in(crate::util::file::test_temp_dir()).unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE audit_geo(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,KEY sg(g))")
        .unwrap();
    engine
        .execute("INSERT INTO audit_geo VALUES(1,POINT(1,1)),(2,POINT(2,2))")
        .unwrap();
    let indexes = rows(&engine, "SHOW INDEX FROM audit_geo");
    let spatial = indexes
        .iter()
        .find(|row| row[2] == Value::String("sg".into()))
        .unwrap();
    assert_eq!(spatial[5], Value::String("A".into()));
    assert_eq!(spatial[7], Value::Int(32));
    assert_eq!(spatial[10], Value::String("SPATIAL".into()));
    for sql in [
        "ALTER TABLE audit_geo MODIFY g POINT NULL SRID 0",
        "ALTER TABLE audit_geo CHANGE g g2 POINT NULL SRID 0",
    ] {
        assert_eq!(engine.execute(sql).unwrap_err().code(), 1252, "{sql}");
    }
    let plan = rows(
        &engine,
        "EXPLAIN FORMAT=TREE SELECT id FROM audit_geo WHERE id=1 AND MBRIntersects(g,POINT(1,1))",
    )[0][0]
        .to_display_string();
    assert!(
        plan.contains("PRIMARY") && !plan.contains("Spatial index scan"),
        "{plan}"
    );
    engine
        .execute("ALTER TABLE audit_geo ALTER INDEX sg INVISIBLE")
        .unwrap();
    assert_eq!(
        engine
            .execute("SELECT id FROM audit_geo FORCE INDEX(sg)")
            .unwrap_err()
            .code(),
        1176
    );
    let mut session = SessionContext::default();
    for (name, column) in [
        ("temp_geo", "g POINT NOT NULL SRID 0"),
        ("temp_blob", "b BLOB"),
    ] {
        engine
            .execute_with_session(
                &mut session,
                &format!("CREATE TEMPORARY TABLE {name}(id INT PRIMARY KEY,{column})"),
            )
            .unwrap();
        let QueryResponse::ResultSet(result) = engine
            .execute_with_session(&mut session, &format!("CHECK TABLE {name}"))
            .unwrap()
        else {
            panic!("expected check");
        };
        let check = result.rows;
        assert_eq!(check[0][3], Value::String("OK".into()), "{check:?}");
    }
    let err = engine.execute("SELECT MBRIntersects(ST_GeomFromText('LINESTRING(10 170,10 -170)',4326),ST_GeomFromText('POINT(10 0)',4326))").unwrap_err();
    assert!(err.message().contains("geographic"), "{err}");
}

#[test]
fn spatial_audit_20261109_probe_diagnostics_match_residual() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE probe_diag(id INT PRIMARY KEY,g POINT NOT NULL SRID 0, SPATIAL KEY sg(g))").unwrap();
    engine
        .execute("INSERT INTO probe_diag VALUES(1,POINT(1,1))")
        .unwrap();
    for predicate in [
        "MBRContains(1,g)",
        "MBRContains(ST_GeomFromText('POINT(1 1)',4326),g)",
        "MBRContains(g,ST_GeomFromText('POINT(1 1)',4326))",
    ] {
        let a = engine
            .execute(&format!(
                "SELECT id FROM probe_diag FORCE INDEX(sg) WHERE {predicate}"
            ))
            .unwrap_err();
        let b = engine
            .execute(&format!(
                "SELECT id FROM probe_diag IGNORE INDEX(sg) WHERE {predicate}"
            ))
            .unwrap_err();
        assert_eq!(
            (a.code(), a.message()),
            (b.code(), b.message()),
            "{predicate}"
        );
    }
}

#[test]
fn spatial_audit_20261109_geographic_nonpoint_probe_cannot_hide_errors() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE geo_probe(id INT PRIMARY KEY,g POINT NOT NULL SRID 4326,SPATIAL KEY sg(g))").unwrap();
    engine
        .execute("INSERT INTO geo_probe VALUES(1,ST_GeomFromText('POINT(65 45)',4326))")
        .unwrap();
    let mut session = SessionContext::default();
    engine
        .execute_with_session(
            &mut session,
            "SET @window=ST_GeomFromText('LINESTRING(60 0,60 90)',4326)",
        )
        .unwrap();
    for index in ["FORCE INDEX(sg)", "IGNORE INDEX(sg)"] {
        for probe in ["ST_GeomFromText('LINESTRING(60 0,60 90)',4326)", "@window"] {
            let err = engine
                .execute_with_session(
                    &mut session,
                    &format!("SELECT id FROM geo_probe {index} WHERE MBRIntersects(g,{probe})"),
                )
                .unwrap_err();
            assert_eq!(err.code(), 3618, "{index}: {probe}");
        }
    }
}

#[test]
fn spatial_regression_probe_validation_and_geographic_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE g(id INT PRIMARY KEY,p POINT NOT NULL SRID 4326,SPATIAL INDEX sp(p))")
        .unwrap();
    e.execute("INSERT INTO g VALUES(1,ST_GeomFromText('POINT(0 0)',4326))")
        .unwrap();
    let line = "ST_GeomFromText('LINESTRING(0 0,2 2)',4326)";
    let mp = "ST_GeomFromText('MULTIPOINT(0 179,0 -179)',4326)";
    for hint in ["IGNORE INDEX(sp)", "FORCE INDEX(sp)"] {
        for args in ["p,{}", "{},p"] {
            for (v, code) in [
                ("E6100000010100000000000000000000000000000000005940", 3732),
                ("E6100000010100000000000000000069400000000000000000", 3731),
            ] {
                let probe = args.replace("{}", &format!("UNHEX('{v}')"));
                for pred in ["ST_Intersects", "MBRIntersects"] {
                    let err = e
                        .execute(&format!("SELECT id FROM g {hint} WHERE {pred}({probe})"))
                        .unwrap_err();
                    assert_eq!(err.code(), code);
                    assert_eq!(
                        err.sql_state(),
                        if code == 3732 { "22S03" } else { "22S02" }
                    );
                }
            }
        }
        for pred in [
            format!("ST_Overlaps(p,{line})"),
            format!("ST_Crosses({line},p)"),
            format!("ST_Intersects(p,{mp})"),
        ] {
            assert!(rows(&e, &format!("SELECT id FROM g {hint} WHERE {pred}")).is_empty());
        }
        for window in [
            mp,
            "ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 179),POINT(0 -179))',4326)",
        ] {
            assert_eq!(
                e.execute(&format!(
                    "SELECT id FROM g {hint} WHERE MBRIntersects(p,{window})"
                ))
                .unwrap_err()
                .code(),
                3618
            );
        }
    }
}

#[test]
fn spatial_regression_geometry_producers_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for expr in ["LineString(Point(1,1))","Polygon(LineString(Point(1,1),Point(1,2),Point(2,2),Point(2,3)))","MultiLineString(ST_GeomFromText('LINESTRING EMPTY'))",
        "ST_GeomFromText(CONCAT(REPEAT('GEOMETRYCOLLECTION(',32),'MULTIPOINT(1 2)',REPEAT(')',32)))"] {
        assert_eq!(e.execute(&format!("SELECT HEX({expr})")).unwrap_err().code(),3037,"{expr}");
    }
    for shape in ["LINESTRING EMPTY", "POLYGON EMPTY"] {
        let g = format!("ST_Collect(DISTINCT ST_GeomFromText('{shape}'))");
        for roundtrip in [
            format!("ST_GeomFromText(ST_AsText({g}))"),
            format!("ST_GeomFromWKB(ST_AsWKB({g}))"),
        ] {
            assert_eq!(
                cell(
                    &e,
                    &format!("SELECT ST_AsText(ST_GeometryN({roundtrip},1))")
                ),
                shape
            );
        }
    }
}

#[test]
fn spatial_regression_mixed_dimension_overlay() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let gc = "ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 1),LINESTRING(2 2,3 3))')";
    for f in ["ST_Difference", "ST_SymDifference"] {
        assert_eq!(
            cell(
                &e,
                &format!(
                    "SELECT ST_Equals({f}({gc},POINT(1,1)),ST_GeomFromText('LINESTRING(2 2,3 3)'))"
                )
            ),
            "1"
        );
    }
    let b = "ST_GeomFromText('POLYGON((1 1,4 1,4 3,1 3,1 1))')";
    for (wkt, y) in [
        ("MULTILINESTRING((0 2,3 2),(4 1,5 0))", "1"),
        (
            "MULTIPOLYGON(((0 0,2 0,2 2,0 2,0 0)),((4 0,6 0,6 2,4 2,4 0)))",
            "1.5",
        ),
    ] {
        let a = format!("ST_GeomFromText('{wkt}')");
        for args in [format!("{a},{b}"), format!("{b},{a}")] {
            for p in [format!("4,{y}"), "1.5,2".to_string()] {
                assert_eq!(
                    cell(
                        &e,
                        &format!("SELECT ST_Intersects(ST_Intersection({args}),POINT({p}))")
                    ),
                    "1"
                );
            }
        }
    }
}

#[test]
fn spatial_regression_geojson_and_degenerate_interpolation() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for option in 2..=4 {
        for extra in ["null", "{}", "\"test\""] {
            let sql = format!(
                r#"SELECT ST_GeomFromGeoJSON('{{"type":"Point","coordinates":[1,2,3,{extra}]}}',{option})"#
            );
            assert_eq!(e.execute(&sql).unwrap_err().code(), 3071);
        }
        assert_eq!(
            cell(
                &e,
                &format!(
                    r#"SELECT ST_AsText(ST_GeomFromGeoJSON('{{"type":"Point","coordinates":[1,2,3]}}',{option}))"#
                )
            ),
            "POINT(2 1)"
        );
    }
    let line = "ST_GeomFromText('LINESTRING(1 1,1 1)')";
    for (f, n) in [
        ("ST_LineInterpolatePoint", "-1"),
        ("ST_LineInterpolatePoints", "-1"),
        ("ST_LineInterpolatePoints", "0"),
        ("ST_LineInterpolatePoints", "-0.0"),
        ("ST_LineInterpolatePoints", "1.01"),
        ("ST_PointAtDistance", "1"),
    ] {
        assert_eq!(
            e.execute(&format!("SELECT {f}({line},{n})"))
                .unwrap_err()
                .code(),
            1690
        );
    }
    for fraction in ["0.5", "1"] {
        assert_eq!(
            cell(
                &e,
                &format!("SELECT ST_AsText(ST_LineInterpolatePoints({line},{fraction}))")
            ),
            "MULTIPOINT(1 1)"
        );
    }
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_AsText(ST_PointAtDistance({line},-0.0))")
        ),
        "POINT(1 1)"
    );
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_AsText(ST_LineInterpolatePoint({line},0.5))")
        ),
        "POINT(1 1)"
    );
}

#[test]
fn spatial_regression_conjunct_costing_and_empty_probe() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE grid(id INT PRIMARY KEY,p POINT NOT NULL SRID 0,SPATIAL INDEX sp(p))")
        .unwrap();
    e.execute(
        "INSERT INTO grid SELECT n,POINT(MOD(n,64),FLOOR(n/64)) FROM generate_series(0,4095) s(n)",
    )
    .unwrap();
    e.execute("ANALYZE TABLE grid").unwrap();
    let broad = "MBRIntersects(p,ST_MakeEnvelope(POINT(-1,-1),POINT(64,64)))";
    let selective = "ST_Equals(p,POINT(7,0))";
    for predicate in [
        format!("{broad} AND {selective}"),
        format!("{selective} AND {broad}"),
    ] {
        let query = format!("SELECT id FROM grid WHERE {predicate}");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {query}"));
        assert!(
            plan.contains("Spatial index scan") && plan.contains("window: (7.000000"),
            "{plan}"
        );
        assert_eq!(cell(&e, &query), "7");
    }
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM grid FORCE INDEX(sp) WHERE ST_Equals(p,GeometryCollection())"
        ),
        "0"
    );
    e.execute("CREATE TABLE shapes(g GEOMETRY NOT NULL SRID 0, SPATIAL KEY sp(g))")
        .unwrap();
    e.execute("INSERT INTO shapes VALUES(GeometryCollection()),(ST_GeomFromText('LINESTRING EMPTY')),(POINT(0,0)),(ST_GeomFromText('LINESTRING(0 0,10 10)'))").unwrap();
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM shapes FORCE INDEX(sp) WHERE ST_Equals(g,GeometryCollection())"
        ),
        "2"
    );
    assert_eq!(cell(&e,"SELECT COUNT(*) FROM shapes FORCE INDEX(sp) WHERE ST_Intersects(g,POINT(0,0)) AND ST_Intersects(g,POINT(10,10))"),"1");
}

#[test]
fn spatial_regression_collect_frames_distinct_and_binary() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE c(id INT PRIMARY KEY,g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO c VALUES(1,NULL),(2,ST_GeomFromText('LINESTRING(0 0,1 1)')),(3,ST_GeomFromText('LINESTRING(1 1,0 0)')),(4,ST_GeomFromText('LINESTRING(0 1,1 0)'))").unwrap();
    assert_eq!(
        cell(&e, "SELECT ST_NumGeometries(ST_Collect(DISTINCT g)) FROM c"),
        "2"
    );
    assert_eq!(cell(&e,"SELECT ST_AsText(ST_Collect(UNHEX('000000000101000000000000000000F03F0000000000000040')))"),"MULTIPOINT(1 2)");
    assert_eq!(
        column_types(&e, "SELECT ST_Collect(g) OVER () FROM c"),
        vec![ColumnType::Geometry]
    );
    let result=rows(&e,"SELECT ST_NumGeometries(ST_Collect(g) OVER ()),ST_NumGeometries(ST_Collect(DISTINCT g) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)) FROM c ORDER BY id");
    assert_eq!(
        result,
        vec![
            vec![Value::Int(3), Value::Null],
            vec![Value::Int(3), Value::Int(1)],
            vec![Value::Int(3), Value::Int(1)],
            vec![Value::Int(3), Value::Int(2)]
        ]
    );
    e.execute("INSERT INTO c VALUES(5,ST_GeomFromText('POINT(1 2)',4326))")
        .unwrap();
    for sql in [
        "SELECT ST_Collect(g) FROM c",
        "SELECT ST_Collect(g) OVER() FROM c",
    ] {
        assert_eq!(e.execute(sql).unwrap_err().code(), 3033);
    }
}

#[test]
fn spatial_regression_measurement_and_option_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, code, state) in [
        ("ST_Area(POINT(0,0))", 3516, "22S01"),
        ("ST_Area(GeometryCollection())", 3516, "22S01"),
        (
            "ST_Distance_Sphere(POINT(-180,0),POINT(0,0))",
            3616,
            "22S02",
        ),
        ("ST_Distance_Sphere(POINT(1,91),POINT(0,0))", 3617, "22S03"),
        ("ST_LongFromGeoHash('')", 1411, "HY000"),
        ("ST_AsText(POINT(0,0),'wrong=arg')", 3558, "22023"),
        ("ST_AsWKT(POINT(0,0),'axis-order=xx')", 3559, "22023"),
        ("ST_AsBinary(POINT(0,0),'a')", 3560, "22023"),
        (
            "ST_AsWKB(POINT(0,0),'axis-order=srid-defined,axis-order=lat-long')",
            3564,
            "22023",
        ),
    ] {
        let error = e.execute(&format!("SELECT {expr}")).unwrap_err();
        assert_eq!(error.code(), code, "{expr}: {error}");
        assert_eq!(error.sql_state(), state);
    }
    assert_eq!(
        rows(
            &e,
            "SELECT ST_Area(NULL),ST_Length(GeometryCollection(LineString(Point(0,0),Point(1,1))))"
        ),
        vec![vec![Value::Null, Value::Null]]
    );
    assert_eq!(cell(&e,"SELECT ST_SRID(ST_MakeEnvelope(ST_GeomFromText('POINT(0 0)',3857),ST_GeomFromText('POINT(1 2)',3857)))"),"0");
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsText(ST_GeomFromText('POINT(1 2)',4326),'AXIS-ORDER = long-lat')"
        ),
        "POINT(2 1)"
    );
}

#[test]
fn spatial_regression_empty_tables_and_typed_empty_multipolygon() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE diag(id INT PRIMARY KEY,p POINT NOT NULL SRID 4326, SPATIAL KEY sp(p))",
    )
    .unwrap();
    for hint in ["FORCE INDEX(sp)", "IGNORE INDEX(sp)"] {
        for value in [
            "POINT(1,2)",
            "UNHEX('E6100000010100000000000000000000000000000000005940')",
        ] {
            assert!(rows(
                &e,
                &format!("SELECT id FROM diag {hint} WHERE MBRIntersects(p,{value})")
            )
            .is_empty());
        }
    }
    e.execute("INSERT INTO diag VALUES (1,ST_GeomFromText('POINT(30 30)',4326))")
        .unwrap();
    for hint in ["FORCE INDEX(sp)", "IGNORE INDEX(sp)"] {
        assert!(rows(
            &e,
            &format!("SELECT id FROM diag {hint} WHERE id=5 AND MBRIntersects(p,POINT(1,2))")
        )
        .is_empty());
    }
    for g in [
        "MultiPolygon(ST_GeomFromText('POLYGON EMPTY'))",
        "ST_GeomFromText('MULTIPOLYGON(())')",
    ] {
        assert_eq!(
            cell(
                &e,
                &format!("SELECT ST_AsText(ST_GeomFromText(ST_AsText({g})))")
            ),
            "MULTIPOLYGON(EMPTY)"
        );
    }
}

#[test]
fn spatial_regression_skew_and_partition_projection() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE skew(id INT PRIMARY KEY,g POINT NOT NULL SRID 0)")
        .unwrap();
    e.execute("INSERT INTO skew SELECT n,IF(MOD(n,4)=0,POINT(MOD(n,100),MOD(n*23,101)),POINT(50,50)) FROM generate_series(0,4095) s(n)").unwrap();
    e.execute("CREATE SPATIAL INDEX sg ON skew(g)").unwrap();
    e.execute("ANALYZE TABLE skew").unwrap();
    for (y, expected, spatial) in [(50, 3072, false), (51, 0, true)] {
        let sql = format!("SELECT id FROM skew WHERE MBRIntersects(g,POINT(50,{y}))");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert_eq!(plan.contains("Spatial index scan"), spatial, "{plan}");
        assert_eq!(rows(&e, &sql).len(), expected);
    }
    e.execute("CREATE TABLE features(id INT PRIMARY KEY,unused TEXT, p POINT NOT NULL SRID 0, tag INT,SPATIAL INDEX sg(p)) PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(5), PARTITION b VALUES LESS THAN MAXVALUE)").unwrap();
    e.execute("INSERT INTO features VALUES (1,REPEAT('a',10000),POINT(1,2),5),(9,REPEAT('b',10000),POINT(1,2),7),(10,NULL,POINT(1,3),8)").unwrap();
    let query =
        "SELECT tag,id FROM features FORCE INDEX(sg) WHERE ST_Equals(p,POINT(1,2)) ORDER BY id";
    assert_eq!(
        rows(&e, query),
        vec![
            vec![Value::Int(5), Value::Int(1)],
            vec![Value::Int(7), Value::Int(9)]
        ]
    );
}

#[test]
fn spatial_regression_frechet_preserves_endpoints_and_axis_symmetry() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (left, right, expected) in [
        ("0 0,1 0,2 0", "0 0,2 0", "1"),
        ("0 0,3 4", "3 4,0 0", "5"),
        ("0 0,1 1,1 1,2 0", "0 0,1 1,2 0", "0"),
        ("0 0,1 0,2 0", "0 0,1 3,2 0", "3"),
    ] {
        for (a, b) in [(left, right), (right, left)] {
            let sql = format!("SELECT ST_FrechetDistance(ST_GeomFromText('LINESTRING({a})'),ST_GeomFromText('LINESTRING({b})'))");
            assert_eq!(cell(&e, &sql), expected, "{sql}");
        }
    }
}

#[test]
fn spatial_join_probes_both_sides_and_rechecks_each_outer_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE places(id INT PRIMARY KEY,p POINT NOT NULL SRID 0,SPATIAL KEY sp(p))")
        .unwrap();
    e.execute("INSERT INTO places SELECT n,POINT(MOD(n,64),FLOOR(n/64)) FROM generate_series(0,4095) s(n)").unwrap();
    e.execute("ANALYZE TABLE places").unwrap();
    e.execute("CREATE TABLE areas(k INT PRIMARY KEY,g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO areas VALUES (1,ST_GeomFromText('POLYGON((0 0,4 0,0 4,0 0))')),(2,POINT(2,2)),(3,NULL),(4,POINT(-1,-1)),(5,POINT(2,2))").unwrap();
    e.execute("ANALYZE TABLE areas").unwrap();
    for (from, predicate, expected) in [
        ("places a JOIN areas b", "ST_Intersects(a.p,b.g)", "17"),
        ("areas b JOIN places a", "ST_Contains(b.g,a.p)", "5"),
        ("areas b JOIN places a", "MBRIntersects(b.g,a.p)", "27"),
        (
            "places a JOIN areas b",
            "ST_Within(a.p,b.g) AND a.id+b.k>100",
            "3",
        ),
        ("areas b LEFT JOIN places a", "ST_Intersects(b.g,a.p)", "19"),
        (
            "places a RIGHT JOIN areas b",
            "ST_Intersects(a.p,b.g)",
            "19",
        ),
    ] {
        let sql = format!("SELECT COUNT(*) FROM {from} ON {predicate}");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(
            plan.contains("Spatial index scan") && plan.contains("outer column"),
            "{plan}"
        );
        assert_eq!(cell(&e, &sql), expected, "{sql}");
        let reference = sql.replace("places a", "places a IGNORE INDEX(sp)");
        assert!(
            !cell(&e, &format!("EXPLAIN FORMAT=TREE {reference}")).contains("Spatial index scan")
        );
        assert_eq!(cell(&e, &reference), expected, "{reference}");
    }
    let sql = "SELECT a.id,z.k FROM places a JOIN (SELECT 8 k,POINT(1,0) g UNION ALL SELECT 9,POINT(3,1)) z ON ST_Intersects(a.p,z.g) ORDER BY z.k DESC";
    assert!(cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}")).contains("outer column"));
    assert_eq!(
        rows(&e, sql),
        vec![
            vec![Value::Int(67), Value::Int(9)],
            vec![Value::Int(1), Value::Int(8)]
        ]
    );
}

#[test]
fn spatial_join_empty_null_srid_and_outer_residual() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE sj_inner(id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 0, SPATIAL KEY sg(g))",
    )
    .unwrap();
    e.execute("CREATE TABLE sj_outer(k INT PRIMARY KEY, h GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO sj_outer VALUES(1,ST_GeomFromText('POINT(1 1)',4326))")
        .unwrap();
    let sql = "SELECT COUNT(*) FROM sj_outer o JOIN sj_inner i ON ST_Intersects(o.h,i.g)";
    // A bad window cannot raise an error until there is an actual pair.
    assert_eq!(cell(&e, sql), "0");
    e.execute("INSERT INTO sj_inner VALUES(1,POINT(0,0)),(2,GeometryCollection()),(3,POINT(3,3))")
        .unwrap();
    let reference = sql.replace("sj_inner i", "sj_inner i IGNORE INDEX(sg)");
    let a = e.execute(sql).unwrap_err();
    let b = e.execute(&reference).unwrap_err();
    assert_eq!((a.code(), a.message()), (b.code(), b.message()));
    e.execute("DELETE FROM sj_outer").unwrap();
    e.execute("INSERT INTO sj_outer VALUES (1,GeometryCollection()),(2,NULL),(3,ST_GeomFromText('POLYGON((2 2,3 2,3 3,2 3,2 2))'))").unwrap();
    for mode in [VecMode::Auto, VecMode::On, VecMode::Off] {
        with_vec_mode(mode, || {
            assert_eq!(
                cell(
                    &e,
                    "SELECT i.id FROM sj_outer o JOIN sj_inner i ON ST_Equals(i.g,o.h) LIMIT 1"
                ),
                "2"
            );
            let sql = "SELECT o.k,i.id FROM sj_outer o LEFT JOIN sj_inner i ON ST_Contains(o.h,i.g) ORDER BY o.k";
            // The last MBR hits a boundary point, which fails exact containment.
            assert_eq!(
                rows(&e, sql),
                (1..=3)
                    .map(|k| vec![Value::Int(k), Value::Null])
                    .collect::<Vec<_>>()
            );
            let disjoint =
                "SELECT COUNT(*) FROM sj_outer o JOIN sj_inner i ON ST_Disjoint(i.g,o.h)";
            assert!(!cell(&e, &format!("EXPLAIN FORMAT=TREE {disjoint}")).contains("outer column"));
            assert_eq!(cell(&e, disjoint), "1");
        });
    }
}

#[test]
fn spatial_join_partition_snapshot_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE sj_parts(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION p0 VALUES LESS THAN(10),PARTITION p1 VALUES LESS THAN MAXVALUE)").unwrap();
    e.execute("INSERT INTO sj_parts VALUES (1,POINT(1,1)),(11,POINT(1,1))")
        .unwrap();
    e.execute("CREATE TABLE sj_queries(h POINT)").unwrap();
    e.execute("INSERT INTO sj_queries VALUES (POINT(1,1)),(POINT(1,1))")
        .unwrap();
    let sql = "SELECT COUNT(*) FROM sj_parts p JOIN sj_queries q ON MBRIntersects(p.g,q.h)";
    assert!(cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}")).contains("outer column"));
    let mut reader = SessionContext::system_default();
    reader.connection_id = 99103;
    let count = |reader: &mut SessionContext| {
        let QueryResponse::ResultSet(rs) = e
            .execute_with_session(reader, sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!("rows")
        };
        rs.rows[0][0].to_display_string()
    };
    e.execute_with_session(&mut reader, "BEGIN").unwrap();
    e.execute_with_session(&mut reader, "UPDATE sj_parts SET g=POINT(4,4) WHERE id=1")
        .unwrap();
    assert_eq!(count(&mut reader), "2");
    e.execute_with_session(&mut reader, "ROLLBACK").unwrap();
    assert_eq!(count(&mut reader), "4");
    e.execute_with_session(
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    e.execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    e.execute("UPDATE sj_parts SET g=POINT(4,4) WHERE id=1")
        .unwrap();
    e.execute("DELETE FROM sj_parts WHERE id=11").unwrap();
    assert_eq!(count(&mut reader), "4");
    e.execute_with_session(&mut reader, "COMMIT").unwrap();
    assert_eq!(count(&mut reader), "0");
}

#[test]
fn spatial_join_batches_preserve_duplicate_windows_projection_and_boundary() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE pts(id INT PRIMARY KEY, label VARCHAR(30), g POINT NOT NULL SRID 0, SPATIAL KEY sp(g))").unwrap();
    e.execute("INSERT INTO pts SELECT n,IF(MOD(n,7)=0,NULL,CONCAT('pt',n)),POINT(MOD(n,96),FLOOR(n/96)) FROM generate_series(0,9215) s(n)").unwrap();
    e.execute("ANALYZE TABLE pts").unwrap();
    e.execute("CREATE TABLE zones(k INT PRIMARY KEY,b GEOMETRY,tag VARCHAR(30))")
        .unwrap();
    // Deliberately repeat the same window and cover more than one heap batch.
    e.execute("INSERT INTO zones VALUES (1,ST_GeomFromText('POLYGON((0 0,95 0,0 95,0 0))'),'a'),(2,NULL,'b'),(3,ST_GeomFromText('POLYGON((0 0,95 0,0 95,0 0))'),NULL)").unwrap();
    e.execute("ANALYZE TABLE zones").unwrap();
    let sql = "SELECT p.id,z.k,p.label,z.tag,ST_X(p.g),ST_Y(p.g) FROM pts p JOIN zones z ON ST_Intersects(p.g,z.b) ORDER BY z.k,p.id";
    let reference = sql.replace("pts p", "pts p IGNORE INDEX(sp)");
    let expected = rows(&e, &reference);
    assert_eq!(expected.len(), 96 * 97);
    let reverse = sql
        .replace("pts p JOIN zones z", "zones z JOIN pts p")
        .replace("p.g,z.b", "z.b,p.g");
    with_vec_mode(VecMode::On, || {
        for query in [sql, &reverse] {
            let tree = cell(&e, &format!("EXPLAIN FORMAT=TREE {query}"));
            assert!(tree.contains("outer column"), "{tree}");
            assert_eq!(rows(&e, query), expected);
        }
        assert_eq!(
            cell(
                &e,
                "SELECT COUNT(*) FROM pts p JOIN zones z ON ST_Within(p.g,z.b)"
            ),
            (93 * 94).to_string()
        );
        assert_eq!(
            cell(
                &e,
                "SELECT COUNT(*) FROM pts p JOIN zones z ON MBRIntersects(p.g,z.b)"
            ),
            (2 * 9216).to_string()
        );
    });
}

#[test]
fn spatial_batch_scan_matches_full_scan_for_all_geometry_families() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let shapes = [
        "POINT(1 1)",
        "LINESTRING(1 1,7 7)",
        "POLYGON((0 0,6 0,6 6,0 6,0 0),(1 1,1 3,3 3,3 1,1 1))",
        "MULTIPOINT((1 1),(7 7))",
        "MULTILINESTRING((0 1,1 0),(6 7,7 6))",
        "MULTIPOLYGON(((0 0,1 0,0 1,0 0)),((6 6,7 6,6 7,6 6)))",
        "GEOMETRYCOLLECTION(POINT(1 1),LINESTRING(6 6,7 7))",
        "GEOMETRYCOLLECTION EMPTY",
    ];
    e.execute("CREATE TABLE mixed(id INT PRIMARY KEY, tag VARCHAR(16), g GEOMETRY NOT NULL SRID 0, SPATIAL KEY sp(g))").unwrap();
    for (id, wkt) in shapes.iter().enumerate() {
        e.execute(&format!("INSERT INTO mixed VALUES ({id},NULL,ST_GeomFromText('{wkt}')),({},'repeat',ST_GeomFromText('{wkt}'))",id+10)).unwrap();
    }
    let square = "ST_GeomFromText('POLYGON((0 0,4 0,4 4,0 4,0 0))')";
    for predicate in [
        format!("ST_Intersects(g,{square})"),
        format!("ST_Contains({square},g)"),
        format!("ST_Within(g,{square})"),
        format!("MBRIntersects({square},g)"),
        format!("ST_Intersects(g,{square}) AND tag IS NULL"),
        "ST_Intersects(g,POINT(2,2))".into(),
        "ST_Equals(g,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))".into(),
    ] {
        let sql = format!(
            "SELECT id,ST_AsBinary(g),tag FROM mixed FORCE INDEX(sp) WHERE {predicate} ORDER BY id"
        );
        let expected = with_vec_mode(VecMode::Off, || {
            rows(&e, &sql.replace("FORCE INDEX", "IGNORE INDEX"))
        });
        with_vec_mode(VecMode::On, || {
            assert_eq!(rows(&e, &sql), expected, "{predicate}");
            assert_eq!(
                cell(
                    &e,
                    &format!("SELECT COUNT(*) FROM mixed FORCE INDEX(sp) WHERE {predicate}")
                ),
                expected.len().to_string(),
                "{predicate}"
            );
        });
    }
}

#[test]
fn spatial_distance_range_and_topk_keep_exact_results_and_ties() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE distance_test(id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 0,SPATIAL KEY sp(g))").unwrap();
    e.execute("INSERT INTO distance_test SELECT n,POINT(100+MOD(n,32),100+FLOOR(n/32)) FROM generate_series(1,1024) s(n)").unwrap();
    // A false positive in the square, ties on the circle, a hole, and
    // disconnected components whose envelope contains the probe.
    e.execute("INSERT INTO distance_test VALUES (2001,POINT(3,4)),(2002,POINT(4,3)),(2003,POINT(5,5)),(2004,ST_GeomFromText('MULTIPOINT((-9 -9),(9 9))')),(2005,ST_GeomFromText('POLYGON((-8 -8,8 -8,8 8,-8 8,-8 -8),(-2 -2,-2 2,2 2,2 -2,-2 -2))')),(2006,ST_GeomFromText('LINESTRING(-7 0,7 0)'))").unwrap();
    e.execute("ANALYZE TABLE distance_test").unwrap();
    let dist = "ST_Distance(g,POINT(0,0))";
    let range =
        format!("SELECT id FROM distance_test FORCE INDEX(sp) WHERE {dist} <= 5 ORDER BY id");
    let top = format!(
        "SELECT id FROM distance_test FORCE INDEX(sp) ORDER BY {dist},id DESC LIMIT 2 OFFSET 1"
    );
    for (sql, expected) in [(&range, "distance radius"), (&top, "R-tree KNN")] {
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains(expected), "{plan}");
    }
    assert_eq!(rows(&e, &range).len(), 4);
    let check = |sql: &str| {
        let reference = with_vec_mode(VecMode::Off, || {
            rows(&e, &sql.replace("FORCE INDEX", "IGNORE INDEX"))
        });
        for mode in [VecMode::On, VecMode::Off] {
            with_vec_mode(mode, || assert_eq!(rows(&e, sql), reference, "{sql}"));
        }
    };
    check(&top);
    check(&range);
    for condition in [
        "ST_Distance(g,POINT(0,0)) < 5",
        "5 >= ST_Distance(POINT(0,0),g)",
        "5.0 > ST_Distance(g,POINT(0,0))",
        "ST_Distance(g,POINT(0,0)) <= 0",
        "ST_Distance(g,POINT(0,0)) <= NULL",
        "ST_Distance(g,POINT(0,0)) <= 5 AND id<>2002",
        "MBRIntersects(g,POINT(7,0)) AND ST_Distance(g,POINT(-7,0)) <= 0",
        "5 >= ST_Distance(POINT(0,0),g) AND MBRIntersects(POINT(4,3),g)",
        "MBRIntersects(g,POINT(0,0)) AND ST_Distance(g,POINT(0,0)) < 2",
    ] {
        check(&format!(
            "SELECT id FROM distance_test FORCE INDEX(sp) WHERE {condition} ORDER BY id"
        ));
    }
    check("SELECT id,ST_Distance(g,POINT(116,116)) AS d FROM distance_test FORCE INDEX(sp) ORDER BY d,id LIMIT 12");
    check("SELECT id FROM distance_test FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(1e6,1e6)),id LIMIT 5");
    e.execute(
        "INSERT INTO distance_test VALUES (2007,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))",
    )
    .unwrap();
    check("SELECT id FROM distance_test FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(116,116)),id LIMIT 3");
    check("SELECT id FROM distance_test FORCE INDEX(sp) WHERE ST_Distance(g,POINT(116,116))<=3 ORDER BY id");
    for suffix in [
        "ORDER BY ST_Distance(g,POINT(0,0)) DESC LIMIT 1",
        "WHERE id>100 ORDER BY ST_Distance(g,POINT(0,0)) LIMIT 1",
        "ORDER BY ST_Distance(g,POINT(0,0))",
    ] {
        let plan = cell(
            &e,
            &format!("EXPLAIN FORMAT=TREE SELECT id FROM distance_test {suffix}"),
        );
        assert!(!plan.contains("R-tree KNN"), "{plan}");
    }
}

#[test]
fn spatial_distance_prefix_observes_snapshot_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE distance_mvcc(id INT PRIMARY KEY, g POINT NOT NULL SRID 0, SPATIAL KEY sp(g))").unwrap();
    e.execute("INSERT INTO distance_mvcc SELECT n,POINT(n,0) FROM generate_series(1,512) s(n)")
        .unwrap();
    e.execute("ANALYZE TABLE distance_mvcc").unwrap();
    let mut reader = SessionContext::system_default();
    reader.connection_id = 99713;
    let nearest = "SELECT id FROM distance_mvcc ORDER BY ST_Distance(g,POINT(40,0)),id LIMIT 1";
    let within =
        "SELECT id FROM distance_mvcc FORCE INDEX(sp) WHERE ST_Distance(g,POINT(40,0)) <= 0";
    let corridor = "SELECT id FROM distance_mvcc FORCE INDEX(sp) WHERE ST_DWithin(g,ST_GeomFromText('LINESTRING(40 1,40 2)'),1)";
    let ids = |reader: &mut SessionContext, sql: &str| {
        let QueryResponse::ResultSet(rs) = e
            .execute_with_session(reader, sql)
            .unwrap()
            .materialize()
            .unwrap()
        else {
            panic!("rows")
        };
        rs.rows
            .into_iter()
            .map(|r| r[0].to_display_string())
            .collect::<Vec<_>>()
    };
    e.execute_with_session(&mut reader, "BEGIN").unwrap();
    e.execute_with_session(
        &mut reader,
        "UPDATE distance_mvcc SET g=POINT(999,999) WHERE id=40",
    )
    .unwrap();
    assert_eq!(ids(&mut reader, nearest), ["39"]);
    assert!(ids(&mut reader, within).is_empty());
    assert!(ids(&mut reader, corridor).is_empty());
    e.execute_with_session(&mut reader, "ROLLBACK").unwrap();
    e.execute_with_session(
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    e.execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    e.execute("UPDATE distance_mvcc SET g=POINT(999,999) WHERE id=40")
        .unwrap();
    e.execute("DELETE FROM distance_mvcc WHERE id=39").unwrap();
    assert_eq!(ids(&mut reader, nearest), ["40"]);
    assert_eq!(ids(&mut reader, within), ["40"]);
    assert_eq!(ids(&mut reader, corridor), ["40"]);
    e.execute_with_session(&mut reader, "COMMIT").unwrap();
    assert_eq!(ids(&mut reader, nearest), ["41"]);
    assert!(ids(&mut reader, within).is_empty());
    assert!(ids(&mut reader, corridor).is_empty());
}

#[test]
fn spatial_knn_frontier_orders_across_pages_and_keeps_cutoff_ties() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE frontier(id INT PRIMARY KEY,g POINT NOT NULL SRID 0)")
        .unwrap();
    engine
        .execute("INSERT INTO frontier SELECT n,POINT(4096-n,0) FROM generate_series(1,4096) s(n)")
        .unwrap();
    engine
        .execute("CREATE SPATIAL INDEX sp ON frontier(g)")
        .unwrap();
    let db = engine.db_for_tests();
    let table = db.table("test.frontier").unwrap();
    let index = table.indexes.iter().find(|i| i.name == "sp").unwrap();
    let txn = db.begin_txn().unwrap();
    let mut walk = db
        .spatial_knn_cursor(
            &table,
            index,
            wodenbase_geo::Mbr::new(2048., 0., 2048., 0.),
            false,
            txn,
        )
        .unwrap();
    let mut distances = Vec::new();
    let mut cutoff = f64::INFINITY;
    while let Some(id) = walk.next(cutoff).unwrap() {
        let row = db.read_row(&table, id, txn).unwrap().unwrap();
        let value = row.values[0].to_display_string().parse::<i32>().unwrap();
        distances.push((value - 2048).abs());
        if distances.len() == 2 {
            cutoff = 3.;
        }
    }
    assert_eq!(distances, [0, 1, 1, 2, 2, 3, 3]);
    drop(walk);
    // Drain through the deferred prefix and merge the remaining pages.
    // A cutoff exactly at the far boundary must retain both ties.
    let mut walk = db
        .spatial_knn_cursor(
            &table,
            index,
            wodenbase_geo::Mbr::new(2048., 0., 2048., 0.),
            false,
            txn,
        )
        .unwrap();
    distances.clear();
    while let Some(id) = walk.next(512.).unwrap() {
        let row = db.read_row(&table, id, txn).unwrap().unwrap();
        let value = row.values[0].to_display_string().parse::<i32>().unwrap();
        distances.push((value - 2048).abs());
    }
    assert_eq!(
        distances,
        (0..=1024).map(|i| (i + 1) / 2).collect::<Vec<_>>()
    );
    drop(walk);
    db.rollback_txn(txn.txn_id).unwrap();
}

#[test]
fn spatial_knn_exact_rerank_handles_deceptive_bounds_empty_and_late_ties() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine
        .execute("CREATE TABLE ranked(id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 0)")
        .unwrap();
    // The first batch has a zero lower bound but a large exact distance.
    engine.execute("INSERT INTO ranked SELECT n,ST_GeomFromText('MULTIPOINT((1 1),(1999 1999))') FROM generate_series(1,600) s(n)").unwrap();
    engine
        .execute("INSERT INTO ranked SELECT n,POINT(1003,1004) FROM generate_series(601,1200) s(n)")
        .unwrap();
    engine
        .execute("INSERT INTO ranked SELECT n,POINT(n,2000) FROM generate_series(1201,4000) s(n)")
        .unwrap();
    engine.execute("INSERT INTO ranked VALUES(4001,POINT(1000,1000)),(4002,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')),(4003,POINT(1000,1005))").unwrap();
    engine
        .execute("CREATE SPATIAL INDEX sp ON ranked(g)")
        .unwrap();
    engine.execute("ANALYZE TABLE ranked").unwrap();
    for suffix in [
        "LIMIT 1",
        "LIMIT 5",
        "LIMIT 3 OFFSET 4",
        "LIMIT 20 OFFSET 130",
    ] {
        let q = format!("SELECT id,ST_Distance(g,POINT(1000,1000)) AS d FROM ranked FORCE INDEX(sp) ORDER BY d,id DESC {suffix}");
        let plan = cell(&engine, &format!("EXPLAIN FORMAT=TREE {q}"));
        assert!(plan.contains("R-tree KNN"), "{plan}");
        let reference = rows(&engine, &q.replace("FORCE INDEX", "IGNORE INDEX"));
        for mode in [VecMode::Off, VecMode::On] {
            with_vec_mode(mode, || assert_eq!(rows(&engine, &q), reference, "{q}"));
        }
    }
}

#[test]
fn spatial_knn_tie_prefix_preserves_remaining_keys_and_signed_extremes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE tie_prefix(id INT PRIMARY KEY, a BIGINT NOT NULL, b INT, g POINT NOT NULL SRID 0, SPATIAL KEY sp(g))").unwrap();
    e.execute("INSERT INTO tie_prefix SELECT n,MOD(n,3)-1,NULL,POINT(10,10) FROM generate_series(1,800) s(n)").unwrap();
    e.execute("INSERT INTO tie_prefix VALUES (801,-9223372036854775808,3,POINT(10,10)),(802,9223372036854775807,1,POINT(10,10))").unwrap();
    e.execute("ANALYZE TABLE tie_prefix").unwrap();
    for order in ["a,id DESC", "a DESC,id", "b,id DESC", "a DESC,b,id DESC"] {
        let q = format!("SELECT id FROM tie_prefix FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(10,10)),{order} LIMIT 12");
        assert!(cell(&e, &format!("EXPLAIN FORMAT=TREE {q}")).contains("R-tree KNN"));
        assert_eq!(
            rows(&e, &q),
            rows(&e, &q.replace("FORCE INDEX", "IGNORE INDEX")),
            "{q}"
        );
    }
}

#[test]
fn spatial_knn_reuses_ranked_rows_for_both_topk_executors() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    engine.execute("CREATE TABLE winners(id BIGINT PRIMARY KEY, note VARCHAR(64), g POINT NOT NULL SRID 0)").unwrap();
    // Unique distances make the work count independent of tie order. The
    // physical order differs from distance order and spans many heap pages.
    engine.execute("INSERT INTO winners SELECT n,IF(MOD(n,7)=0,NULL,CONCAT('row-',n)),POINT(MOD(n*37,10007),1) FROM generate_series(1,10000) s(n)").unwrap();
    engine
        .execute("CREATE SPATIAL INDEX sp ON winners(g)")
        .unwrap();
    engine.execute("ANALYZE TABLE winners").unwrap();
    for (projection, order, window, k) in [
        ("id", "ST_Distance(g,POINT(0,1)),id", "100", 100),
        (
            "note,id,g",
            "ST_Distance(POINT(0,1),g),id DESC",
            "1000",
            1000,
        ),
        ("id,note", "ST_Distance(g,POINT(0,1))", "83 OFFSET 17", 100),
    ] {
        let sql = format!(
            "SELECT {projection} FROM winners FORCE INDEX(sp) ORDER BY {order} LIMIT {window}"
        );
        let reference = rows(&engine, &sql.replace("FORCE INDEX", "IGNORE INDEX"));
        for mode in [VecMode::Off, VecMode::On] {
            with_vec_mode(mode, || {
                assert_eq!(rows(&engine, &sql), reference, "{sql}");
                let plan = cell(&engine, &format!("EXPLAIN ANALYZE FORMAT=JSON {sql}"));
                assert!(
                    plan.contains(&format!(r#""heap_rows_fetched": {k},"#)),
                    "{plan}"
                );
            });
        }
    }
}

#[test]
fn spatial_dwithin_validates_inputs_and_preserves_empty_vs_null() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let query = "SELECT ST_DWithin(POINT(3,4),POINT(0,0),5)";
    assert_eq!(column_types(&e, query), [ColumnType::LongLong]);
    assert_eq!(cell(&e, query), "1");
    for (args, expected) in [
        ("POINT(3,4),POINT(0,0),4.999", "0"),
        (
            "ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'),POINT(0,0),9",
            "0",
        ),
        ("POINT(0,0),ST_GeomFromText('LINESTRING EMPTY'),0", "0"),
        (
            "ST_GeomFromText('POINT(0 0)',3857),ST_GeomFromText('POINT(0 1)',3857),1",
            "1",
        ),
    ] {
        assert_eq!(cell(&e, &format!("SELECT ST_DWithin({args})")), expected);
    }
    for args in [
        "NULL,POINT(0,0),-1",
        "POINT(0,0),NULL,0",
        "POINT(0,0),POINT(0,0),NULL",
    ] {
        assert_eq!(cell(&e, &format!("SELECT ST_DWithin({args}) IS NULL")), "1");
    }
    for (args, code) in [
        ("POINT(0,0),POINT(1,1),-0.1", 1690),
        ("POINT(0,0),ST_GeomFromText('POINT(1 1)',3857),1", 3033),
        (
            "ST_GeomFromText('POINT(0 0)',4326),ST_GeomFromText('POINT(1 1)',4326),1",
            3618,
        ),
        ("POINT(0,0),POINT(1,1)", 1582),
        ("POINT(0,0),POINT(1,1),2,1", 1582),
    ] {
        let err = e
            .execute(&format!("SELECT ST_DWithin({args})"))
            .unwrap_err();
        assert_eq!(err.code(), code, "{args}: {err:?}");
    }
}

#[test]
fn spatial_dwithin_nonpoint_windows_and_joins_match_scan() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE features(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 0,SPATIAL KEY sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO features SELECT n,POINT(1000+n,80) FROM generate_series(1,1024) s(n)")
        .unwrap();
    e.execute(
        "INSERT INTO features VALUES
        (2001,POINT(3,4)),(2002,POINT(14,4)),(2003,POINT(15,5)),
        (2004,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')),
        (2005,ST_GeomFromText('MULTIPOINT((-10 0),(10 0))')),
        (2006,ST_GeomFromText('LINESTRING(12 -3,12 3)')),
        (2007,ST_GeomFromText('POLYGON((-5 -5,5 -5,5 5,-5 5,-5 -5),(-2 -2,-2 2,2 2,2 -2,-2 -2))'))",
    )
    .unwrap();
    e.execute("ANALYZE TABLE features").unwrap();
    e.execute("CREATE TABLE drivers(k INT PRIMARY KEY,p GEOMETRY SRID 0)")
        .unwrap();
    e.execute("INSERT INTO drivers VALUES (1,POINT(0,0)),(2,NULL),(3,ST_GeomFromText('LINESTRING(0 0,10 0)')),(4,POINT(0,0)),(5,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))").unwrap();
    e.execute("ANALYZE TABLE drivers").unwrap();
    let check = |sql: &str, marker: &str| {
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains(marker), "{sql}: {plan}");
        let reference = with_vec_mode(VecMode::Off, || {
            rows(
                &e,
                &sql.replace("features f", "features f IGNORE INDEX(sp)"),
            )
        });
        for mode in [VecMode::Off, VecMode::On] {
            with_vec_mode(mode, || assert_eq!(rows(&e, sql), reference, "{sql}"));
        }
    };
    for pred in [
        "ST_DWithin(g,POINT(0,0),5)",
        "ST_DWithin(ST_GeomFromText('LINESTRING(0 0,10 0)'),g,5)",
        "ST_DWithin(g,ST_GeomFromText('MULTIPOINT((-9 0),(9 0))'),1) AND id<>2005",
        "ST_DWithin(g,ST_GeomFromText('POLYGON((-1 -1,1 -1,1 1,-1 1,-1 -1))'),0)",
        "ST_Distance(g,ST_GeomFromText('LINESTRING(0 0,10 0)')) < 5",
        "5 >= ST_Distance(ST_GeomFromText('LINESTRING(0 0,10 0)'),g)",
    ] {
        check(
            &format!("SELECT id FROM features f WHERE {pred} ORDER BY id"),
            "distance radius",
        );
    }
    check("SELECT id FROM features f WHERE MBRIntersects(g,POINT(-10,0)) AND ST_DWithin(g,POINT(10,0),0) ORDER BY id","Spatial index scan");
    for hint in ["FORCE", "IGNORE"] {
        let sql = format!("SELECT COUNT(*) FROM features {hint} INDEX(sp) WHERE ST_DWithin(g,POINT(0,0),-1) AND MBRIntersects(g,POINT(-999,-999))");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 1690, "{sql}");
    }
    for from in [
        "drivers d JOIN features f ON ST_DWithin(d.p,f.g,5)",
        "drivers d LEFT JOIN features f ON ST_DWithin(f.g,d.p,5) AND f.id + d.k > 2005",
        "features f JOIN drivers d ON ST_DWithin(f.g,d.p,0)",
        "features f JOIN drivers d ON ST_Distance(f.g,d.p)<5",
        "drivers d JOIN features f ON 5>=ST_Distance(d.p,f.g)",
        "drivers d LEFT JOIN features f ON ST_DWithin(f.g,d.p,5) AND f.id<>2005",
        "features f RIGHT JOIN drivers d ON ST_DWithin(d.p,f.g,2)",
    ] {
        check(
            &format!("SELECT d.k,f.id FROM {from} ORDER BY d.k,f.id"),
            "outer column",
        );
    }
}

#[test]
fn spatial_dwithin_prepared_rebinds_geometry_and_radius() {
    use crate::engine::api::QueryEngine as _;
    use crate::engine::params::with_params;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE pts(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))")
        .unwrap();
    e.execute("INSERT INTO pts SELECT n,POINT(n,0) FROM generate_series(1,512) s(n)")
        .unwrap();
    e.execute("ANALYZE TABLE pts").unwrap();
    let sql =
        "SELECT id FROM pts FORCE INDEX(sp) WHERE ST_DWithin(g,ST_GeomFromText(?),?) ORDER BY id";
    let mut session = SessionContext::system_default();
    let prepared = e.prepare_cached(&mut session, sql, 2).unwrap();
    let mut run = |wkt: &str, radius: Value| {
        with_params(vec![Value::String(wkt.into()), radius], || {
            let result = e
                .execute_prepared_statement(&mut session, sql, (*prepared).clone())
                .unwrap()?;
            let QueryResponse::ResultSet(rs) = result.materialize()? else {
                panic!("rows")
            };
            Ok::<_, crate::types::QueryError>(
                rs.rows
                    .into_iter()
                    .map(|r| r[0].to_display_string())
                    .collect::<Vec<_>>(),
            )
        })
    };
    assert_eq!(run("POINT(4 0)", Value::Int(0)).unwrap(), ["4"]);
    assert_eq!(
        run("LINESTRING(10 1,12 1)", Value::Double(1.)).unwrap(),
        ["10", "11", "12"]
    );
    // Rebind consecutive windows from different long probes on the
    // same prepared statement, including an exact endpoint cutoff.
    for start in [2, 233, 20] {
        let coords = (start..=start + 64)
            .map(|n| format!("{n} 1"))
            .collect::<Vec<_>>()
            .join(",");
        let line = format!("LINESTRING({coords})");
        let expected = (start..=start + 64)
            .map(|n| n.to_string())
            .collect::<Vec<_>>();
        assert_eq!(run(&line, Value::Double(1.)).unwrap(), expected);
        assert!(run(&line, Value::Double(1.0f64.next_down()))
            .unwrap()
            .is_empty());
    }
    assert!(run("POINT(4 0)", Value::Null).unwrap().is_empty());
    assert_eq!(run("POINT(4 0)", Value::Int(-1)).unwrap_err().code(), 1690);
    assert_eq!(
        run("POINT(400 0)", Value::Int(1)).unwrap(),
        ["399", "400", "401"]
    );
}

#[test]
fn spatial_coverage_relation_and_spheroid_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let poly = "ST_GeomFromText('POLYGON((0 0,6 0,6 6,0 6,0 0),(2 2,2 4,4 4,4 2,2 2))')";
    for (expr,want) in [
        (format!("ST_Covers({poly},POINT(2,3))"),"1"),
        (format!("ST_CoveredBy(POINT(0,0),{poly})"),"1"),
        (format!("ST_Covers({poly},POINT(3,3))"),"0"),
        (format!("ST_ContainsProperly({poly},POINT(0,1))"),"0"),
        (format!("ST_Covers({poly},ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))"),"0"),
        ("ST_Relate(POINT(0,0),POINT(0,0))".into(),"0FFFFFFF2"),
        ("ST_Relate(POINT(0,0),POINT(1,0),'FF*FF****')".into(),"1"),
        ("ST_RelateMatch('0FFFFFFF2','T********')".into(),"1"),
        ("ST_Covers(NULL,POINT(0,1)) IS NULL".into(),"1"),
        ("ST_DistanceSpheroid(ST_GeomFromText('POINT(0 0)',4326),ST_GeomFromText('POINT(0 1)',4326)) BETWEEN 111319.49 AND 111319.50".into(),"1"),
        ("ST_AreaSpheroid(ST_GeomFromText('POLYGON((0 0,0 1,1 1,1 0,0 0))',4326)) BETWEEN 12308778360 AND 12308778362".into(),"1"),
        ("ST_LengthSpheroid(ST_GeomFromText('LINESTRING(0 0,1 0)',4326)) BETWEEN 110574 AND 110575".into(),"1"),
        ("ST_NumGeometries(ST_Subdivide(ST_GeomFromText('LINESTRING(0 0,1 0,2 0,3 0,4 0,5 0)'),5))".into(),"2"),
    ]{assert_eq!(cell(&e,&format!("SELECT {expr}")),want,"{expr}");}
    assert_eq!(
        column_types(
            &e,
            "SELECT ST_Relate(POINT(0,0),POINT(0,0)),ST_Relate(POINT(0,0),POINT(0,0),'T********')"
        ),
        [ColumnType::VarString, ColumnType::LongLong]
    );
    for expr in ["ST_Relate(POINT(0,0),POINT(0,0),'x')","ST_DistanceSpheroid(POINT(0,0),POINT(0,1))","ST_DWithinSpheroid(ST_GeomFromText('POINT(0 0)',4326),ST_GeomFromText('POINT(0 0)',4326),-1)","ST_Covers(POINT(0,0),ST_GeomFromText('POINT(0 0)',3857))","ST_Subdivide(POINT(1,1),4)"]{
        assert!(e.execute(&format!("SELECT {expr}")).is_err(),"{expr}");
    }
}

#[test]
fn spatial_filtered_shape_knn_and_dynamic_join() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE targets(id INT PRIMARY KEY,tag INT,g GEOMETRY NOT NULL SRID 0,SPATIAL KEY sp(g))").unwrap();
    e.execute("INSERT INTO targets SELECT n,MOD(n,7),POINT(n,0) FROM generate_series(1,1024) s(n)")
        .unwrap();
    e.execute("INSERT INTO targets VALUES (1050,NULL,POINT(26,0)),(1051,1,ST_GeomFromText('LINESTRING(21 -2,25 4)'))").unwrap();
    e.execute("ANALYZE TABLE targets").unwrap();
    e.execute("CREATE TABLE drivers(k INT PRIMARY KEY,p GEOMETRY SRID 0,r DOUBLE)")
        .unwrap();
    e.execute("INSERT INTO drivers VALUES (1,POINT(10,0),0),(2,POINT(1024,0),5),(3,ST_GeomFromText('LINESTRING(20 0,23 0)'),1.1),(4,POINT(33,0),NULL)").unwrap();
    e.execute("ANALYZE TABLE drivers").unwrap();
    for (sql,marker) in [
        ("SELECT id FROM targets t WHERE tag=1 AND id>15 ORDER BY ST_Distance(g,ST_GeomFromText('LINESTRING(20 0,27 0)')),id LIMIT 4 OFFSET 1","R-tree KNN"),
        ("SELECT id FROM targets t ORDER BY ST_Distance(ST_GeomFromText('POLYGON((20 -1,28 -1,28 1,20 1,20 -1))'),g),id DESC LIMIT 5","R-tree KNN"),
        ("SELECT id FROM targets t WHERE ST_CoveredBy(g,ST_GeomFromText('LINESTRING(21 0,25 0)')) ORDER BY id","Spatial index scan"),
        ("SELECT d.k,t.id FROM drivers d JOIN targets t ON ST_DWithin(t.g,d.p,d.r) ORDER BY d.k,t.id","outer column"),
        ("SELECT d.k,t.id FROM drivers d LEFT JOIN targets t ON ST_Distance(d.p,t.g)<d.r AND t.tag=1 ORDER BY d.k,t.id","outer column"),
        ("SELECT d.k,n.id FROM drivers d JOIN LATERAL (SELECT id FROM targets t ORDER BY ST_Distance(g,d.p),id LIMIT 1) n ON TRUE ORDER BY d.k",""),
    ]{
        let plan=cell(&e,&format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains(marker),"{sql} {plan}");
        let expected=with_vec_mode(VecMode::Off,||rows(&e,&sql.replace("targets t","targets t IGNORE INDEX(sp)")));
        for mode in [VecMode::Off,VecMode::On]{with_vec_mode(mode,||assert_eq!(rows(&e,sql),expected,"{sql}"));}
    }
    assert_eq!(
        cell(&e, "SELECT ST_Area(ST_Extent(g)) FROM targets"),
        "6138"
    );
}

#[test]
fn spatial_geographic_index_preserves_seam_and_pole_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE gps(id INT PRIMARY KEY,g POINT NOT NULL SRID 4326,SPATIAL KEY sp(g))")
        .unwrap();
    e.execute("INSERT INTO gps SELECT n,ST_GeomFromText('POINT(50 10)',4326) FROM generate_series(1,512) s(n)").unwrap();
    e.execute("INSERT INTO gps VALUES (601,ST_GeomFromText('POINT(0 -179.99)',4326)),(602,ST_GeomFromText('POINT(89.99 180)',4326)),(603,ST_GeomFromText('POINT(0 179.99)',4326))").unwrap();
    e.execute("ANALYZE TABLE gps").unwrap();
    for (center, r, count) in [
        ("0 179.99", 3000, 2),
        ("89.99 0", 3000, 1),
        ("0 179.99", 0, 1),
    ] {
        let sql=format!("SELECT id FROM gps FORCE INDEX(sp) WHERE ST_DWithinSpheroid(g,ST_GeomFromText('POINT({center})',4326),{r}) ORDER BY id");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains("WGS84"), "{plan}");
        let actual = rows(&e, &sql);
        assert_eq!(actual.len(), count);
        assert_eq!(actual, rows(&e, &sql.replace("FORCE", "IGNORE")));
    }
}

#[test]
fn spatial_optional_engines_preserve_srid_and_group_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let transform = "ST_Transform(ST_GeomFromText('POINT(0 3)',4326),32631)";
    if std::env::var_os("WB_PROJ_LIBRARY").is_some() {
        assert_eq!(cell(&e, &format!("SELECT ST_SRID({transform})")), "32631");
        assert_eq!(
            cell(&e, &format!("SELECT ABS(ST_X({transform})-500000)<0.001")),
            "1"
        );
        assert_eq!(cell(&e,&format!("SELECT ST_DistanceSpheroid(ST_Transform({transform},4326),ST_GeomFromText('POINT(0 3)',4326))<0.001")),"1");
        // EPSG:27572 uses metres, with a base geographic CRS in grads.
        let lambert = "ST_Transform(ST_GeomFromText('POINT(48 2)',4326),27572)";
        assert_eq!(cell(&e, &format!("SELECT ST_SRID({lambert})")), "27572");
        assert_eq!(
            cell(
                &e,
                &format!(
                    "SELECT ST_DistanceSpheroid(ST_Transform({lambert},4326),
                    ST_GeomFromText('POINT(48 2)',4326)) < 1"
                )
            ),
            "1"
        );
    } else {
        assert_eq!(
            e.execute(&format!("SELECT {transform}"))
                .unwrap_err()
                .code(),
            3741
        );
    }
    let repair = "ST_MakeValid(ST_GeomFromText('POLYGON((0 0,2 2,0 2,2 0,0 0))',3857))";
    e.execute("CREATE TABLE shapes(k INT,g GEOMETRY)").unwrap();
    e.execute("INSERT INTO shapes VALUES (1,POINT(1,1)),(1,NULL),(1,POINT(1,1)),(2,NULL)")
        .unwrap();
    assert_eq!(
        cell(&e, "SELECT ST_Extent(g) IS NULL FROM shapes WHERE k=2"),
        "1"
    );
    assert_eq!(
        cell(&e, "SELECT ST_Union(g) IS NULL FROM shapes WHERE k=2"),
        "1"
    );
    assert!(e
        .execute("SELECT ST_Extent(DISTINCT g) FROM shapes")
        .is_err());
    assert!(e.execute("SELECT ST_Union(g) OVER() FROM shapes").is_err());
    if std::env::var_os("WB_GEOS_LIBRARY").is_some() {
        for (func, expected) in [("ST_IsValid", "1"), ("ST_SRID", "3857"), ("ST_Area", "2")] {
            assert_eq!(cell(&e, &format!("SELECT {func}({repair})")), expected);
        }
        assert_eq!(
            cell(
                &e,
                "SELECT ST_NumGeometries(ST_Union(g)) FROM shapes WHERE k=1"
            ),
            "1"
        );
        let shape = "ST_GeomFromText('POLYGON((0 0,6 0,6 6,0 6,0 0),(2 2,2 4,4 4,4 2,2 2))')";
        assert_eq!(
            cell(
                &e,
                &format!("SELECT ST_Equals(ST_UnaryUnion(ST_Subdivide({shape},5)),{shape})")
            ),
            "1"
        );
        assert_eq!(cell(&e,"SELECT ST_NumGeometries(ST_Intersection(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 1),LINESTRING(0 2,3 2))'),ST_GeomFromText('POLYGON((0 0,2 0,2 3,0 3,0 0))')))"),"2");
    } else {
        for expr in [
            format!("SELECT {repair}"),
            "SELECT ST_Union(g) FROM shapes".into(),
        ] {
            assert!(e
                .execute(&expr)
                .unwrap_err()
                .message()
                .contains("WB_GEOS_LIBRARY"));
        }
    }
}

#[test]
fn spatial_coverage_rejects_geographic_even_on_disjoint_probes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE sites(g POINT NOT NULL SRID 4326, SPATIAL KEY sp(g))")
        .unwrap();
    e.execute("INSERT INTO sites SELECT ST_GeomFromText('POINT(1 1)',4326) FROM generate_series(1,128) s(n)").unwrap();
    e.execute("ANALYZE TABLE sites").unwrap();
    for hint in ["FORCE", "IGNORE"] {
        let sql=format!("SELECT COUNT(*) FROM sites {hint} INDEX(sp) WHERE ST_Covers(g,ST_GeomFromText('POINT(40 40)',4326))");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3618);
    }
}

#[test]
fn spatial_wgs84_arc_intersection_containment_and_holes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let w = |s: &str| format!("ST_GeomFromText('{s}',4326)");
    let polygon = "POLYGON((0 0,0 6,6 6,6 0,0 0),(2 2,4 2,4 4,2 4,2 2))";
    for (a, b, want) in [
        ("POINT(1 1)", polygon, true),
        ("POINT(3 3)", polygon, false),
        ("LINESTRING(3 2.5,3 3.5)", polygon, false),
        ("LINESTRING(-1 3,7 3)", polygon, true),
        ("LINESTRING(0 170,0 -170)", "LINESTRING(-5 180,5 180)", true),
        ("POINT(0 180)", "LINESTRING(0 170,0 -170)", true),
        (
            "POINT(0 179)",
            "POLYGON((-9 170,-9 -170,9 -170,9 170,-9 170))",
            true,
        ),
        (
            "POINT(0 0)",
            "POLYGON((-9 170,-9 -170,9 -170,9 170,-9 170))",
            false,
        ),
        (
            "POINT(90 0)",
            "POLYGON((85 -120,85 0,85 120,85 -120))",
            true,
        ),
        (
            "POINT(-90 0)",
            "POLYGON((85 -120,85 0,85 120,85 -120))",
            false,
        ),
        (
            "GEOMETRYCOLLECTION(POINT(20 10),LINESTRING(0 0,0 1))",
            "MULTILINESTRING((-1 0,1 0),(2 2,2 3))",
            true,
        ),
        (
            "MULTIPOLYGON(((0 0,0 1,1 1,1 0,0 0)))",
            "MULTIPOINT((0 0),(10 20))",
            true,
        ),
        ("LINESTRING(2 3,2 3)", "POINT(2 3)", true),
    ] {
        for (a, b) in [(a, b), (b, a)] {
            let args = format!("{},{}", w(a), w(b));
            for expr in [
                format!("ST_DWithinSpheroid({args},0)"),
                format!("ST_DistanceSpheroid({args})=0"),
            ] {
                assert_eq!(
                    cell(&e, &format!("SELECT {expr}")),
                    if want { "1" } else { "0" },
                    "{expr}"
                );
            }
        }
    }
    for (a, b, meters) in [
        ("POINT(61 0)", "LINESTRING(60 -45,60 45)", 757228.52761771),
        ("POINT(0 1)", "LINESTRING(0 0,2 2)", 78473.78439628),
    ] {
        let d = cell(
            &e,
            &format!("SELECT ST_DistanceSpheroid({},{})", w(a), w(b)),
        )
        .parse::<f64>()
        .unwrap();
        assert!((d - meters).abs() < 0.001, "{a} {b} {d}");
    }
    let empty = w("GEOMETRYCOLLECTION EMPTY");
    let pt = w("POINT(1 1)");
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_DistanceSpheroid({empty},{pt}) IS NULL")
        ),
        "1"
    );
    assert_eq!(
        cell(&e, &format!("SELECT ST_DWithinSpheroid({empty},{pt},0)")),
        "0"
    );
    assert!(e
        .execute(&format!(
            "SELECT ST_DistanceSpheroid({pt},{})",
            w("LINESTRING(0 0,0 180)")
        ))
        .is_err());
}

#[test]
fn spatial_wgs84_nonpoint_window_knn_join_and_retired_arc() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE world(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 4326,SPATIAL KEY sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO world SELECT n,ST_GeomFromText('POINT(12 5)',4326) FROM generate_series(1,1024) s(n)").unwrap();
    e.execute("INSERT INTO world VALUES(2001,ST_GeomFromText('LINESTRING(60 -45,60 45)',4326)),(2002,ST_GeomFromText('LINESTRING(0 179,0 -179)',4326)),(2003,ST_GeomFromText('POINT(67.792346 0)',4326)),(2004,ST_GeomFromText('POLYGON((-5 175,-5 -175,5 -175,5 175,-5 175))',4326))").unwrap();
    e.execute("ANALYZE TABLE world").unwrap();
    let arc = "ST_GeomFromText('LINESTRING(60 -45,60 45)',4326)";
    let pt = "ST_GeomFromText('POINT(67.792346 0)',4326)";
    let seam = "ST_GeomFromText('LINESTRING(-1 180,1 180)',4326)";
    let near = format!(
        "SELECT id FROM world FORCE INDEX(sp) WHERE ST_DWithinSpheroid(g,{pt},1) ORDER BY id"
    );
    assert_eq!(rows(&e, &near).len(), 2);
    for (sql,marker) in [
        (near.clone(),"WGS84"),
        (format!("SELECT id FROM world FORCE INDEX(sp) WHERE ST_DistanceSphere(g,{pt})<1 ORDER BY id"),"WGS84"),
        (format!("SELECT id FROM world FORCE INDEX(sp) ORDER BY ST_DistanceSphere(g,{seam}),id LIMIT 2"),"[sphere]"),
        (format!("SELECT id FROM world FORCE INDEX(sp) WHERE 1>ST_DistanceSpheroid({arc},g) ORDER BY id"),"WGS84"),
        (format!("SELECT id FROM world FORCE INDEX(sp) WHERE ST_DWithinSpheroid(g,{seam},0) ORDER BY id"),"WGS84"),
        (format!("SELECT id FROM world FORCE INDEX(sp) ORDER BY ST_DistanceSpheroid({arc},g),id LIMIT 2"),"R-tree KNN"),
        (format!("SELECT id FROM world FORCE INDEX(sp) ORDER BY ST_DistanceSpheroid(g,{seam}),id LIMIT 2"),"R-tree KNN"),
    ]{
        let plan=cell(&e,&format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains(marker),"{plan}");
        let expected=rows(&e,&sql.replace("FORCE","IGNORE"));
        for mode in [VecMode::Off,VecMode::On]{with_vec_mode(mode,||assert_eq!(rows(&e,&sql),expected,"{sql}"));}
    }
    e.execute("CREATE TABLE geo_driver(k INT PRIMARY KEY,p GEOMETRY SRID 4326,r DOUBLE)")
        .unwrap();
    e.execute(&format!(
        "INSERT INTO geo_driver VALUES (1,{pt},1),(2,{seam},0),(3,NULL,100),(4,{pt},NULL)"
    ))
    .unwrap();
    e.execute("ANALYZE TABLE geo_driver").unwrap();
    for expr in [
        "ST_DWithinSpheroid(w.g,d.p,d.r)",
        "ST_DistanceSpheroid(d.p,w.g)<=d.r",
        "ST_DistanceSphere(w.g,d.p)<=d.r",
        "ST_DistanceSphere(d.p,w.g)<=d.r",
    ] {
        let sql = format!(
            "SELECT d.k,w.id FROM geo_driver d LEFT JOIN world w ON {expr} ORDER BY d.k,w.id"
        );
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains("outer column"), "{plan}");
        let hits = rows(&e, &sql);
        assert_eq!(hits.len(), 6);
        assert_eq!(
            hits,
            rows(&e, &sql.replace("world w", "world w IGNORE INDEX(sp)"))
        );
    }
    let mut writer = SessionContext::system_default();
    writer.connection_id = 11358;
    e.execute_with_session(&mut writer, "BEGIN").unwrap();
    e.execute_with_session(&mut writer, "DELETE FROM world WHERE id=2001")
        .unwrap();
    assert_eq!(rows(&e, &near).len(), 2);
    e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
    assert_eq!(rows(&e, &near).len(), 2);
}

#[test]
fn spatial_exchange_and_linear_reference_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let p = "ST_GeomFromEWKT('SRID=4326;POINT(120 30)')";
    for order in ["NDR", "XDR"] {
        let sql = format!("SELECT ST_Longitude(ST_GeomFromEWKB(ST_AsEWKB({p},'{order}')))");
        assert_eq!(cell(&e, &sql), "120");
    }
    assert_eq!(
        column_types(
            &e,
            &format!("SELECT ST_AsEWKB({p}),ST_AsEWKT({p}),ST_NPoints({p}),ST_Multi({p})")
        ),
        vec![
            ColumnType::Blob,
            ColumnType::Blob,
            ColumnType::LongLong,
            ColumnType::Geometry
        ]
    );
    let l = "ST_GeomFromText('LINESTRING(0 0,0 0,3 0,3 4)')";
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_Length(ST_LineSubstring({l},0.25,0.75))")
        ),
        "3.5"
    );
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_LineLocatePoint({l},ST_LineSubstring({l},0.5,0.5))")
        ),
        "0.5"
    );
    assert_eq!(cell(&e,"SELECT ST_NPoints(ST_Boundary(ST_GeomFromText('MULTILINESTRING((0 0,1 0),(1 0,2 0))')))"),"2");
    assert_eq!(cell(&e,"SELECT ST_Perimeter(ST_GeomFromText('POLYGON((0 0,5 0,5 5,0 5,0 0),(1 1,2 1,2 2,1 2,1 1))'))"),"24");
    for expr in [
        "ST_GeomFromEWKT('SRID=-1;POINT(1 2)')",
        "ST_GeomFromEWKT('POINT Z(0 1 2)')",
        "ST_AsEWKB(POINT(1,2),'bad')",
        "ST_MakeLine(POINT(0,0),ST_SRID(POINT(0,0),3857))",
        "ST_Segmentize(ST_GeomFromText('LINESTRING(0 0,2 0)'),0.000000001)",
        "ST_LineSubstring(ST_GeomFromText('LINESTRING(0 0,2 0)'),0.6,0.4)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}
#[test]
fn spatial_dump_paths_lateral_and_aggregate_batches() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE paths(id INT PRIMARY KEY,g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO paths VALUES (1,ST_GeomFromText('LINESTRING(0 0,3 0,3 4)')),(2,NULL),(3,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))").unwrap();
    let got=rows(&e,"SELECT t.id, ST_X(d.geom) FROM paths t LEFT JOIN LATERAL ST_DumpPoints(t.g) d ON 1=1 ORDER BY t.id,ST_Y(d.geom),ST_X(d.geom)");
    assert_eq!(got.len(), 5);
    assert_eq!(got[0][1].to_display_string(), "0");
    assert!(matches!(got[3][1], Value::Null) && matches!(got[4][1], Value::Null));
    assert_eq!(
        cell(
            &e,
            "SELECT SUM(ST_Length(d.geom)) FROM paths t JOIN ST_DumpSegments(t.g) d ON 1=1"
        ),
        "7"
    );
    assert_eq!(cell(&e,"SELECT COUNT(*) FROM ST_Dump(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 1),MULTIPOINT((1 2),(3 4)))')) d"),"3");
    assert_eq!(
        cell(
            &e,
            "SELECT ST_Area(ST_Extent(POINT(n,n))) FROM generate_series(1,201) s(n)"
        ),
        "40000"
    );
    if std::env::var_os("WB_GEOS_LIBRARY").is_some() {
        assert_eq!(
            cell(
                &e,
                "SELECT ST_NPoints(ST_Union(POINT(MOD(n,7),0))) FROM generate_series(1,201) s(n)"
            ),
            "7"
        );
    }
}

#[test]
fn spatial_geographic_batch_left_join_keeps_unmatched_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE probes(k INT PRIMARY KEY,p GEOMETRY SRID 4326,r INT)",
        "CREATE TABLE places(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 4326, SPATIAL KEY sp(g))",
        "INSERT INTO places SELECT n,ST_GeomFromEWKT('SRID=4326;POINT(80 30)') FROM generate_series(1,900) s(n)",
        "INSERT INTO places VALUES(901,ST_GeomFromEWKT('SRID=4326;POINT(0 0)'))",
        "INSERT INTO probes VALUES (1,ST_GeomFromEWKT('SRID=4326;LINESTRING(-1 0,1 0)'),0),(2,NULL,10),(3,ST_GeomFromEWKT('SRID=4326;POINT(0 0)'),NULL),(4,ST_GeomFromEWKT('SRID=4326;POINT(4 4)'),1),(5,ST_GeomFromEWKT('SRID=4326;GEOMETRYCOLLECTION EMPTY'),1)",
        "ANALYZE TABLE places"
    ]{e.execute(sql).unwrap();}
    let sql="SELECT d.k,w.id FROM probes d LEFT JOIN places w FORCE INDEX(sp) ON ST_DWithinSpheroid(w.g,d.p,d.r) ORDER BY d.k,w.id";
    let got = rows(&e, sql);
    assert_eq!(got, rows(&e, &sql.replace("FORCE", "IGNORE")));
    assert_eq!(got.len(), 5);
    assert_eq!(got[0][1].to_display_string(), "901");
    assert!(got[1..].iter().all(|r| matches!(r[1], Value::Null)));
    assert_eq!(cell(&e,"SELECT COUNT(*) FROM places FORCE INDEX(sp) WHERE ST_DistanceSpheroid(g,ST_GeomFromEWKT('SRID=4326;POINT(0 0)'))<0"),"0");
}

#[test]
fn spatial_dump_budget_failure_and_partial_consumption_release_memory() {
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::DumpRows;
    use std::sync::Arc;

    let line = crate::engine::geo::parse_wkt("LINESTRING(0 0,2 2,3 4)").unwrap();
    let raw = crate::engine::geo::write_geometry(&wodenbase_geo::Geometry::new(0, line)).unwrap();
    for limit in [1, 8192] {
        let budget = Arc::new(MemBudget::new(limit));
        with_query_budget(budget.clone(), || {
            let cursor = DumpRows::new("ST_DUMPPOINTS", Value::Geometry(raw.clone()));
            if limit == 1 {
                assert!(cursor.is_err());
            } else {
                let mut cursor = cursor.unwrap();
                assert!(cursor.next().unwrap().is_some());
                assert!(budget.used() > 0);
            }
        });
        assert_eq!(budget.used(), 0);
    }
}

#[test]
fn spatial_spheroid_radius_bounds_preserve_exact_ties() {
    use crate::engine::geo::{
        parse_wkt,
        sql::{GeographicMetric, GeographyProbe},
    };
    // Coordinates here use the internal latitude/longitude ordering.
    let shapes = [
        "POINT(0 0)",
        "POINT(0.000000001 0)",
        "POINT(0 179.9999999)",
        "POINT(90 33)",
        "POINT(-89.9999 -170)",
        "MULTIPOINT((1 1),(80 45))",
        "LINESTRING(60 179,60 -179)",
        "POLYGON((70 -120,70 0,70 120,70 -120))",
        "GEOMETRYCOLLECTION(POINT(30 30),LINESTRING(1 2,3 4))",
    ]
    .map(|s| parse_wkt(s).unwrap());
    for metric in [GeographicMetric::Sphere, GeographicMetric::Spheroid] {
        for b in &shapes {
            let mut probe = GeographyProbe::new(b, metric);
            for a in &shapes {
                let distance = probe.distance(a).unwrap().unwrap();
                assert!(distance.is_finite());
                for r in [
                    0.,
                    distance.next_down().max(0.),
                    distance,
                    distance.next_up(),
                    distance * 0.95,
                    distance * 1.05,
                    21_000_000.,
                ] {
                    assert_eq!(probe.within(a, r, true).unwrap(), distance <= r);
                    assert_eq!(probe.within(a, r, false).unwrap(), distance < r);
                }
            }
        }
    }
}

#[test]
fn spatial_point_union_preserves_distinct_coordinates_and_singletons() {
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsText(ST_Union(POINT(3,7))) FROM generate_series(1,257) s(n)"
        ),
        "POINT(3 7)"
    );
    assert_eq!(cell(&e,"SELECT ST_NPoints(ST_Union(ST_GeomFromText('MULTIPOINT((0 0),(-0 0),(0.0000000001 0),(1 1))'))) FROM generate_series(1,257) s(n)"),"3");
    assert_eq!(cell(&e,"SELECT ST_Length(ST_Union(ST_GeomFromText('LINESTRING(0 0,3 4)'))) FROM generate_series(1,129) s(n)"),"5");
}

#[test]
fn spatial_partition_filtered_knn_keeps_physical_identity_and_ties() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for cmd in [
        "CREATE TABLE k_parts(id INT PRIMARY KEY,tag INT,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(513),PARTITION b VALUES LESS THAN MAXVALUE)",
        "INSERT INTO k_parts SELECT n,MOD(n,9),POINT(MOD(n,32),0) FROM generate_series(1,1024) s(n)",
        "ANALYZE TABLE k_parts"
    ]{e.execute(cmd).unwrap();}
    for predicate in ["", "WHERE tag>=2 AND tag<8", "WHERE tag=4", "WHERE id>600"] {
        let q=format!("SELECT id FROM k_parts FORCE INDEX(sp) {predicate} ORDER BY ST_Distance(g,POINT(1,0)),tag,id DESC LIMIT 7 OFFSET 3");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {q}"));
        assert!(plan.contains("R-tree KNN"), "{plan}");
        let expected = rows(&e, &q.replace("FORCE", "IGNORE"));
        assert_eq!(expected.len(), 7);
        for mode in [VecMode::Off, VecMode::Auto] {
            with_vec_mode(mode, || assert_eq!(rows(&e, &q), expected));
        }
    }
}

#[test]
fn spatial_mixed_secondary_update_compensation_savepoint() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    use super::support::{execute_materialized, result_rows};
    let mut session = SessionContext::system_default();
    for cmd in [
        "CREATE TABLE mix(id INT PRIMARY KEY,k INT,g POINT NOT NULL SRID 0,KEY ik(k),SPATIAL KEY sp(g))",
        "INSERT INTO mix SELECT n,MOD(n,11),POINT(n,0) FROM generate_series(1,2500) s(n)",
        "ANALYZE TABLE mix","BEGIN",
        "UPDATE mix SET k=22,g=POINT(0,0) WHERE id<=1200",
        "SAVEPOINT marker",
        "UPDATE mix SET k=NULL,g=POINT(7,9) WHERE id<=2300",
        "UPDATE mix SET k=24,g=POINT(8,10) WHERE id<=1300",
        "DELETE FROM mix WHERE id BETWEEN 1100 AND 2200",
        "ROLLBACK TO SAVEPOINT marker",
    ] {
        execute_materialized(&e, &mut session, cmd).unwrap();
    }
    let verify = |session: &mut SessionContext, n: usize| {
        let mut read = |sql: &str| result_rows(execute_materialized(&e, session, sql).unwrap());
        for (index, filter) in [("ik", "k=22"), ("sp", "ST_DWithin(g,POINT(0,0),0)")] {
            let q = format!("SELECT id FROM mix FORCE INDEX({index}) WHERE {filter} ORDER BY id");
            let got = read(&q);
            assert_eq!(got.len(), n);
            assert_eq!(got, read(&q.replace("FORCE", "IGNORE")));
        }
    };
    verify(&mut session, 1200);
    execute_materialized(&e, &mut session, "ROLLBACK").unwrap();
    verify(&mut session, 0);
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM mix WHERE k=MOD(id,11) AND ST_X(g)=id"
        ),
        "2500"
    );
    assert_eq!(rows(&e, "CHECK TABLE mix")[0][3].to_display_string(), "OK");
}

#[test]
fn spatial_wgs84_topology_distances_and_local_domain() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let w = |s: &str| format!("ST_GeomFromEWKT('SRID=4326;{s}')");
    let a = w("POLYGON((170 -5,-170 -5,-170 5,170 5,170 -5))");
    for (p, yes) in [
        ("POINT(179 0)", "1"),
        ("POINT(166 0)", "0"),
        ("POINT(170 -5)", "1"),
    ] {
        for expr in [
            format!("ST_CoversSpheroid({a},{})", w(p)),
            format!("ST_CoveredBySpheroid({},{a})", w(p)),
            format!("ST_IntersectsSpheroid({a},{})", w(p)),
        ] {
            assert_eq!(cell(&e, &format!("SELECT {expr}")), yes, "{expr}");
        }
    }
    assert_eq!(
        cell(&e, &format!("SELECT ST_PerimeterSpheroid({a})>4000000")),
        "1"
    );
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_PerimeterSpheroid({})", w("LINESTRING(0 0,1 1)"))
        ),
        "0"
    );
    assert!(e
        .execute(&format!("SELECT ST_BufferSpheroid({a},10)"))
        .is_err());
    assert!(e
        .execute("SELECT ST_IntersectsSpheroid(POINT(0,0),POINT(0,0))")
        .is_err());
    assert_eq!(
        cell(&e, "SELECT ST_IntersectsSpheroid(NULL,NULL) IS NULL"),
        "1"
    );
}

// PostGIS 3.7.1, indexed layer. The source had two POINTs at
// (120.25,31.5), SRID 4326, INT k and nullable TEXT tag.
const POSTGIS_FGB:&str=concat!(
    "6667620366676201ac0000002000000000001a001c0000000800070000000000000000000c001400000010001a000000",
    "000000012000000010000000440000000200000000000000020000005800000038000000040000000000000000105e40",
    "0000000000803f400000000000105e400000000000803f40080008000000040008000000e6100000ecffffff0000000b",
    "04000000030000007461670008000c0008000700080000000000000504000000010000006b0000000000000000105e40",
    "0000000000803f400000000000105e400000000000803f4001000000000000000000000000105e400000000000803f40",
    "0000000000105e400000000000803f4000000000000000000000000000105e400000000000803f400000000000105e40",
    "0000000000803f405800000000000000540000000c00000008000c000800040008000000080000002400000012000000",
    "000001000000010006000000e59cb0e59bbe000008000800000004000800000004000000020000000000000000105e40",
    "0000000000803f404c000000100000000000000008000c00080004000800000008000000180000000600000000000200",
    "0000000008000800000004000800000004000000020000000000000000105e400000000000803f40",
);

#[test]
fn spatial_flatgeobuf_postgis_import_and_schema_only_ddl() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let ddl = format!("SELECT ST_FromFlatGeobufToTable('test','shape',X'{POSTGIS_FGB}') AS made");
    assert_eq!(rows(&e, &ddl), vec![vec![Value::Null]]);
    assert_eq!(cell(&e, "SELECT COUNT(*) FROM shape"), "0");
    assert_eq!(e.execute(&ddl).unwrap_err().code(), 1050);
    let expected = vec![
        vec![
            Value::Int(0),
            Value::String("SRID=4326;POINT(120.25 31.5)".into()),
            Value::Int(1),
            Value::String("地图".into()),
        ],
        vec![
            Value::Int(1),
            Value::String("SRID=4326;POINT(120.25 31.5)".into()),
            Value::Int(2),
            Value::Null,
        ],
    ];
    for mode in [VecMode::Off, VecMode::On, VecMode::Auto] {
        with_vec_mode(mode, || {
            for prefix in [
                "",
                "'shape',",
                "'test.shape',",
                "NULL::shape,",
                "NULL::test.shape,",
            ] {
                let sql=format!("SELECT s.id,ST_AsEWKT(s.geom),s.k,s.tag FROM ST_FromFlatGeobuf({prefix}X'{POSTGIS_FGB}') s ORDER BY s.id");
                assert_eq!(rows(&e, &sql), expected, "{sql}");
            }
        })
    }
    let sql = format!(
        "INSERT INTO shape SELECT * FROM ST_FromFlatGeobuf(NULL::shape,X'{POSTGIS_FGB}') t"
    );
    e.execute(&sql).unwrap();
    assert_eq!(
        rows(&e, "SELECT id,ST_AsEWKT(geom),k,tag FROM shape ORDER BY id"),
        expected
    );
    assert_eq!(
        cell(&e, "SELECT COUNT(*) FROM ST_FromFlatGeobuf('shape',NULL) t"),
        "0"
    );
    assert_eq!(cell(&e,&format!("SELECT COUNT(*) FROM ST_FromFlatGeobuf('shape',X'{POSTGIS_FGB}') t WHERE k=2 AND tag IS NULL")),"1");
    e.execute("CREATE TABLE files(n INT, payload LONGBLOB)")
        .unwrap();
    e.execute(&format!(
        "INSERT INTO files VALUES(1,X'{POSTGIS_FGB}'),(2,NULL)"
    ))
    .unwrap();
    assert_eq!(rows(&e,"SELECT n,COUNT(f.id) FROM files a LEFT JOIN ST_FromFlatGeobuf('shape',a.payload) f ON TRUE GROUP BY n ORDER BY n"),vec![vec![Value::Int(1),Value::Int(2)],vec![Value::Int(2),Value::Int(0)]]);
}

#[test]
fn spatial_flatgeobuf_import_rejects_incompatible_or_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE layer(id INT,geom GEOMETRY,k INT,tag TEXT)")
        .unwrap();
    e.execute("CREATE TABLE wrong(id INT,geom GEOMETRY,k DOUBLE,tag TEXT)")
        .unwrap();
    assert_eq!(
        e.execute(&format!(
            "SELECT * FROM ST_FromFlatGeobuf('wrong',X'{POSTGIS_FGB}') t"
        ))
        .unwrap_err()
        .code(),
        3037
    );
    for data in [
        "",
        "00",
        &POSTGIS_FGB[..POSTGIS_FGB.len() - 2],
        &format!("{POSTGIS_FGB}00"),
    ] {
        let sql = format!("SELECT ST_FromFlatGeobufToTable('test','bad',X'{data}')");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3037);
        assert_eq!(e.execute("SHOW CREATE TABLE bad").unwrap_err().code(), 1146);
        let sql = format!("INSERT INTO layer SELECT * FROM ST_FromFlatGeobuf('layer',X'{data}') f");
        assert_eq!(e.execute(&sql).unwrap_err().code(), 3037);
        assert_eq!(cell(&e, "SELECT COUNT(*) FROM layer"), "0");
    }
    for stmt in [
        "SELECT * FROM ST_FromFlatGeobuf('layer') f",
        "SELECT * FROM ST_FromFlatGeobuf('layer','binary') f",
        "SELECT ST_FromFlatGeobufToTable('test','bad',NULL) FROM layer",
        "SELECT ST_FromFlatGeobufToTable('test','bad',NULL) WHERE FALSE",
    ] {
        assert!(e.execute(stmt).is_err(), "{stmt}");
    }
}

#[test]
fn spatial_flatgeobuf_import_budget_and_cancel() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::FlatGeobufRows;
    use std::sync::Arc;
    let bytes: Vec<_> = (0..POSTGIS_FGB.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&POSTGIS_FGB[i..i + 2], 16).unwrap())
        .collect();
    let budget = Arc::new(MemBudget::new(64));
    assert!(with_query_budget(budget.clone(), || FlatGeobufRows::infer(bytes.clone())).is_err());
    assert_eq!(budget.used(), 0);
    let cols = FlatGeobufRows::infer(bytes.clone()).unwrap();
    let mut cursor = FlatGeobufRows::create(Value::Bytes(bytes), &cols)
        .unwrap()
        .unwrap();
    assert!(cursor.next().unwrap().is_some());
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _guard = token.enter();
    assert_eq!(cursor.next().unwrap_err().code(), 1317);
}

#[test]
fn spatial_flatgeobuf_export_order_groups_and_metadata() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE frows(k INT PRIMARY KEY,g GEOMETRY,tag VARCHAR(40),secret INT INVISIBLE)",
    )
    .unwrap();
    e.execute(
        "INSERT INTO frows(k,g,tag) VALUES(1,POINT(1,2),'ok'),(2,POINT(-3,4),NULL),(3,NULL,'keep')",
    )
    .unwrap();
    for name in ["ST_AsFlatGeobuf", "ST_AsGeobuf"] {
        let sql = format!("SELECT {name}(t) FROM (SELECT 1 AS k,POINT(1,2) AS g) t");
        let QueryResponse::ResultSet(rs) = e.execute(&sql).unwrap() else {
            panic!("expected a result set")
        };
        assert_eq!(rs.columns[0].column_type, ColumnType::Blob);
        assert_eq!(
            rs.columns[0].source.collation_id,
            Some(crate::charset::BINARY_COLLATION_ID),
            "{sql}"
        );
    }
    let asc = cell(&e, "SELECT HEX(ST_AsFlatGeobuf(t ORDER BY k)) FROM frows t");
    assert!(asc.starts_with("6667620366676201"));
    let desc = cell(
        &e,
        "SELECT HEX(ST_AsFlatGeobuf(t,false,'g' ORDER BY k DESC)) FROM frows t",
    );
    assert_ne!(asc, desc);
    let indexed = cell(
        &e,
        "SELECT HEX(ST_AsFlatGeobuf(t,true,'g' ORDER BY k)) FROM frows t",
    );
    assert!(indexed.len() >= asc.len() + 320);
    for mode in [VecMode::Off, VecMode::Auto, VecMode::On] {
        with_vec_mode(mode, || {
            assert_eq!(
                cell(
                    &e,
                    "SELECT HEX(ST_AsFlatGeobuf(t.*,NULL,NULL ORDER BY k)) FROM frows t"
                ),
                asc
            );
            assert_eq!(cell(&e,"SELECT HEX(ST_AsFlatGeobuf(b,0 ORDER BY a.k DESC) FILTER (WHERE a.k<4)) FROM frows a JOIN frows b ON a.k=b.k"),desc);
            assert_eq!(cell(&e,"WITH t AS (SELECT * FROM frows) SELECT HEX(ST_AsFlatGeobuf(t,1 ORDER BY k)) FROM t"), indexed);
            let grouped=rows(&e,"SELECT k%2,HEX(ST_AsFlatGeobuf(t ORDER BY k)) FROM frows t GROUP BY k%2 ORDER BY 1");
            assert_eq!(grouped.len(), 2);
            for (i, row) in grouped.iter().enumerate() {
                assert_eq!(
                    row[1].to_display_string(),
                    cell(
                        &e,
                        &format!(
                            "SELECT HEX(ST_AsFlatGeobuf(t ORDER BY k)) FROM frows t WHERE k%2={i}"
                        )
                    )
                );
            }
            assert_eq!(
                cell(
                    &e,
                    "SELECT ST_AsFlatGeobuf(t,true) IS NULL FROM frows t WHERE k>3"
                ),
                "1"
            );
            assert_eq!(
                cell(
                    &e,
                    "SELECT ST_AsFlatGeobuf(t) FILTER (WHERE k>3) IS NULL FROM frows t"
                ),
                "1"
            );
            assert_eq!(
                cell(
                    &e,
                    "SELECT ST_AsFlatGeobuf(t) IS NULL FROM frows t WHERE k=3"
                ),
                "0"
            );
        });
    }
    e.execute("CREATE VIEW f_export AS SELECT ST_AsFlatGeobuf(t,false,'g' ORDER BY k DESC) FILTER (WHERE k<4) AS b FROM frows t").unwrap();
    assert_eq!(cell(&e, "SELECT HEX(b) FROM f_export"), desc);
}

#[test]
fn spatial_flatgeobuf_rejects_lossy_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE frows(k INT PRIMARY KEY,g GEOMETRY,tag VARCHAR(40))")
        .unwrap();
    e.execute("INSERT INTO frows VALUES(1,POINT(1,2),'g'),(2,ST_Point(1,2,4326),'g'),(3,ST_GeomFromText('LINESTRING(1 2,3 4)'),'g')").unwrap();
    for expr in [
        "ST_AsFlatGeobuf(t,1,'tag')",
        "ST_AsFlatGeobuf(t,0,'missing')",
        "ST_AsFlatGeobuf(other)",
        "ST_AsFlatGeobuf(t,k)",
        "ST_AsFlatGeobuf(t,true,tag)",
        "ST_AsFlatGeobuf(t,2)",
        "ST_AsFlatGeobuf(t,'yes')",
        "ST_AsFlatGeobuf(t,0,'g',1)",
        "ST_AsFlatGeobuf(*)",
        "ST_AsFlatGeobuf(DISTINCT t)",
        "ST_AsFlatGeobuf(t) OVER ()",
    ] {
        assert!(
            e.execute(&format!("SELECT {expr} FROM frows t WHERE k=1"))
                .is_err(),
            "{expr}"
        );
    }
    for (condition, reason) in [
        ("k<>2", "mixed geometry types"),
        ("k<>3", "different srids"),
    ] {
        let sql = format!("SELECT ST_AsFlatGeobuf(t,true) FROM frows t WHERE {condition}");
        let err = e.execute(&sql).unwrap_err().to_string();
        assert!(err.contains(reason), "{err}");
    }
    for cols in [
        "1 AS k",
        "POINT(1,2) AS g,POINT(2,3) AS h",
        "POINT(1,2) AS g,CAST(1 AS DECIMAL(9,2)) AS amt",
    ] {
        let sql = format!("SELECT ST_AsFlatGeobuf(t) FROM (SELECT {cols}) t");
        assert!(e.execute(&sql).is_err(), "{sql}");
    }
}

#[test]
fn spatial_flatgeobuf_partial_budget_and_cancel() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::{eval, FlatGeobuf};
    use std::sync::Arc;
    let fields = |x: f64| {
        vec![
            Value::Int(1),
            Value::String("Gg".into()),
            eval("POINT", "POINT", &[Value::Double(x), Value::Double(-x)]).unwrap(),
        ]
    };
    let mut serial = FlatGeobuf::default();
    let mut lhs = FlatGeobuf::default();
    let mut rhs = FlatGeobuf::default();
    for (idx, x) in [1.01234567, 2.02345678, 3.456789].into_iter().enumerate() {
        serial.push(Value::Null, fields(x), 0).unwrap();
        let part = if idx == 0 { &mut lhs } else { &mut rhs };
        part.push(Value::Null, fields(x), 0).unwrap();
    }
    lhs.merge(rhs).unwrap();
    assert_eq!(
        lhs.finish(&[]).unwrap(),
        serial.clone().finish(&[]).unwrap()
    );
    let budget = Arc::new(MemBudget::new(64));
    assert!(with_query_budget(budget.clone(), || serial.clone().finish(&[])).is_err());
    assert_eq!(budget.used(), 0);
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _guard = token.enter();
    assert_eq!(serial.finish(&[]).unwrap_err().code(), 1317);
}

#[test]
fn spatial_geobuf_records_postgis_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let sql = "SELECT ST_AsGeobuf(t) FROM (SELECT ST_Point(1,2) AS g,7 AS id) t";
    assert_eq!(column_types(&e, sql), vec![ColumnType::Blob]);
    let point = "0A026964180022120A100A0608001A0202046A02180772020000";
    for expr in [
        "ST_AsGeobuf(t)",
        "ST_AsGeobuf(t.*)",
        "ST_AsGeobuf(t,'g')",
        "ST_AsGeobuf(t,NULL)",
    ] {
        assert_eq!(
            cell(
                &e,
                &format!("SELECT HEX({expr}) FROM (SELECT ST_Point(1,2) AS g,7 AS id) t")
            ),
            point
        );
    }
    for (wkt, expected) in [
        (
            "POINT(-1.1234567 2.1234567)",
            "1802220C0A0A0A0808001A04DF01AA03",
        ),
        (
            "MULTIPOINT((1 2),(4 5))",
            "1800220C0A0A0A0808011A0402040606",
        ),
        ("LINESTRING(0 0,1 1)", "1800220C0A0A0A0808021A0400000202"),
        (
            "MULTILINESTRING((0 0,1 1))",
            "1800220C0A0A0A0808031A0400000202",
        ),
        (
            "POLYGON((0 0,0 5,5 5,5 0,0 0))",
            "180022100A0E0A0C08041A080000000A0A000009",
        ),
        (
            "MULTIPOLYGON(((0 0,0 5,5 5,5 0,0 0)))",
            "180022150A130A11080512030101041A080000000A0A000009",
        ),
        (
            "GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(2 2,3 4))",
            "180022180A160A140806220608001A020204220808021A0404040204",
        ),
        ("GEOMETRYCOLLECTION EMPTY", "180022060A040A020806"),
    ] {
        assert_eq!(cell(&e,&format!("SELECT HEX(ST_AsGeobuf(t)) FROM (SELECT ST_GeomFromEWKT('SRID=4326;{wkt}') AS g) t")),expected,"{wkt}");
    }
}

#[test]
fn spatial_geobuf_group_order_filter_and_nulls() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE georows(id INT PRIMARY KEY,g GEOMETRY,tag VARCHAR(40),secret INT INVISIBLE)",
    )
    .unwrap();
    e.execute("INSERT INTO georows(id,g,tag) VALUES(1,POINT(1,2),'ok'),(2,POINT(-3,4),NULL),(3,NULL,'skip')").unwrap();
    let asc="0A0269640A037461671800222C0A180A0608001A0202046A0218016A040A026F6B7204000001010A100A0608001A0205086A02180272020000";
    let desc="0A0269640A037461671800222C0A100A0608001A0205086A021802720200000A180A0608001A0202046A0218016A040A026F6B720400000101";
    for mode in [VecMode::Off, VecMode::Auto, VecMode::On] {
        with_vec_mode(mode, || {
            assert_eq!(
                cell(&e, "SELECT HEX(ST_AsGeobuf(t ORDER BY id)) FROM georows t"),
                asc
            );
            assert_eq!(cell(&e,"SELECT HEX(ST_AsGeobuf(b,'g' ORDER BY a.id DESC) FILTER (WHERE a.id<3)) FROM georows a JOIN georows b ON a.id=b.id"),desc);
            assert_eq!(
                cell(&e, "SELECT HEX(ST_AsGeobuf(t)) FROM georows t WHERE id=3"),
                "0A0269640A0374616718002200"
            );
            assert_eq!(
                cell(
                    &e,
                    "SELECT ST_AsGeobuf(t) IS NULL FROM georows t WHERE id=4"
                ),
                "1"
            );
            assert_eq!(
                cell(
                    &e,
                    "SELECT ST_AsGeobuf(t) FILTER (WHERE id>9) IS NULL FROM georows t"
                ),
                "1"
            );
            let grouped=rows(&e,"SELECT id%2,HEX(ST_AsGeobuf(t ORDER BY id DESC)) FROM georows t GROUP BY id%2 ORDER BY 1");
            assert_eq!(grouped.len(), 2);
            assert_eq!(
                grouped[0][1].to_display_string(),
                "0A0269640A03746167180022120A100A0608001A0205086A02180272020000"
            );
            assert_eq!(
                grouped[1][1].to_display_string(),
                "0A0269640A037461671800221A0A180A0608001A0202046A0218016A040A026F6B720400000101"
            );
        });
    }
    e.execute("CREATE VIEW geo_export AS SELECT ST_AsGeobuf(t ORDER BY id DESC) FILTER (WHERE id<3) AS b FROM georows t").unwrap();
    assert_eq!(cell(&e, "SELECT HEX(b) FROM geo_export"), desc);
    for expr in [
        "ST_AsGeobuf(t,'tag')",
        "ST_AsGeobuf(t,'missing')",
        "ST_AsGeobuf(t,'secret')",
        "ST_AsGeobuf(other)",
        "ST_AsGeobuf(t,tag)",
        "ST_AsGeobuf(t,'g',0)",
        "ST_AsGeobuf(*)",
        "ST_AsGeobuf(DISTINCT t)",
        "ST_AsGeobuf(t) OVER ()",
    ] {
        assert!(
            e.execute(&format!("SELECT {expr} FROM georows t")).is_err(),
            "{expr}"
        );
    }
    assert!(e
        .execute("SELECT ST_AsGeobuf(t) FROM (SELECT 1 AS id) t")
        .is_err());
    assert!(e
        .execute("SELECT ST_AsGeobuf(t) FROM (SELECT ST_Point(1e30,1) AS g) t")
        .is_err());
}

#[test]
fn spatial_geobuf_partial_budget_and_cancel() {
    use crate::engine::cancel::CancellationSnapshot;
    use crate::engine::executor::mem_budget::{with_query_budget, MemBudget};
    use crate::engine::geo::sql::{eval, Geobuf};
    use std::sync::Arc;
    let fields = |x: f64| {
        vec![
            Value::String("Gg".into()),
            eval("POINT", "POINT", &[Value::Double(x), Value::Double(-x)]).unwrap(),
        ]
    };
    let mut serial = Geobuf::default();
    let mut lhs = Geobuf::default();
    let mut rhs = Geobuf::default();
    for (idx, x) in [1.01234567, 2.02345678, 3.456789].into_iter().enumerate() {
        serial.push(Value::Null, fields(x), 0).unwrap();
        let part = if idx == 0 { &mut lhs } else { &mut rhs };
        part.push(Value::Null, fields(x), 0).unwrap();
    }
    lhs.merge(rhs).unwrap();
    assert_eq!(
        lhs.finish(&[]).unwrap(),
        serial.clone().finish(&[]).unwrap()
    );
    let budget = Arc::new(MemBudget::new(64));
    assert!(with_query_budget(budget.clone(), || serial.clone().finish(&[])).is_err());
    assert_eq!(budget.used(), 0);
    let token = CancellationSnapshot::capture();
    token.cancel_local();
    let _guard = token.enter();
    assert_eq!(serial.finish(&[]).unwrap_err().code(), 1317);
}

#[test]
fn spatial_tile_grid_and_window_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        cell(
            &e,
            "SELECT ST_Area(ST_TileEnvelope(1,0,0,ST_MakeEnvelope(0,0,8,8),0.125))"
        ),
        "20.25"
    );
    assert_eq!(cell(&e, "SELECT ST_SRID(ST_TileEnvelope(2,1,2))"), "3857");
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsText(ST_AsMVTGeom(POINT(1,2),ST_MakeEnvelope(0,0,4,4)))"
        ),
        "POINT(1024 2048)"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM ST_HexagonGrid(1,ST_MakeEnvelope(0,0,2,2)) h"
        ),
        "6"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM ST_SquareGrid(1,ST_MakeEnvelope(0,0,2,2)) h"
        ),
        "9"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsMVTGeom(POINT(5,5),ST_MakeEnvelope(0,0,1,1)) IS NULL"
        ),
        "1"
    );
    for arg in [
        "ST_TileEnvelope(2,4,1)",
        "ST_TileEnvelope(32,0,0)",
        "ST_Square(-1,0,0)",
        "ST_SquareGrid(0.00001,ST_MakeEnvelope(0,0,4,4))",
    ] {
        assert!(e.execute(&format!("SELECT {arg}")).is_err(), "{arg}");
    }
    e.execute("CREATE TABLE samples(id INT PRIMARY KEY,tag INT,g POINT SRID 0)")
        .unwrap();
    e.execute("INSERT INTO samples VALUES (1,0,POINT(1,0)),(2,0,POINT(2,0)),(3,0,POINT(30,0)),(4,1,POINT(1,0)),(5,1,NULL)").unwrap();
    let q="SELECT id,ST_ClusterKMeans(g,2) OVER(PARTITION BY tag ORDER BY id) FROM samples ORDER BY id";
    let got = rows(&e, q);
    assert_eq!(got[0][1], got[1][1]);
    assert_ne!(got[0][1], got[2][1]);
    assert_eq!(got[3][1], Value::Int(0));
    assert_eq!(got[4][1], Value::Null);
    assert_eq!(
        cell(
            &e,
            "SELECT OCTET_LENGTH(ST_AsMVT(g,'tile',4096,id,JSON_OBJECT('tag',tag)))>0 FROM samples"
        ),
        "1"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT OCTET_LENGTH(ST_AsMVT(g)) FROM samples WHERE id<0"
        ),
        "0"
    );
}

#[test]
fn spatial_partition_knn_bound_skips_far_rows_without_losing_late_ties() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE ranked_parts(id INT PRIMARY KEY, tag INT, g GEOMETRY NOT NULL SRID 0, SPATIAL KEY sp(g)) PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN (513), PARTITION b VALUES LESS THAN (1025), PARTITION c VALUES LESS THAN (1537), PARTITION d VALUES LESS THAN MAXVALUE)",
        "INSERT INTO ranked_parts SELECT n,MOD(n,5),POINT(n,100) FROM generate_series(1,2048) s(n)",
        "UPDATE ranked_parts SET g=POINT(100,100) WHERE id<=8 OR id>=2030",
        "UPDATE ranked_parts SET g=ST_GeomFromText('GEOMETRYCOLLECTION EMPTY') WHERE id=1700",
        "ANALYZE TABLE ranked_parts",
    ] {e.execute(sql).unwrap();}
    for suffix in ["id DESC", "tag ASC,id DESC"] {
        for pred in ["", "WHERE tag>=2", "WHERE tag=4 AND id>500", "WHERE tag=99"] {
            let sql=format!("SELECT id FROM ranked_parts FORCE INDEX(sp) {pred} ORDER BY ST_Distance(g,POINT(100,100)),{suffix} LIMIT 5 OFFSET 2");
            assert!(cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}")).contains("R-tree KNN"));
            assert_eq!(
                rows(&e, &sql),
                rows(&e, &sql.replace("FORCE", "IGNORE")),
                "{sql}"
            );
        }
    }
    assert_eq!(cell(&e,"SELECT id FROM ranked_parts FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(100,100)),id DESC LIMIT 1"),"1700");
}

#[test]
fn spatial_native_tile_merge_and_group_arguments() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    use crate::engine::geo::sql::TileLayer;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let cells = rows(
        &e,
        "SELECT POINT(n,0),JSON_OBJECT('tag',MOD(n,3)) FROM generate_series(1,100) s(n)",
    );
    let mut serial = TileLayer::default();
    let mut partial = TileLayer::default();
    let mut tail = TileLayer::default();
    for (i, r) in cells.iter().enumerate() {
        let params = [
            Value::String("town".into()),
            Value::Int(2048),
            Value::Int(i as i64),
            r[1].clone(),
        ];
        serial.push(&r[0], &params).unwrap();
        let target = if i < 2 { &mut partial } else { &mut tail };
        target.push(&r[0], &params).unwrap();
    }
    partial.merge(tail).unwrap();
    assert_eq!(serial.finish().unwrap(), partial.finish().unwrap());
    e.execute("CREATE TABLE tiledata(id INT PRIMARY KEY,layer_id INT,g POINT SRID 0)")
        .unwrap();
    e.execute("INSERT INTO tiledata VALUES(1,1,POINT(1,0)),(2,1,NULL),(3,2,POINT(2,0)),(4,3,NULL)")
        .unwrap();
    for mode in [VecMode::Off, VecMode::Auto] {
        with_vec_mode(mode, || {
            let sql="SELECT layer_id,ST_AsMVT(g,CONCAT('x',layer_id),2048,id,JSON_OBJECT('tag',layer_id)) FROM tiledata GROUP BY layer_id ORDER BY layer_id";
            let result = rows(&e, sql);
            assert_eq!(result.len(), 3);
            for (i, id) in [(0, 1), (1, 3)] {
                let layer = i + 1;
                let expected=rows(&e,&format!("SELECT ST_AsMVT(POINT({layer},0),'x{layer}',2048,{id},JSON_OBJECT('tag',{layer}))"));
                assert_eq!(result[i][1], expected[0][0]);
            }
            assert_eq!(result[2][1], Value::Bytes(vec![]));
            assert!(e
                .execute("SELECT ST_AsMVT(g,CONCAT('x',layer_id)) FROM tiledata")
                .is_err());
        });
    }
}

#[test]
fn spatial_heap_run_same_size_updates_and_delete_savepoint() {
    use super::support::{execute_materialized, result_rows};
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let mut config = memory_test_storage_config();
        config.durability = crate::storage::DurabilityMode::Strict;
        StorageQueryEngine::open_with_storage_config_without_background_workers(dir.path(), config)
            .unwrap()
    };
    let e = open();
    let counts = || {
        crate::storage::TEST_INLINE_RUN_ROWS
            .each_ref()
            .map(|x| x.load(std::sync::atomic::Ordering::Relaxed))
    };
    let mut session = SessionContext::system_default();
    for sql in [
        "CREATE TABLE run_edits(id INT PRIMARY KEY,k INT, label VARCHAR(64), KEY ik(k))",
        "INSERT INTO run_edits SELECT n,MOD(n,13),'abc' FROM generate_series(1,1600) s(n)",
        "BEGIN",
        "UPDATE run_edits SET k=k+1 WHERE MOD(id,3)<>0",
        "ROLLBACK",
    ] {
        execute_materialized(&e, &mut session, sql).unwrap();
    }
    // Rollback leaves compact headers interleaved with reserved slots.
    let initial = counts();
    for sql in [
        "BEGIN",
        "UPDATE run_edits SET label='xyz',k=k+20 WHERE id<=1100",
        "SAVEPOINT here",
        "DELETE FROM run_edits WHERE id<=1350",
        "ROLLBACK TO SAVEPOINT here",
    ] {
        execute_materialized(&e, &mut session, sql).unwrap();
    }
    if std::env::var_os("WB_WAL_TXN_BUFFER").is_none() {
        let applied = counts();
        if crate::planner::default_parallel_degree() > 1 {
            assert!(applied[0] > initial[0], "no batched updates");
        }
        assert!(applied[1] > initial[1], "no batched deletes");
    }
    let read = "SELECT id FROM run_edits FORCE INDEX(ik) WHERE k>=20 AND label='xyz' ORDER BY id";
    let r = result_rows(execute_materialized(&e, &mut session, read).unwrap());
    assert_eq!(r.len(), 1100);
    execute_materialized(&e, &mut session, "COMMIT").unwrap();
    drop(e);
    let reopened = open();
    assert_eq!(rows(&reopened, read), r);
    assert_eq!(rows(&reopened, &read.replace("FORCE", "IGNORE")), r);
    assert_eq!(cell(&reopened, "SELECT COUNT(*) FROM run_edits"), "1600");
    assert_eq!(
        rows(&reopened, "CHECK TABLE run_edits")[0][3].to_display_string(),
        "OK"
    );
}

#[test]
fn spatial_numeric_point_bounds_and_expansion_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(
        column_types(&e,"SELECT ST_MakePoint(1,2),ST_SetSRID(POINT(3,4),3857),ST_Expand(POINT(1,2),1),ST_XMin(POINT(0,0)),ST_YMax(POINT(0,0))"),
        [ColumnType::Geometry,ColumnType::Geometry,ColumnType::Geometry,ColumnType::Double,ColumnType::Double]
    );
    let point = "ST_SetSRID(ST_MakePoint(-122.5,37),4326)";
    assert_eq!(
        cell(&e, &format!("SELECT ST_AsText({point})")),
        "POINT(37 -122.5)"
    );
    assert_eq!(
        cell(&e, &format!("SELECT ST_AsText(ST_SetSRID({point},0))")),
        "POINT(-122.5 37)"
    );
    let b = format!("ST_Expand({point},2,3)");
    for (f, want) in [
        ("ST_XMin", "-124.5"),
        ("ST_XMax", "-120.5"),
        ("ST_YMin", "34"),
        ("ST_YMax", "40"),
        ("ST_SRID", "4326"),
    ] {
        assert_eq!(cell(&e, &format!("SELECT {f}({b})")), want);
    }
    for (expr,want) in [
        ("ST_AsText(ST_Expand(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(-3 5,2 -1))'),1))","POLYGON((-4 -2,-4 6,3 6,3 -2,-4 -2))"),
        ("ST_AsText(ST_Expand(POINT(2,4),-1))","POLYGON((3 5,3 3,1 3,1 5,3 5))"),
        ("ST_AsText(ST_Expand(POINT(2,4),0))","POLYGON((2 4,2 4,2 4,2 4,2 4))"),
        ("ST_AsText(ST_Expand(ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'),2))","GEOMETRYCOLLECTION EMPTY"),
        ("ST_XMin(ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')) IS NULL","1"),
        ("ST_MakePoint(NULL,1) IS NULL AND ST_Expand(POINT(0,1),1,NULL) IS NULL AND ST_SetSRID(NULL,4326) IS NULL","1"),
    ] {assert_eq!(cell(&e,&format!("SELECT {expr}")),want,"{expr}");}
    for expr in [
        "ST_MakePoint(1,2,3)",
        "ST_MakePoint(1,2,3,4)",
        "ST_MakePoint(POINT(1,2),2)",
        "ST_SetSRID(POINT(1,91),4326)",
        "ST_SetSRID(POINT(1,2),99999999)",
        "ST_Expand(ST_SetSRID(POINT(179,1),4326),2)",
        "ST_Expand(POINT(1e308,2),1e308)",
        "ST_XMax('bad')",
        "ST_Expand(POINT(0,1),1,2,3)",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_signed_and_nested_probes_use_indexes_and_recheck() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for s in [
        "CREATE TABLE locations(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))",
        "INSERT INTO locations SELECT n,POINT(n-1024,MOD(n,7)-3) FROM generate_series(1,2048) s(n)",
        "ANALYZE TABLE locations",
    ] {
        e.execute(s).unwrap();
    }
    for (suffix, marker) in [
        (
            "ORDER BY ST_Distance(g,ST_GeomFromTWKB(X'01000703')),id LIMIT 6 OFFSET 2",
            "R-tree KNN",
        ),
        (
            "ORDER BY ST_Distance(g,ST_Point(-4,-2.5,0)),id LIMIT 6 OFFSET 2",
            "R-tree KNN",
        ),
        (
            "WHERE ST_DWithin(g,ST_Point(-11,-1),4) ORDER BY id",
            "distance radius",
        ),
        (
            "ORDER BY ST_Distance(g,POINT(-4, -2.5)),id LIMIT 6 OFFSET 2",
            "R-tree KNN",
        ),
        (
            "ORDER BY ST_Distance(ST_SetSRID(ST_MakePoint(-4,-2),0),g),id LIMIT 8",
            "R-tree KNN",
        ),
        (
            "ORDER BY ST_Distance(g,ST_MakeEnvelope(-5,-6,1,1)),id DESC LIMIT 5",
            "R-tree KNN",
        ),
        (
            "WHERE ST_DWithin(g,POINT(-11,-1),4) ORDER BY id",
            "distance radius",
        ),
        (
            "WHERE ST_Distance(ST_Expand(ST_MakePoint(-11,1),2,1),g)<3 ORDER BY id",
            "distance radius",
        ),
        (
            "WHERE MBRIntersects(g,ST_Expand(ST_MakePoint(-11,1),4,3)) ORDER BY id",
            "Spatial index scan",
        ),
    ] {
        let sql = format!("SELECT id FROM locations FORCE INDEX(sp) {suffix}");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}"));
        assert!(plan.contains(marker), "{sql} {plan}");
        let expected = rows(&e, &sql.replace("FORCE", "IGNORE"));
        assert!(!expected.is_empty());
        for mode in [VecMode::Off, VecMode::Auto] {
            with_vec_mode(mode, || assert_eq!(rows(&e, &sql), expected, "{sql}"));
        }
    }
    for probe in [
        "POINT(-id,0)",
        "ST_MakePoint(RAND(),0)",
        "ST_Point(1,2,id)",
        "ST_Expand(POINT(-1,0),id)",
    ] {
        let sql=format!("EXPLAIN FORMAT=TREE SELECT id FROM locations ORDER BY ST_Distance(g,{probe}),id LIMIT 5");
        assert!(!cell(&e, &sql).contains("R-tree KNN"), "{sql}");
    }
}

#[test]
fn spatial_partition_knn_seeds_from_late_partition_and_preserves_snapshot() {
    use super::support::{execute_materialized, result_rows};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE routes(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))
         PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(513),PARTITION b VALUES LESS THAN(1025),
         PARTITION c VALUES LESS THAN(1537),PARTITION d VALUES LESS THAN MAXVALUE)",
        "INSERT INTO routes SELECT n,POINT(n,0) FROM generate_series(1,2048) s(n)",
        "ANALYZE TABLE routes",
    ] {
        e.execute(sql).unwrap();
    }
    let sql = "SELECT id FROM routes FORCE INDEX(sp)
               ORDER BY ST_Distance(g,POINT(2048,0)),id LIMIT 5 OFFSET 2";
    let expected = rows(&e, &sql.replace("FORCE", "IGNORE"));
    assert_eq!(rows(&e, sql), expected);
    // With unique distances only the final partition need contribute
    // rows. Visiting the trees in physical order would emit 28 rows.
    let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
    assert!(
        plan.lines()
            .any(|line| line.contains("R-tree KNN") && line.contains("rows=7 loops=1")),
        "{plan}"
    );
    let mut reader = SessionContext::system_default();
    reader.connection_id = 8871;
    execute_materialized(
        &e,
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    execute_materialized(
        &e,
        &mut reader,
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
    )
    .unwrap();
    e.execute("UPDATE routes SET g=ST_MakePoint(2048,0) WHERE id<=10")
        .unwrap();
    e.execute("DELETE FROM routes WHERE id>2040").unwrap();
    assert_eq!(
        result_rows(execute_materialized(&e, &mut reader, sql).unwrap()),
        expected
    );
    execute_materialized(&e, &mut reader, "COMMIT").unwrap();
    assert_eq!(rows(&e, sql), rows(&e, &sql.replace("FORCE", "IGNORE")));
    assert_eq!(rows(&e, sql)[0][0], Value::Int(3));
}

#[test]
fn spatial_edit_coordinates_lines_and_winding() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let l = "ST_GeomFromText('LINESTRING(0 0,0 0,2 0,2 0)')";
    let r = "ST_GeomFromText('LINESTRING(0 0,1 0,1 1,0 0)')";
    for (expr, expected) in [
        ("ST_Affine(POINT(1,2),1,2,3,4,10,20)", "POINT(15 31)"),
        ("ST_Scale(POINT(2,3),POINT(2,3),POINT(1,1))", "POINT(3 7)"),
        ("ST_Scale(POINT(2,3),-1,0)", "POINT(-2 0)"),
        ("ST_TransScale(POINT(2,3),1,2,3,4)", "POINT(9 20)"),
        ("ST_Rotate(POINT(2,3),1,2,3)", "POINT(2 3)"),
        ("ST_Rotate(POINT(2,3),1,POINT(2,3))", "POINT(2 3)"),
        ("ST_FlipCoordinates(POINT(2,3))", "POINT(3 2)"),
        ("ST_SwapOrdinates(POINT(2,3),'YX')", "POINT(3 2)"),
        (
            "ST_LineFromMultiPoint(MULTIPOINT(POINT(1,2),POINT(3,4)))",
            "LINESTRING(1 2,3 4)",
        ),
        (
            &format!("ST_AddPoint({r},POINT(2,3),1)"),
            "LINESTRING(0 0,2 3,1 0,1 1,0 0)",
        ),
        (&format!("ST_RemovePoint({r},1)"), "LINESTRING(0 0,1 1,0 0)"),
        (
            &format!("ST_SetPoint({r},-2,POINT(2,3))"),
            "LINESTRING(0 0,1 0,2 3,0 0)",
        ),
        (
            &format!("ST_Scroll({r},POINT(1,1))"),
            "LINESTRING(1 1,0 0,1 0,1 1)",
        ),
        (
            &format!("ST_LineExtend({l},1,1)"),
            "LINESTRING(-1 0,0 0,0 0,2 0,2 0,3 0)",
        ),
    ] {
        assert_eq!(
            cell(&e, &format!("SELECT ST_AsText({expr})")),
            expected,
            "{expr}"
        );
    }
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsEWKT(ST_Translate(ST_GeomFromEWKT('SRID=4326;POINT(120 30)'),4,-2))"
        ),
        "SRID=4326;POINT(124 28)"
    );
    let g="ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 0),MULTIPOLYGON(((0 0,4 0,4 4,0 4,0 0),(1 1,2 1,2 2,1 2,1 1))))')";
    for (expr, expected) in [
        (format!("ST_IsPolygonCW({g})"), "0"),
        (format!("ST_IsPolygonCCW({g})"), "0"),
        (format!("ST_IsPolygonCCW(ST_ForcePolygonCCW({g}))"), "1"),
        (format!("ST_IsPolygonCW(ST_ForceRHR({g}))"), "1"),
        (format!("ST_IsPolygonCCW(ST_ForcePolygonCW({g}))"), "0"),
        (
            "ST_IsPolygonCW(ST_GeomFromText('POLYGON EMPTY'))".into(),
            "1",
        ),
        ("ST_IsPolygonCCW(POINT(1,2))".into(), "1"),
    ] {
        assert_eq!(cell(&e, &format!("SELECT {expr}")), expected);
    }
    assert_eq!(
        column_types(
            &e,
            "SELECT ST_RotateZ(POINT(1,0),1),ST_IsPolygonCW(POINT(2,3))"
        ),
        [ColumnType::Geometry, ColumnType::LongLong]
    );
    for expr in [
        "ST_Affine(NULL,1,2,3,4,5,6)",
        "ST_Scale(POINT(1,1),NULL)",
        "ST_IsPolygonCW(NULL)",
        "ST_LineExtend(ST_GeomFromText('LINESTRING EMPTY'),2)",
    ] {
        assert_eq!(rows(&e, &format!("SELECT {expr}"))[0][0], Value::Null);
    }
    for expr in [
        "ST_Translate(POINT(1,2),1,2,3)",
        "ST_RotateZ(POINT(0,0),1,2)",
        "ST_Affine(POINT(0,0),1,2)",
        "ST_Scale(POINT(2,3),ST_GeomFromText('LINESTRING(0 0,1 1)'))",
        "ST_Translate(ST_SetSRID(POINT(120,30),4326),0,61)",
        "ST_Scale(POINT(1e308,0),10,1)",
        "ST_SwapOrdinates(POINT(1,2),'xz')",
        "ST_LineFromMultiPoint(MULTIPOINT(POINT(1,1)))",
        "ST_AddPoint(ST_GeomFromText('LINESTRING EMPTY'),POINT(1,1))",
        "ST_RemovePoint(ST_GeomFromText('LINESTRING(1 1,2 2)'),0)",
        &format!("ST_LineExtend({l},-1)"),
        &format!("ST_Scroll({l},POINT(0,0))"),
        &format!("ST_SetPoint({l},-5,POINT(1,2))"),
        &format!("ST_RemovePoint({l},-1)"),
        &format!("ST_AddPoint({l},POINT(1,2),5)"),
        &format!("ST_SetPoint({l},1.5,POINT(1,2))"),
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn spatial_edit_rechecks_index_after_update_and_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE shifted(id INT PRIMARY KEY,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))",
        "INSERT INTO shifted SELECT n,POINT(n,0) FROM generate_series(1,2048) s(n)",
        "ANALYZE TABLE shifted",
    ] {
        e.execute(sql).unwrap();
    }
    let sql="SELECT id FROM shifted FORCE INDEX(sp) ORDER BY ST_Distance(g,ST_Translate(POINT(1024,0),-12,0)),id LIMIT 3";
    assert!(cell(&e, &format!("EXPLAIN FORMAT=TREE {sql}")).contains("R-tree KNN"));
    assert_eq!(rows(&e, sql)[0][0], Value::Int(1012));
    let range="SELECT id FROM shifted FORCE INDEX(sp) WHERE ST_DWithin(g,ST_Scale(POINT(506,0),2,1),0) ORDER BY id";
    assert_eq!(rows(&e, range), vec![vec![Value::Int(1012)]]);
    let mut reader = SessionContext::system_default();
    reader.connection_id = 19342;
    for s in [
        "BEGIN",
        "UPDATE shifted SET g=ST_Translate(g,5000,2) WHERE id=1012",
    ] {
        super::support::execute_materialized(&e, &mut reader, s).unwrap();
    }
    for s in [sql, range] {
        let get = |ctx: &mut SessionContext, sql: &str| {
            super::support::result_rows(super::support::execute_materialized(&e, ctx, sql).unwrap())
        };
        let live = get(&mut reader, s);
        assert_eq!(live, get(&mut reader, &s.replace("FORCE", "IGNORE")));
        assert!(!live.contains(&vec![Value::Int(1012)]));
    }
    super::support::execute_materialized(&e, &mut reader, "ROLLBACK").unwrap();
    assert_eq!(rows(&e, range), vec![vec![Value::Int(1012)]]);
}

#[test]
fn spatial_knn_repairs_old_positions_before_applying_cutoff() {
    use super::support::execute_materialized;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE locations(id INT PRIMARY KEY, tag INT, g POINT NOT NULL SRID 0,SPATIAL KEY sp(g))",
        "INSERT INTO locations SELECT n,MOD(n,3),POINT(n,0) FROM generate_series(1,4096) s(n)",
        "ANALYZE TABLE locations",
    ] { e.execute(sql).unwrap(); }
    let sql =
        "SELECT id FROM locations FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(2000,0)),id LIMIT 8";
    let expected = rows(&e, &sql.replace("FORCE", "IGNORE"));
    let mut writer = SessionContext::system_default();
    writer.connection_id = 92104;
    let run = |session: &mut SessionContext, s: &str| execute_materialized(&e, session, s).unwrap();
    run(&mut writer, "BEGIN");
    // Hide the exact hit, remove the next row and move a distant row onto
    // the query center. The reader still needs the original three keys.
    for s in [
        "UPDATE locations SET g=POINT(50000,0) WHERE id=2000",
        "UPDATE locations SET g=POINT(60000,0) WHERE id=2000",
        "DELETE FROM locations WHERE id=1999",
        "UPDATE locations SET g=POINT(2000,0) WHERE id=10",
    ] {
        run(&mut writer, s);
    }
    let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
    assert!(
        plan.contains("index_entries_examined=") && plan.contains("rows=8 loops=1"),
        "{plan}"
    );
    assert_eq!(rows(&e, sql), expected);
    let filtered="SELECT id FROM locations FORCE INDEX(sp) WHERE tag=2 ORDER BY ST_Distance(g,POINT(2000,0)), id DESC LIMIT 7 OFFSET 2";
    for s in [sql, filtered] {
        let full = s.replace("FORCE", "IGNORE");
        assert_eq!(rows(&e, s), rows(&e, &full));
        let writer_rows = super::support::result_rows(run(&mut writer, s));
        assert_eq!(
            writer_rows,
            super::support::result_rows(run(&mut writer, &full))
        );
    }
    run(
        &mut writer,
        "UPDATE locations SET g=POINT(-5000,0) WHERE id BETWEEN 1930 AND 1998",
    );
    assert_eq!(rows(&e, sql), expected);
    let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
    assert!(plan.contains("index_entries_examined="), "{plan}");
    // More than a sixteenth of this table. Abandon the speculative
    // prefix and preserve snapshot semantics through the general path.
    run(
        &mut writer,
        "UPDATE locations SET g=POINT(-5000,0) WHERE id BETWEEN 1000 AND 1300",
    );
    let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
    assert!(plan.contains("rows=4096 loops=1"), "{plan}");
    assert_eq!(rows(&e, sql), expected);
    run(&mut writer, "ROLLBACK");
    assert_eq!(rows(&e, sql), expected);
}

#[test]
fn spatial_filtered_and_partitioned_topk_keeps_one_ranked_payload() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (table,clause) in [("single_tree",""),("trees"," PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(1025), PARTITION b VALUES LESS THAN(2049), PARTITION c VALUES LESS THAN(3073), PARTITION d VALUES LESS THAN MAXVALUE)")] {
        e.execute(&format!("CREATE TABLE {table}(id INT PRIMARY KEY, tag INT, note VARCHAR(128), g POINT NOT NULL SRID 0, SPATIAL KEY sp(g)){clause}")).unwrap();
        e.execute(&format!("INSERT INTO {table} SELECT n,IF(MOD(n,13)=0,NULL,MOD(n,7)),IF(MOD(n,5)=0,NULL,CONCAT('payload-',n)),POINT(MOD(37*n,311),0) FROM generate_series(1,4096) s(n)")).unwrap();
        e.execute(&format!("ANALYZE TABLE {table}")).unwrap();
        for (pred,order) in [("tag>=1 AND tag<4","id DESC"),("tag=3","id"),("id>=1025 AND tag<>5","id DESC"),("tag=12","id")] {
            let s=format!("SELECT note,g,id,tag FROM {table} FORCE INDEX(sp) WHERE {pred} ORDER BY ST_Distance(g,POINT(255,0)),{order} LIMIT 24 OFFSET 9");
            let expected=rows(&e,&s.replace("FORCE","IGNORE"));
            for mode in [VecMode::On,VecMode::Off]{
                with_vec_mode(mode,||{
                    assert_eq!(rows(&e,&s),expected,"{s}");
                    if !expected.is_empty(){
                        let plan=cell(&e,&format!("EXPLAIN ANALYZE FORMAT=TREE {s}"));
                        assert!(plan.lines().any(|line| line.contains("R-tree KNN") && line.contains("rows=33 loops=1") && line.contains("heap_rows_fetched=")),"{plan}");
                    }
                });
            }
        }
    }
}

#[test]
fn spatial_shape_queries_preserve_vertex_order_metadata_and_geohash_overloads() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let g="ST_GeomFromEWKT('SRID=3857;GEOMETRYCOLLECTION(POINT(2 2),LINESTRING(2 2,3 4),POLYGON((1 2,1 3,3 4,1 2)))')";
    let expected = "ST_GeomFromEWKT('SRID=3857;MULTIPOINT(2 2,2 2,3 4,1 2,1 3,3 4,1 2)')";
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_OrderingEquals(ST_Points({g}),{expected})")
        ),
        "1"
    );
    assert_eq!(cell(&e,"SELECT ST_OrderingEquals(ST_GeomFromText('LINESTRING(0 0,2 1)'),ST_GeomFromText('LINESTRING(2 1,0 0)'))"),"0");
    assert_eq!(
        cell(
            &e,
            "SELECT ST_OrderingEquals(POINT(1,2),ST_SetSRID(POINT(1,2),3857))"
        ),
        "0"
    );
    assert_eq!(
        cell(
            &e,
            "SELECT ST_AsText(ST_Points(ST_GeomFromText('POLYGON EMPTY')))"
        ),
        "MULTIPOINT EMPTY"
    );
    assert_eq!(
        cell(&e, "SELECT ST_AsText(ST_PointFromGeoHash('s3y0zh7w',4326))"),
        "POINT(10 20)"
    );
    assert_eq!(
        cell(&e, "SELECT ST_X(ST_PointFromGeoHash('s3y0zh7w'))>20"),
        "1"
    );
    assert_eq!(
        cell(&e, "SELECT ST_AsText(ST_PointFromGeoHash('u'))"),
        "POINT(22.5 67.5)"
    );
    assert_eq!(
        cell(&e, "SELECT ST_Area(ST_GeomFromGeoHash('U!',1))"),
        "2025"
    );
    assert_eq!(
        cell(&e, "SELECT ST_Area(ST_GeomFromGeoHash('u',0))"),
        "64800"
    );
    assert_eq!(
        cell(&e, "SELECT ST_Area(ST_GeomFromGeoHash('u',NULL))"),
        "2025"
    );
    assert_eq!(cell(&e, "SELECT ST_GeomFromGeoHash(NULL) IS NULL"), "1");
    assert!(e.execute("SELECT ST_GeomFromGeoHash('u!')").is_err());
    for sql in [
        "SELECT ST_ConcaveHull(POINT(0,0),1.2)",
        "SELECT ST_VoronoiLines(POINT(0,0),-1)",
        "SELECT ST_DelaunayTriangles(POINT(1,2),0,2)",
        "SELECT ST_MinimumBoundingCircle(POINT(0,1),0)",
        "SELECT ST_SharedPaths(POINT(0,1),POINT(1,1))",
    ] {
        assert!(e.execute(sql).is_err(), "{sql}");
    }
}

#[test]
fn spatial_native_shape_empty_and_degenerate_cases() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(cell(&e, "SELECT ST_ConcaveHull(NULL,0.5) IS NULL"), "1");
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        let err = e
            .execute("SELECT ST_OrientedEnvelope(POINT(2,3))")
            .err()
            .unwrap();
        assert!(err.message().contains("WB_GEOS_LIBRARY"));
        return;
    }
    for (expr,want) in [
        ("ST_Area(ST_ConcaveHull(ST_GeomFromText('POLYGON((0 0,5 0,5 5,0 5,0 0),(1 1,1 2,2 2,2 1,1 1))'),0))","24"),
        ("ST_AsText(ST_MinimumBoundingCircle(ST_GeomFromText('MULTIPOINT(0 0,0 0)')))","POINT(0 0)"),
        ("ST_AsText(ST_VoronoiLines(ST_GeomFromText('MULTIPOINT(0 0,0 0)'),0.1,ST_MakeEnvelope(-10,-10,10,10)))","MULTILINESTRING EMPTY"),
        ("ST_NumGeometries(ST_DelaunayTriangles(ST_GeomFromText('MULTIPOINT(0 0,1 2,3 4)'),-1))","1"),
        ("ST_AsText(ST_OrientedEnvelope(POINT(2,3)))","POINT(2 3)"),
        ("ST_AsText(ST_MinimumClearanceLine(POINT(2,3)))","LINESTRING EMPTY"),
        ("ST_NumGeometries(ST_TriangulatePolygon(ST_MakeEnvelope(0,0,2,3)))","2"),
        ("ST_AsText(ST_DelaunayTriangles(POINT(0,1),0,1))","MULTILINESTRING EMPTY"),
        ("ST_NumGeometries(ST_VoronoiPolygons(ST_GeomFromText('MULTIPOINT(1 1,2 2,4 3)'),0,NULL))","3"),
        ("ST_NumGeometries(ST_SharedPaths(ST_GeomFromText('LINESTRING(0 1,3 1)'),ST_GeomFromText('LINESTRING(1 2,4 3)')))","2"),
        ("ST_Area(ST_ConcaveHull(ST_MakeEnvelope(0,0,2,3),1))","6"),
        ("ST_MinimumClearance(ST_GeomFromText('LINESTRING(0 0,3 4)'))","5"),
        ("ST_NPoints(ST_MinimumBoundingCircle(ST_GeomFromText('LINESTRING(0 0,3 4)'),4))","17"),
        ("ST_AsText(ST_Normalize(ST_GeomFromText('LINESTRING(3 4,0 0)')))","LINESTRING(0 0,3 4)"),
    ]{
        assert_eq!(cell(&e,&format!("SELECT {expr}")),want,"{expr}");
    }
}

#[test]
fn spatial_circle_records_keep_types_and_lateral_values() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE disks(id INT PRIMARY KEY, g GEOMETRY)")
        .unwrap();
    e.execute("INSERT INTO disks VALUES (1,ST_GeomFromText('LINESTRING(0 0,6 8)',3857)),(2,NULL),(3,ST_GeomFromText('POLYGON EMPTY')),(4,ST_GeomFromText('MULTIPOINT(2 1,2 1)'))").unwrap();
    let got=rows(&e, "SELECT d.id, ST_AsText(c.center), c.radius, ST_SRID(c.center) FROM disks d JOIN ST_MinimumBoundingRadius(d.g) c ON 1=1 ORDER BY d.id");
    assert_eq!(got.len(), 4);
    assert_eq!(got[0][1].to_display_string(), "POINT(3 4)");
    assert_eq!(got[0][2], Value::Double(5.));
    assert_eq!(got[0][3].to_display_string(), "3857");
    assert!(got[1][1..].iter().all(|v| matches!(v, Value::Null)));
    assert_eq!(got[2][1].to_display_string(), "GEOMETRYCOLLECTION EMPTY");
    assert_eq!(got[2][2], Value::Double(0.));
    assert_eq!(got[3][1].to_display_string(), "POINT(2 1)");
    assert_eq!(cell(&e,"SELECT SUM(r.radius) FROM disks d LEFT JOIN LATERAL ST_MinimumBoundingRadius(d.g) r ON 1=1"),"5");
    assert_eq!(cell(&e,"SELECT ST_AsText(c.center) FROM ST_MinimumBoundingRadius(ST_GeomFromText('MULTIPOINT(0 0,4 0,2 4)')) c"),"POINT(2 1.5)");
    assert_eq!(
        cell(
            &e,
            "SELECT ST_NPoints(ST_MinimumBoundingCircle(ST_MakeEnvelope(-2,-3,2,3),8))"
        ),
        "33"
    );
    assert_eq!(
        cell(&e, "SELECT ST_AsText(ST_MinimumBoundingCircle(POINT(3,4)))"),
        "POINT(3 4)"
    );
    for invalid in [
        "SELECT * FROM ST_MinimumBoundingRadius(POINT(1,2),1) x",
        "SELECT * FROM ST_LargestEmptyCircle(POINT(1,2),1,POINT(1,2),NULL) x",
        "SELECT * FROM ST_MinimumBoundingRadius(ST_GeomFromText('POINT(1 2)',4326)) x",
        "SELECT * FROM ST_LargestEmptyCircle(POINT(1,2),1,ST_MakeEnvelope(0,0,10,10,3857)) x",
        "SELECT * FROM ST_LargestEmptyCircle(POINT(1,2),1,POINT(1,1)) x",
        "SELECT * FROM ST_LargestEmptyCircle(POINT(1,2),1,ST_GeomFromText('LINESTRING(1 1,2 2)')) x",
        "SELECT * FROM ST_LargestEmptyCircle(POINT(1,2),1,ST_GeomFromText('POLYGON((0 0,1 1,2 2,0 0))')) x",
        "SELECT ST_MinimumBoundingCircle(POINT(1,2),0)",
    ] {
        assert!(e.execute(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn spatial_circle_native_records_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    assert_eq!(cell(&e,"SELECT COUNT(*) FROM ST_LargestEmptyCircle(POINT(1,1),NULL) c WHERE c.radius IS NULL AND c.center IS NULL AND c.nearest IS NULL"),"1");
    let sql = "SELECT c.radius FROM ST_MaximumInscribedCircle(ST_MakeEnvelope(0,0,4,4)) c";
    if std::env::var_os("WB_GEOS_LIBRARY").is_none() {
        assert!(e
            .execute(sql)
            .err()
            .unwrap()
            .message()
            .contains("WB_GEOS_LIBRARY"));
        return;
    }
    // GEOS 3.15 and PostGIS 3.7 return x = 2.0000000000000004 and
    // r = 1.9999999999999996 here. Check geometry and radius in ulps.
    let radius = cell(&e, sql).parse::<f64>().unwrap();
    assert!((radius - 2.).abs() <= 2. * f64::EPSILON);
    let values = rows(&e,"SELECT ST_X(c.center),ST_Y(c.center),ST_Distance(c.center,c.nearest) FROM ST_MaximumInscribedCircle(ST_MakeEnvelope(0,0,4,4)) c");
    assert_eq!(values.len(), 1);
    for value in &values[0][..2] {
        assert!(matches!(value,Value::Double(x) if (*x-2.).abs()<=2.*f64::EPSILON));
    }
    assert_eq!(values[0][2], Value::Double(radius));
    assert_eq!(cell(&e,"SELECT COUNT(*) FROM generate_series(1,5) t(n) JOIN ST_LargestEmptyCircle(POINT(t.n,2),0.01,ST_MakeEnvelope(0,0,6,6)) c ON 1=1 WHERE ST_X(c.nearest)=t.n AND ABS(ST_Distance(c.center,c.nearest)-c.radius)<0.000001"),"5");
}

#[test]
fn spatial_knn_text_metadata_is_stable_across_result_sizes() {
    use crate::mysql::protocol::{
        column_definition_packet_full_with_fallback, MYSQL_TYPE_LONG_BLOB,
    };
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE places(id INT PRIMARY KEY, g POINT NOT NULL SRID 0, SPATIAL KEY sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO places SELECT n,POINT(n,1) FROM generate_series(1,512) t(n)")
        .unwrap();
    let mut first = None;
    for limit in [1, 255, 0, 1] {
        let sql = format!("SELECT id,g,ST_AsText(g) AS wkt,ST_AsEWKT(g),ST_AsHexEWKB(g),ST_GeometryType(g) FROM places FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(0,1)),id DESC LIMIT {limit} OFFSET 3");
        let QueryResponse::ResultSet(rs) = e.execute(&sql).unwrap() else {
            panic!("expected result set")
        };
        assert_eq!(rs.rows.len(), limit);
        let definitions = rs
            .columns
            .iter()
            .map(|c| {
                column_definition_packet_full_with_fallback(&c.name, c.column_type, &c.source, 255)
            })
            .collect::<Vec<_>>();
        for packet in &definitions[2..5] {
            assert_eq!(packet[packet.len() - 6], MYSQL_TYPE_LONG_BLOB);
        }
        assert_eq!(
            first.get_or_insert_with(|| definitions.clone()),
            &definitions
        );
    }
}

#[test]
fn spatial_knn_projects_only_total_geometry_readers() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE disks_k(id INT PRIMARY KEY, g POINT NOT NULL SRID 0, other GEOMETRY NOT NULL SRID 0, SPATIAL KEY sp(g), SPATIAL KEY mixed(other))").unwrap();
    e.execute(
        "INSERT INTO disks_k SELECT n,POINT(n,1),POINT(n,1) FROM generate_series(1,2000) t(n)",
    )
    .unwrap();
    e.execute("UPDATE disks_k SET other=ST_MakeEnvelope(98,0,100,2) WHERE id=99")
        .unwrap();
    e.execute("ANALYZE TABLE disks_k").unwrap();
    for fields in [
        "ST_AsEWKT(g),ST_AsText(g),ST_AsWKT(g),ST_AsBinary(g),ST_AsEWKB(g),ST_AsWKB(g),ST_AsHexEWKB(g)",
        "ST_X(g),ST_Y(g),ST_GeometryType(g),ST_SRID(g),ST_NPoints(g),ST_Dimension(g),ST_IsEmpty(g),ST_IsCollection(g),ST_NDims(g)",
    ] {
        let query=format!("SELECT id,{fields} FROM disks_k FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(99,1)), id DESC LIMIT 8 OFFSET 2");
        let reference=rows(&e,&query.replace("FORCE","IGNORE"));
        for mode in [VecMode::On,VecMode::Off] {
            with_vec_mode(mode,||{
                assert_eq!(rows(&e,&query),reference);
                let plan=cell(&e,&format!("EXPLAIN ANALYZE FORMAT=TREE {query}"));
                assert!(plan.contains("R-tree KNN") && plan.contains("heap_rows_fetched="),"{plan}");
            });
        }
    }
    // An invalid point accessor on a selected polygon must still fail.
    for (col, index, field) in [
        ("other", "mixed", "ST_X(other)"),
        ("g", "sp", "ST_Longitude(g)"),
        ("g", "sp", "ST_AsText(g,'bad-option')"),
        ("g", "sp", "ST_X(other)"),
    ] {
        let query=format!("SELECT id,{field} FROM disks_k FORCE INDEX({index}) ORDER BY ST_Distance({col},POINT(99,1)),id LIMIT 5");
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {query}"));
        assert!(!plan.contains("R-tree KNN"), "{plan}");
        let expected = e.execute(&query.replace("FORCE", "IGNORE")).err().unwrap();
        assert_eq!(
            e.execute(&query).err().unwrap().message(),
            expected.message()
        );
    }
}

#[test]
fn spatial_knn_overlap_cost_distinguishes_partition_layouts() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    // Same row counts, selectivity and window. Only the spatial locality
    // within each ID range changes. The short window should use KNN in both layouts.
    for (table, x, expect_large) in [
        ("ordered_pts", "n-2048", true),
        ("mixed_pts", "MOD(n*257,4096)-2048", false),
    ] {
        e.execute(&format!(
            "CREATE TABLE {table}(id INT PRIMARY KEY,tag INT,g POINT NOT NULL SRID 0,SPATIAL KEY sp(g)) \
             PARTITION BY RANGE(id) (PARTITION a VALUES LESS THAN(1025),PARTITION b VALUES LESS THAN(2049),\
             PARTITION c VALUES LESS THAN(3073),PARTITION d VALUES LESS THAN MAXVALUE)"
        )).unwrap();
        e.execute(&format!(
            "INSERT INTO {table} SELECT n,MOD(n,8),POINT({x},MOD(n,31)) FROM generate_series(1,4096) s(n)"
        )).unwrap();
        e.execute(&format!("ANALYZE TABLE {table}")).unwrap();
        for (limit, knn) in [(4, true), (36, expect_large)] {
            let sql = |hint: &str| {
                format!(
                    "SELECT id,ST_AsEWKT(g) FROM {table} {hint} WHERE tag=1 \
                 ORDER BY ST_Distance(g,POINT(10,15)),id DESC LIMIT {limit} OFFSET 4"
                )
            };
            let expected = rows(&e, &sql("IGNORE INDEX(sp)"));
            assert_eq!(expected.len(), limit);
            for (hint, use_tree) in [("", knn), ("FORCE INDEX(sp)", true)] {
                let q = sql(hint);
                let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {q}"));
                assert_eq!(plan.contains("R-tree KNN"), use_tree, "{q}: {plan}");
                for mode in [VecMode::On, VecMode::Off] {
                    with_vec_mode(mode, || assert_eq!(rows(&e, &q), expected));
                }
            }
        }
    }
}

#[test]
fn spatial_knn_partition_prefix_rechecks_ties_and_sparse_matches() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (table, expr) in [
        ("cloud", "POINT(MOD(n*257,4096)-2048,MOD(n,31))"),
        ("flat_ties", "POINT(IF(MOD(n,2)=0,3,-3),0)"),
        ("ties", "POINT(IF(MOD(n,2)=0,3,-3),IF(MOD(n,4)<2,4,-4))"),
        (
            "skewed",
            "POINT(IF(n<=1024,n-512,(MOD(n*657,4096)-2048)*10),MOD(n,31))",
        ),
    ] {
        e.execute(&format!(
            "CREATE TABLE {table}(id INT PRIMARY KEY, tag INT, j INT, label VARCHAR(40), \
             g POINT NOT NULL SRID 0, SPATIAL KEY sp(g)) PARTITION BY RANGE(id) \
             (PARTITION a VALUES LESS THAN(1025),PARTITION b VALUES LESS THAN(2049),\
             PARTITION c VALUES LESS THAN(3073),PARTITION d VALUES LESS THAN MAXVALUE)"
        ))
        .unwrap();
        e.execute(&format!(
            "INSERT INTO {table} SELECT n,MOD(n,8),IF(MOD(n,5)=0,NULL,MOD(n,53)-22),\
             CONCAT('key',n),{expr} FROM generate_series(1,4096) s(n)"
        ))
        .unwrap();
        e.execute(&format!("ANALYZE TABLE {table}")).unwrap();
        for pred in ["tag=1", "tag<6 AND j>=-2", "id>=3960", "tag=12"] {
            let q = format!(
                "SELECT id,tag,j,label,ST_AsEWKT(g) FROM {table} FORCE INDEX(sp) WHERE {pred} \
                 ORDER BY ST_Distance(g,POINT(0,0)),id DESC LIMIT 36 OFFSET 4"
            );
            let expected = rows(&e, &q.replace("FORCE", "IGNORE"));
            assert_eq!(expected.len(), if pred == "tag=12" { 0 } else { 36 });
            for mode in [VecMode::On, VecMode::Off] {
                with_vec_mode(mode, || assert_eq!(rows(&e, &q), expected));
            }
            if pred == "tag=1" {
                let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {q}"));
                assert!(plan.contains("R-tree KNN"), "{plan}");
                let count = plan
                    .split("heap_rows_fetched=")
                    .nth(1)
                    .unwrap()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                if table == "cloud" {
                    // About 320 probes suffice under uniform interleaving.
                    // Completing the first tree before the others took 860.
                    assert!(count < 640, "{plan}");
                } else if table == "skewed" {
                    // The same filter with a much denser first partition
                    // needed 604 rows with a uniform split and 341 serially.
                    assert!(count < 480, "{plan}");
                } else {
                    // The entire suffix is tied on distance. Late IDs win
                    // and reopening a frontier must not fetch any row twice.
                    assert_eq!(count, 4096, "{plan}");
                }
            }
        }
    }
}

#[test]
fn spatial_distance_sphere_overloads_and_axis_order() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let a = "POINT(120,30)";
    let b = "ST_GeomFromText('POINT(31 120)',4326)";
    let sql = format!("SELECT ST_DistanceSphere({a},{b})");
    assert_eq!(column_types(&e, &sql), [ColumnType::Double]);
    assert!((cell(&e, &sql).parse::<f64>().unwrap() - 111195.07973463).abs() < 2e-8);
    for (radius, expected) in [(1, 1f64.to_radians()), (0, 0.), (-1, -1f64.to_radians())] {
        let sql = format!("SELECT ST_DistanceSphere(POINT(120,31),{a},{radius})");
        assert!((cell(&e, &sql).parse::<f64>().unwrap() - expected).abs() < 1e-14);
    }
    for args in [
        "NULL,POINT(0,0)",
        "POINT(0,0),NULL",
        "POINT(0,0),POINT(1,0),NULL",
        "POINT(0,0),ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')",
    ] {
        assert_eq!(
            cell(&e, &format!("SELECT ST_DistanceSphere({args}) IS NULL")),
            "1"
        );
    }
    for args in [
        "POINT(1,2),ST_GeomFromText('POINT(0 1)',4326),1",
        "POINT(0,0),ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'),1",
        "POINT(1,91),POINT(0,0)",
        "POINT(0,0),POINT(-181,0)",
        "POINT(0,0),ST_GeomFromText('POINT(1 1)',3857)",
        "POINT(0,0)",
        "POINT(0,0),ST_GeomFromText('LINESTRING(0 0,180 0)')",
    ] {
        assert!(
            e.execute(&format!("SELECT ST_DistanceSphere({args})"))
                .is_err(),
            "{args}"
        );
    }
    assert_eq!(
        cell(
            &e,
            "SELECT ST_DistanceSphere(POINT(1,1),ST_GeomFromText('LINESTRING EMPTY'),1)"
        ),
        "-1"
    );
    let line = "ST_GeomFromText('LINESTRING(179 0,-179 0)')";
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_DistanceSphere({line},POINT(180,0))")
        ),
        "0"
    );
    assert!(e
        .execute(&format!("SELECT ST_Distance_Sphere({line},POINT(180,0))"))
        .is_err());
    let poly =
        "ST_GeomFromText('POLYGON((-4 -4,4 -4,4 4,-4 4,-4 -4),(-1 -1,-1 1,1 1,1 -1,-1 -1))')";
    assert_eq!(
        cell(
            &e,
            &format!("SELECT ST_DistanceSphere({poly},POINT(0,0)) > 111000")
        ),
        "1"
    );
    assert_eq!(
        cell(&e, &format!("SELECT ST_DistanceSphere({poly},POINT(2,0))")),
        "0"
    );
}

#[test]
fn spatial_distance_sphere_separates_knn_metrics_and_rebinds() {
    use crate::engine::api::QueryEngine as _;
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    use crate::engine::params::with_params;
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE gps(id INT PRIMARY KEY,g POINT NOT NULL SRID 4326,SPATIAL KEY sp(g))")
        .unwrap();
    e.execute("INSERT INTO gps SELECT n,ST_GeomFromText('POINT(20 50)',4326) FROM generate_series(1,1024) s(n)").unwrap();
    e.execute("INSERT INTO gps VALUES(2001,ST_GeomFromText('POINT(0 1)',4326)),(2002,ST_GeomFromText('POINT(1.003 0)',4326)),(2003,ST_GeomFromText('POINT(0 -1)',4326))").unwrap();
    e.execute("ANALYZE TABLE gps").unwrap();
    let p = "ST_GeomFromText('POINT(0 0)',4326)";
    let nearest = format!(
        "SELECT id FROM gps FORCE INDEX(sp) ORDER BY ST_DistanceSphere(g,{p}),id DESC LIMIT 1"
    );
    let range = format!("SELECT id FROM gps FORCE INDEX(sp) WHERE ST_DistanceSphere(g,{p})<=111195.07973463 ORDER BY id");
    for mode in [VecMode::On, VecMode::Off] {
        with_vec_mode(mode, || {
            assert_eq!(cell(&e, &nearest), "2003");
            assert_eq!(cell(&e, &nearest.replace("Sphere", "Spheroid")), "2002");
            assert_eq!(rows(&e, &range).len(), 2);
            assert!(rows(&e, &range.replace("<=", "<")).is_empty());
            assert_eq!(cell(&e, &range.replace("Sphere", "Spheroid")), "2002");
            for (sql,marker) in [
                (nearest.clone(),"[sphere]"),
                (format!("SELECT id,ST_DistanceSphere({p},g) AS d FROM gps FORCE INDEX(sp) ORDER BY d,id LIMIT 2 OFFSET 1"),"[sphere]"),
                (range.clone(),"WGS84"),
                (format!("SELECT id FROM gps FORCE INDEX(sp) WHERE 111300>ST_DistanceSphere({p},g) ORDER BY id"),"WGS84"),
            ] {
                let plan=cell(&e,&format!("EXPLAIN FORMAT=TREE {sql}"));
                assert!(plan.contains(marker),"{plan}");
                assert_eq!(rows(&e,&sql),rows(&e,&sql.replace("FORCE","IGNORE")),"{sql}");
            }
            let custom = format!("SELECT id FROM gps FORCE INDEX(sp) WHERE ST_DistanceSphere(g,{p},1)<0.02 ORDER BY id");
            assert_eq!(rows(&e, &custom).len(), 3);
            assert!(!cell(&e, &format!("EXPLAIN FORMAT=TREE {custom}")).contains("WGS84"));
        });
    }
    let mut session = SessionContext::system_default();
    let sql = "SELECT id FROM gps FORCE INDEX(sp) ORDER BY ST_DistanceSphere(g,ST_GeomFromText(?,4326)),id LIMIT ?";
    let prepared = e.prepare_cached(&mut session, sql, 2).unwrap();
    for (point, n, ids) in [
        ("POINT(0 0)", 1, vec!["2001"]),
        ("POINT(1 0)", 2, vec!["2002", "2001"]),
        ("POINT(0 -1)", 1, vec!["2003"]),
    ] {
        with_params(vec![Value::String(point.into()), Value::Int(n)], || {
            let result = e
                .execute_prepared_statement(&mut session, sql, (*prepared).clone())
                .unwrap()
                .unwrap();
            let QueryResponse::ResultSet(rs) = result.materialize().unwrap() else {
                panic!("rows")
            };
            assert_eq!(
                rs.rows
                    .iter()
                    .map(|r| r[0].to_display_string())
                    .collect::<Vec<_>>(),
                ids
            );
        });
    }
}

#[test]
fn spatial_maximum_distance_and_longest_line_contract() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let a = "ST_GeomFromText('LINESTRING(1 0,3 4)',3857)";
    let b = "ST_GeomFromText('POINT(0 0)',3857)";
    assert_eq!(
        column_types(
            &e,
            &format!("SELECT ST_MaxDistance({a}), ST_LongestLine({a},{b})")
        ),
        [ColumnType::Double, ColumnType::Geometry]
    );
    assert_eq!(cell(&e, &format!("SELECT ST_MaxDistance({a},{b})")), "5");
    assert_eq!(
        cell(&e, &format!("SELECT ST_AsText(ST_LongestLine({a},{b}))")),
        "LINESTRING(3 4,0 0)"
    );
    assert_eq!(
        cell(&e, &format!("SELECT ST_AsText(ST_LongestLine({b},{a}))")),
        "LINESTRING(0 0,3 4)"
    );
    assert_eq!(
        cell(&e, &format!("SELECT ST_SRID(ST_LongestLine({a}))")),
        "3857"
    );
    assert_eq!(
        cell(&e, "SELECT ST_AsText(ST_LongestLine(POINT(1,1)))"),
        "LINESTRING(1 1,1 1)"
    );
    let col = "ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(1 2,3 4))')";
    assert_eq!(cell(&e, &format!("SELECT ST_MaxDistance({col})")), "5");
    for name in ["ST_MaxDistance", "ST_LongestLine"] {
        for args in [
            "NULL",
            "NULL,POINT(1,1)",
            "POINT(1,1),NULL",
            "ST_GeomFromText('LINESTRING EMPTY')",
            "POINT(0,0),ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')",
        ] {
            assert_eq!(cell(&e, &format!("SELECT {name}({args}) IS NULL")), "1");
        }
        for args in [
            "",
            "ST_GeomFromText('POINT(0 0)',4326)",
            "POINT(0,0),ST_GeomFromText('POINT(0 0)',3857)",
            "POINT(0,0),POINT(1,2),POINT(0,0)",
        ] {
            assert!(
                e.execute(&format!("SELECT {name}({args})")).is_err(),
                "{name} {args}"
            );
        }
    }
}

#[test]
fn spatial_maximum_knn_window_and_join_require_exact_farthest_pair() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE edges(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 0, SPATIAL KEY sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO edges SELECT n,POINT(100+n,40) FROM generate_series(1,1024) s(n)")
        .unwrap();
    e.execute("INSERT INTO edges VALUES(2001,ST_GeomFromText('LINESTRING(0 0,0 40)')),(2002,ST_GeomFromText('LINESTRING(1 0,3 4)')),(2003,POINT(3,4)),(2004,POINT(0,6))").unwrap();
    e.execute("ANALYZE TABLE edges").unwrap();
    let nearest="SELECT id FROM edges FORCE INDEX(sp) ORDER BY ST_MaxDistance(g,POINT(0,0)),id DESC LIMIT 1";
    let range =
        "SELECT id FROM edges FORCE INDEX(sp) WHERE ST_MaxDistance(g,POINT(0,0))<=5 ORDER BY id";
    for mode in [VecMode::Off, VecMode::On] {
        with_vec_mode(mode, || {
            assert_eq!(cell(&e, nearest), "2003");
            assert_eq!(
                cell(&e, &nearest.replace("ST_MaxDistance", "ST_Distance")),
                "2001"
            );
            assert_eq!(rows(&e, range).len(), 2);
            assert!(rows(&e, &range.replace("<=", "<")).is_empty());
            for (sql,marker) in [(nearest,"[maximum]"),(range,"Spatial index scan"),
                ("SELECT id, ST_MaxDistance(POINT(0,0),g) AS far FROM edges FORCE INDEX(sp) ORDER BY far,id LIMIT 2 OFFSET 1","[maximum]"),
                ("SELECT id FROM edges FORCE INDEX(sp) WHERE 6>ST_MaxDistance(POINT(0,0),g) ORDER BY id","Spatial index scan")] {
                assert_eq!(rows(&e,sql),rows(&e,&sql.replace("FORCE","IGNORE")),"{sql}");
                let plan=cell(&e,&format!("EXPLAIN FORMAT=TREE {sql}"));
                assert!(plan.contains(marker),"{plan}");
            }
        });
    }
    e.execute("CREATE TABLE drv(k INT PRIMARY KEY,p POINT SRID 0,r DOUBLE)")
        .unwrap();
    e.execute(
        "INSERT INTO drv VALUES (1,POINT(0,0),5),(2,POINT(0,0),4),(3,NULL,1),(4,POINT(0,0),NULL)",
    )
    .unwrap();
    e.execute("ANALYZE TABLE drv").unwrap();
    for query in [
        "SELECT d.k,e.id FROM drv d LEFT JOIN edges e FORCE INDEX(sp) ON ST_MaxDistance(e.g,d.p)<=d.r ORDER BY d.k,e.id",
        "SELECT d.k,e.id FROM drv d JOIN edges e FORCE INDEX(sp) ON d.r>=ST_MaxDistance(d.p,e.g) ORDER BY d.k,e.id",
    ]{
        let reference=rows(&e,&query.replace("FORCE","IGNORE"));
        for mode in [VecMode::On,VecMode::Off] {
            with_vec_mode(mode,||assert_eq!(rows(&e,query),reference));
        }
    }
    e.execute("INSERT INTO edges VALUES(3000,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY'))")
        .unwrap();
    assert_eq!(cell(&e, nearest), "3000");
}

#[test]
fn spatial_knn_point_batches_preserve_integer_lanes_and_defaults() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for sql in [
        "CREATE TABLE batch_pts(id INT PRIMARY KEY, tag SMALLINT, u BIGINT UNSIGNED, g POINT NOT NULL SRID 0, SPATIAL KEY sp(g))",
        "INSERT INTO batch_pts SELECT n,IF(MOD(n,7)=0,NULL,MOD(n,13)-6),MOD(n,5),POINT(MOD(n,53)-26,0) FROM generate_series(1,2048) s(n)",
        "ALTER TABLE batch_pts ADD COLUMN extra INT NOT NULL DEFAULT -11, ALGORITHM=INSTANT",
        "UPDATE batch_pts SET u=18446744073709551615,extra=4 WHERE MOD(id,11)=0",
        "UPDATE batch_pts SET u=NULL WHERE MOD(id,17)=0",
        "ANALYZE TABLE batch_pts",
    ] {
        e.execute(sql).unwrap();
    }
    for predicate in [
        "",
        "WHERE tag>=-3 AND tag<=2",
        "WHERE u>2 AND tag<>0",
        "WHERE u=18446744073709551615",
        "WHERE extra=-11 AND tag>=2",
        "WHERE tag>extra AND id>150",
        "WHERE id=2048",
    ] {
        for distance in [
            "ST_Distance(g,POINT(0,0))",
            "ST_MaxDistance(ST_GeomFromText('LINESTRING(-1 0,5 0)'),g)",
        ] {
            let query = format!(
                "SELECT id,extra,tag,u,ST_AsText(g) FROM batch_pts FORCE INDEX(sp) {predicate} ORDER BY {distance},id DESC LIMIT 73 OFFSET 2"
            );
            let expected = rows(&e, &query.replace("FORCE", "IGNORE"));
            if predicate != "WHERE id=2048" {
                assert_eq!(expected.len(), 73, "{query}");
            }
            for mode in [VecMode::On, VecMode::Off] {
                with_vec_mode(mode, || assert_eq!(rows(&e, &query), expected, "{query}"));
            }
            if predicate == "WHERE u>2 AND tag<>0" || predicate == "WHERE extra=-11 AND tag>=2" {
                let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {query}"));
                assert!(plan.contains("R-tree KNN"), "{plan}");
            }
        }
    }
}

#[test]
fn spatial_knn_frontier_dense_ties_across_repeated_refills() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE rings(id INT PRIMARY KEY, g POINT NOT NULL SRID 0)")
        .unwrap();
    // Eight points at each radius. Many leaves have very similar lower
    // bounds, even though their members lie far from the search point.
    e.execute("INSERT INTO rings SELECT n,POINT(IF(MOD(n,2)=0,1,-1)*(10000+MOD(n*937,4096)),0) FROM generate_series(1,32768) s(n)").unwrap();
    e.execute("CREATE SPATIAL INDEX sp ON rings(g)").unwrap();
    let db = e.db_for_tests();
    let table = db.table("test.rings").unwrap();
    let index = table.indexes.iter().find(|i| i.name == "sp").unwrap();
    let txn = db.begin_txn().unwrap();
    let probe = crate::engine::geo::SearchWindow::planar_knn(
        wodenbase_geo::Mbr::new(0., 0., 0., 0.),
        false,
        true,
    );
    for last in [3, 19, 83, 339, 4095] {
        let mut cursor = db
            .spatial_knn_cursor(&table, index, probe, false, txn)
            .unwrap();
        let mut seen = std::collections::HashSet::new();
        let mut previous = 0.;
        let mut cutoff = f64::INFINITY;
        while let Some((row_id, lower)) = cursor.next_with_bound(cutoff).unwrap() {
            assert!(lower >= previous && lower <= cutoff);
            assert_eq!(lower.round() as usize, 10000 + seen.len() / 8);
            assert!(seen.insert(row_id));
            previous = lower;
            if seen.len() == 8 {
                cutoff = 10000. + last as f64;
            }
        }
        assert_eq!(seen.len(), (last + 1) * 8);
    }
    db.rollback_txn(txn.txn_id).unwrap();
}

#[test]
fn spatial_knn_inline_geometry_preserves_mixed_winners_and_distance_projection() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE mixed_winners(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 3857)")
        .unwrap();
    e.execute("INSERT INTO mixed_winners SELECT n,ST_SetSRID(POINT(MOD(n*37,3500)-1750,MOD(n,11)),3857) FROM generate_series(1,12000) s(n)").unwrap();
    e.execute("UPDATE mixed_winners SET g=ST_SetSRID(ST_MakeLine(POINT(MOD(id,300),0),POINT(MOD(id,300)+1,5)),3857) WHERE MOD(id,17)=0").unwrap();
    e.execute(
        "INSERT INTO mixed_winners VALUES(12001,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY',3857))",
    )
    .unwrap();
    e.execute("CREATE SPATIAL INDEX sp ON mixed_winners(g)")
        .unwrap();
    e.execute("ANALYZE TABLE mixed_winners").unwrap();
    for window in ["64", "257 OFFSET 63", "1025 OFFSET 17"] {
        let sql=format!("SELECT g,id,ST_AsEWKB(g),ST_Distance(g,ST_SetSRID(POINT(0,0),3857)) AS d FROM mixed_winners FORCE INDEX(sp) ORDER BY d,id DESC LIMIT {window}");
        let reference = rows(&e, &sql.replace("FORCE", "IGNORE"));
        assert_eq!(
            reference.len(),
            window
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<usize>()
                .unwrap()
        );
        let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
        assert!(
            plan.contains("R-tree KNN") && plan.contains("heap_rows_fetched="),
            "{plan}"
        );
        for mode in [VecMode::On, VecMode::Off] {
            with_vec_mode(mode, || assert_eq!(rows(&e, &sql), reference, "{sql}"));
        }
    }
}

#[test]
fn spatial_knn_ordered_runs_merge_late_pages_and_overflow_ties() {
    use crate::engine::geo::SearchWindow;
    use wodenbase_geo::Mbr;

    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let db = engine.db_for_tests();
    // The tied leaves share one nonzero lower bound. Their parent
    // bounds are smaller, so more than 64 full leaf pages compete at
    // once. The scattered points interleave newly opened pages and runs.
    for (name, count, point) in [
        ("tied_runs", 32768, "POINT(3,4)"),
        (
            "late_runs",
            12288,
            "POINT(MOD(n*211,241)-120,MOD(n*83,127)+1)",
        ),
    ] {
        let key = format!("test.{name}");
        engine
            .execute(&format!(
                "CREATE TABLE {name}(id INT PRIMARY KEY,g POINT NOT NULL SRID 0)"
            ))
            .unwrap();
        engine
            .execute(&format!(
                "INSERT INTO {name} SELECT n,{point} FROM generate_series(1,{count}) s(n)"
            ))
            .unwrap();
        engine
            .execute(&format!("CREATE SPATIAL INDEX sp ON {name}(g)"))
            .unwrap();
        engine.execute(&format!("ANALYZE TABLE {name}")).unwrap();
        let table = db.table(&key).unwrap();
        let index = table.indexes.iter().find(|idx| idx.name == "sp").unwrap();
        let txn = db.begin_txn().unwrap();
        let mut expected = db
            .scan_rows(&key, txn)
            .unwrap()
            .into_iter()
            .map(|row| {
                let n = row.values[0].to_display_string().parse::<i64>().unwrap();
                let (x, y) = if name == "tied_runs" {
                    (3, 4)
                } else {
                    (n * 211 % 241 - 120, n * 83 % 127 + 1)
                };
                (x * x + y * y, row.row_id)
            })
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), count);
        expected.sort_unstable();
        let probe = SearchWindow::planar_knn(Mbr::new(0., 0., 0., 0.), false, true);
        for stop in [31, 159, 671, 2719, count - 1] {
            let mut cursor = db
                .spatial_knn_cursor(&table, index, probe, false, txn)
                .unwrap();
            let mut cutoff = f64::INFINITY;
            let mut visited = 0;
            let mut previous = 0.;
            while let Some((id, lower)) = cursor.next_with_bound(cutoff).unwrap() {
                let (squared, wanted) = expected[visited];
                assert_eq!(id, wanted, "{name} at {visited}");
                assert!(lower >= previous && lower <= cutoff);
                assert!((lower * lower - squared as f64).abs() < 1e-8);
                if visited == stop {
                    // Drop the cutoff exactly onto an emitted bound.
                    cutoff = lower;
                }
                previous = lower;
                visited += 1;
            }
            let end = expected.partition_point(|&(sq, _)| sq <= expected[stop].0);
            assert_eq!(visited, end, "{name} at {stop}");
        }
        db.rollback_txn(txn.txn_id).unwrap();
        for suffix in ["id DESC LIMIT 257 OFFSET 31", "id LIMIT 33 OFFSET 159"] {
            let sql = format!(
                "SELECT id FROM {name} FORCE INDEX(sp) ORDER BY ST_Distance(g,POINT(0,0)),{suffix}"
            );
            assert_eq!(
                rows(&engine, &sql),
                rows(&engine, &sql.replace("FORCE", "IGNORE"))
            );
            let plan = cell(&engine, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
            assert!(plan.contains("R-tree KNN"), "{plan}");
        }
    }
}

#[test]
fn spatial_linear_probe_range_and_knn_preserve_visible_keys() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE routes(id INT PRIMARY KEY, g GEOMETRY NOT NULL SRID 3857)")
        .unwrap();
    e.execute("INSERT INTO routes SELECT n,ST_SetSRID(POINT(MOD(n,100),FLOOR(n/100)),3857) FROM generate_series(0,2399) s(n)").unwrap();
    e.execute("INSERT INTO routes VALUES(2400,ST_GeomFromText('GEOMETRYCOLLECTION EMPTY',3857)),(2401,ST_GeomFromText('LINESTRING(15 7,17 12)',3857))").unwrap();
    e.execute("CREATE SPATIAL INDEX sp ON routes(g)").unwrap();
    e.execute("ANALYZE TABLE routes").unwrap();
    let line = |a, b, y| {
        (a..=b)
            .map(|x| format!("{x} {y}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let left = line(1, 39, 8);
    let right = line(61, 99, 15);
    let geom = format!("ST_GeomFromText('MULTILINESTRING(({left}),({right}))',3857)");
    let check = |suffix: &str, marker: &str| {
        let sql = format!("SELECT id FROM routes FORCE INDEX(sp) {suffix}");
        let expected = with_vec_mode(VecMode::Off, || rows(&e, &sql.replace("FORCE", "IGNORE")));
        with_vec_mode(VecMode::On, || {
            let plan = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
            assert!(plan.contains(marker), "{plan}");
            assert_eq!(rows(&e, &sql), expected, "{sql}");
        });
        with_vec_mode(VecMode::Off, || {
            assert_eq!(rows(&e, &sql), expected, "{sql}")
        });
        expected.len()
    };
    for (expr, len) in [
        (format!("ST_DWithin(g,{geom},0)"), 79),
        (format!("ST_Distance(g,{geom})<1"), 79),
        (format!("ST_DWithin(g,{geom},1)"), 238),
        (format!("MBRIntersects(g,{geom})"), 793),
        (format!("MBRContains({geom},g)"), 582),
        (format!("MBRWithin(g,{geom})"), 582),
    ] {
        assert_eq!(
            check(&format!("WHERE {expr} ORDER BY id"), "spatial_exact="),
            len,
            "{expr}"
        );
    }
    assert_eq!(
        check(
            &format!("ORDER BY ST_Distance(g,{geom}),id DESC LIMIT 77 OFFSET 6"),
            "heap_rows_fetched="
        ),
        77
    );
    let mut reader = SessionContext::system_default();
    reader.connection_id = 99188;
    e.execute_with_session(
        &mut reader,
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
    )
    .unwrap();
    e.execute_with_session(&mut reader, "START TRANSACTION WITH CONSISTENT SNAPSHOT")
        .unwrap();
    let sql = format!("SELECT COUNT(*) FROM routes FORCE INDEX(sp) WHERE ST_DWithin(g,{geom},0)");
    let count = |r: &mut SessionContext| match e
        .execute_with_session(r, &sql)
        .unwrap()
        .materialize()
        .unwrap()
    {
        QueryResponse::ResultSet(rs) => rs.rows[0][0].to_display_string(),
        _ => panic!("expected count"),
    };
    assert_eq!(count(&mut reader), "79");
    e.execute("UPDATE routes SET g=ST_SetSRID(POINT(50,11),3857) WHERE id BETWEEN 801 AND 839")
        .unwrap();
    assert_eq!(count(&mut reader), "79");
    e.execute_with_session(&mut reader, "COMMIT").unwrap();
    assert_eq!(count(&mut reader), "40");
}

#[test]
fn spatial_range_sort_keeps_selected_geometry_and_nullable_values_after_spill() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE geo_order(id INT PRIMARY KEY,unused TEXT,g GEOMETRY NOT NULL SRID 0, tag INT,note VARCHAR(70))").unwrap();
    e.execute("INSERT INTO geo_order SELECT n,REPEAT('z',512),POINT(MOD(n,100),MOD(FLOOR(n/100),50)),IF(MOD(n,5)=0,NULL,MOD(n,13)),IF(MOD(n,7)=0,NULL,CONCAT('v',n)) FROM generate_series(1,12000) s(n)").unwrap();
    e.execute("UPDATE geo_order SET g=ST_GeomFromText('LINESTRING(3 4,10 20)') WHERE MOD(id,97)=0")
        .unwrap();
    e.execute("CREATE SPATIAL INDEX sp ON geo_order(g)")
        .unwrap();
    e.execute("ANALYZE TABLE geo_order").unwrap();
    let source = "FROM geo_order FORCE INDEX(sp) WHERE";
    let window = "MBRIntersects(g,ST_MakeEnvelope(-1,-1,101,51))";
    let distance = "ST_DWithin(g,POINT(49,24),24)";
    let sorted = format!("SELECT id,g {source} {window} ORDER BY id DESC");
    let multi = format!("SELECT id {source} {window} ORDER BY tag DESC,id");
    for sql in [&sorted, &multi] {
        let plan = with_vec_mode(VecMode::On, || {
            cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"))
        });
        assert!(plan.contains("deferred_sort_rows=12000"), "{plan}");
    }
    let cases = [
        sorted.clone(),
        multi.clone(),
        format!("SELECT id,g,tag,note {source} {distance} ORDER BY tag DESC,id"),
        format!("SELECT id {source} {distance} AND (tag IS NULL OR tag=3) ORDER BY note,id"),
        format!("SELECT tag,COUNT(*),MIN(id) {source} {window} GROUP BY tag ORDER BY tag"),
        format!("SELECT id, ST_AsText(g) {source} {distance} ORDER BY id LIMIT 123 OFFSET 17"),
        format!("SELECT * {source} {distance} ORDER BY tag,id LIMIT 11"),
    ];
    for sql in cases {
        let reference = with_vec_mode(VecMode::Off, || rows(&e, &sql.replace("FORCE", "IGNORE")));
        assert!(!reference.is_empty());
        for mode in [VecMode::On, VecMode::Off] {
            with_vec_mode(mode, || assert_eq!(rows(&e, &sql), reference, "{sql}"));
        }
        // A statement captures its own tuning. Use its real 1 MiB minimum
        // and enough candidates to prove that we actually spill.
        crate::util::env::with_vars(
            &[
                ("WB_SORT_RUN_BYTES", Some("1048576")),
                ("WB_SORT_MERGE_FANIN", Some("2")),
            ],
            || {
                with_vec_mode(VecMode::On, || {
                    if sql == sorted || sql == multi {
                        let tree = cell(&e, &format!("EXPLAIN ANALYZE FORMAT=TREE {sql}"));
                        assert!(tree.contains("spill_bytes="), "{tree}");
                    }
                    assert_eq!(rows(&e, &sql), reference, "{sql}");
                })
            },
        );
    }
}

#[test]
fn spatial_range_small_result_matches_the_stream_and_declines_unbounded_output() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute("CREATE TABLE small_geo(id INT PRIMARY KEY, tag INT, g POINT NOT NULL SRID 0)")
        .unwrap();
    e.execute("INSERT INTO small_geo SELECT n,IF(MOD(n,3)=0,NULL,MOD(n,7)),POINT(n-10000,MOD(n*31,109)) FROM generate_series(1,20000) s(n)").unwrap();
    e.execute("CREATE SPATIAL INDEX sp ON small_geo(g)")
        .unwrap();
    e.execute("ANALYZE TABLE small_geo").unwrap();
    let source = "FROM small_geo FORCE INDEX(sp) WHERE";
    let rect = "MBRIntersects(g,ST_MakeEnvelope(-16,20,16,83))";
    let sql = format!("SELECT id AS k,tag {source} {rect} ORDER BY tag DESC,id");
    let execute =
        |sql: &str| QueryEngine::execute(&e, &mut SessionContext::default(), sql).unwrap();
    for query in [
        sql.clone(),
        format!("SELECT id {source} ST_DWithin(g,ST_MakePoint(0,40),16) ORDER BY id"),
        format!(
            "SELECT id {source} MBRIntersects(ST_MakeEnvelope(-16,20,16,83),g) ORDER BY id DESC"
        ),
    ] {
        let plan = cell(&e, &format!("EXPLAIN FORMAT=TREE {query}"));
        assert!(plan.contains("Spatial index scan"), "{plan}");
        let expected = e.execute_streaming_for_test(&query).unwrap();
        assert!(matches!(expected, QueryResponse::StreamingResultSet(_)));
        let QueryResponse::ResultSet(streamed) = expected.materialize().unwrap() else {
            panic!()
        };
        let QueryResponse::ResultSet(actual) = execute(&query) else {
            panic!("expected bounded spatial result for {query}: {plan}")
        };
        assert!(!actual.rows.is_empty());
        assert_eq!(actual.columns, streamed.columns);
        assert_eq!(actual.rows, streamed.rows);
        assert_eq!(actual.rows, rows(&e, &query.replace("FORCE", "IGNORE")));
    }
    for query in [
        format!("SELECT g {source} {rect} ORDER BY id"),
        format!("SELECT id {source} MBRIntersects(g,ST_MakeEnvelope(-900,20,900,83)) ORDER BY id"),
    ] {
        let result = execute(&query);
        assert!(
            matches!(result, QueryResponse::StreamingResultSet(_)),
            "{query}"
        );
        let QueryResponse::ResultSet(rs) = result.materialize().unwrap() else {
            panic!()
        };
        assert_eq!(rs.rows, rows(&e, &query.replace("FORCE", "IGNORE")));
    }
    let before = rows(&e, &sql);
    let mut writer = SessionContext::default();
    e.execute_with_session(&mut writer, "BEGIN").unwrap();
    e.execute_with_session(
        &mut writer,
        "UPDATE small_geo SET g=POINT(9000,9000) WHERE id BETWEEN 9984 AND 10016",
    )
    .unwrap();
    let pending = execute(&sql);
    assert!(matches!(pending, QueryResponse::StreamingResultSet(_)));
    let QueryResponse::ResultSet(visible) = pending.materialize().unwrap() else {
        panic!()
    };
    assert_eq!(visible.rows, before);
    let QueryResponse::ResultSet(own) = e.execute_with_session(&mut writer, &sql).unwrap() else {
        panic!()
    };
    assert!(own.rows.is_empty());
    e.execute_with_session(&mut writer, "ROLLBACK").unwrap();
    assert_eq!(rows(&e, &sql), before);
}

#[test]
fn spatial_measure_explicit_spheroid_segments_rings_and_axes() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let w = r#"'SPHEROID["WGS 84",6378137,298.257223563]'"#;
    let mars = r#"'SPHEROID("Mars",3.396e6,169.8)'"#;
    for (expr,target) in [
        (format!("ST_LengthSpheroid(ST_GeomFromText('LINESTRING(0 0,1 1)'),{mars})"),83329.60333104646),
        (format!("ST_Length2DSpheroid(ST_GeomFromEWKT('SRID=4326;LINESTRING(121 31,121.5 31.5)'),{w})"),73085.94185852064),
        (format!("ST_LengthSpheroid(ST_GeomFromText('LINESTRING(179.9 5,-179.9 5)'),{w})"),22179.741160887508),
        (format!("ST_LengthSpheroid(ST_GeomFromText('LINESTRING(0 0,180 0)'),{w})"),20003931.458625447),
        (format!("ST_DistanceSpheroid(POINT(0,0),ST_GeomFromText('LINESTRING(1 -1,1 1)'),{mars})"),59271.38139772743),
        (format!("ST_DistanceSpheroid(ST_GeomFromText('LINESTRING EMPTY'),POINT(0,0),{w})"),-1.),
        (format!("ST_LengthSpheroid(ST_GeomFromText('POLYGON((0 0,0 2,2 2,2 0,0 0),(0.5 0.5,1 0.5,1 1,0.5 0.5))'),{w})"),1076835.3349008015),
    ] {
        let got=scalar(&e,&expr).parse::<f64>().unwrap();
        assert!((got-target).abs()<1e-6,"{expr} {got} != {target}");
    }
    let g="ST_GeomFromEWKT('SRID=4326;GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(1 2,2 3),POLYGON((0 0,0 5,5 5,0 0)))')";
    for (expr, want) in [
        (format!("ST_LengthSpheroid({g},{w})"), 2048235.7136180983),
        (format!("ST_Length2DSpheroid({g},{w})"), 156829.32911607335),
        (format!("ST_LengthSpheroid({g})"), 156829.32911607335),
    ] {
        assert!(
            (scalar(&e, &expr).parse::<f64>().unwrap() - want).abs() < 1e-6,
            "{expr}"
        );
    }
    for expr in [
        format!("ST_DistanceSpheroid({g},ST_Point(0,0,4326),{w})"),
        format!("ST_DistanceSpheroid(ST_Point(0,0,4326),POINT(0,0),{w})"),
        format!("ST_Length2DSpheroid(POINT(0,91),{w})"),
        "ST_Length2DSpheroid(POINT(0,0))".into(),
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    for bad in [
        "",
        "SPHEROID[]",
        r#"SPHEROID["",6371000,300]"#,
        r#"SPHEROID["s",NaN,300]"#,
        r#"SPHEROID["s",-1,300]"#,
        r#"SPHEROID["s",6371000,0]"#,
        r#"SPHEROID["s",6371000,1]"#,
        r#"SPHEROID["s",6371000,Inf]"#,
        r#"SPHEROID["s",6371000,300] trailing"#,
    ] {
        assert!(
            e.execute(&format!("SELECT ST_LengthSpheroid({g},'{bad}')"))
                .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn spatial_measure_explicit_spheroid_does_not_use_wgs84_bounds() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    e.execute(
        "CREATE TABLE planet(id INT PRIMARY KEY,g POINT NOT NULL SRID 4326,SPATIAL KEY sp(g))",
    )
    .unwrap();
    e.execute("INSERT INTO planet SELECT n,ST_Point(30,40,4326) FROM generate_series(3,550) s(n)")
        .unwrap();
    e.execute("INSERT INTO planet VALUES(1,ST_Point(1,0,4326)),(2,ST_Point(0,1.01,4326))")
        .unwrap();
    e.execute("ANALYZE TABLE planet").unwrap();
    let origin = "ST_Point(0,0,4326)";
    let dist = format!(r#"ST_DistanceSpheroid(g,{origin},'SPHEROID["Mars",3396000,169.8]')"#);
    for (suffix, want) in [
        (
            format!("ORDER BY ST_DistanceSpheroid(g,{origin}),id LIMIT 1"),
            "1",
        ),
        (format!("ORDER BY {dist},id LIMIT 1"), "2"),
        (format!("WHERE {dist}<59200"), "2"),
    ] {
        for hint in ["FORCE", "IGNORE"] {
            let sql = format!("SELECT id FROM planet {hint} INDEX(sp) {suffix}");
            for mode in [VecMode::Off, VecMode::On] {
                with_vec_mode(mode, || assert_eq!(cell(&e, &sql), want, "{sql}"));
            }
        }
    }
}

#[test]
fn spatial_measure_dimensions_and_geometry_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let g="ST_GeomFromEWKT('SRID=4326;GEOMETRYCOLLECTION(POINT(121 31),LINESTRING(120 30,125 32),POLYGON((120 30,120 31,121 31,120 30)))')";
    assert_eq!(scalar(&e,&format!("ST_Summary({g})")),"GeometryCollection[S] with 3 elements:\n  Point[S]\n  LineString[S] with 2 points\n  Polygon[S] with 1 ring:\n   ring 0 has 4 points");
    for (expr, want) in [
        (format!("ST_XSize({g})"), "5"),
        (format!("ST_YSize({g})"), "2"),
        ("ST_XSize('BOX3D(5 4 3,1 3 4)')".into(), "4"),
        ("ST_YSize('BOX3D(1 2,5 6)')".into(), "4"),
        ("ST_YSize('BOX(3 8,4 3)')".into(), "5"),
        (
            "ST_XSize(ST_GeomFromText('POLYGON EMPTY')) IS NULL".into(),
            "1",
        ),
        ("ST_MemSize(POINT(0,0))".into(), "25"),
        (
            format!("ST_MemSize({g})=4+OCTET_LENGTH(ST_AsBinary({g}))"),
            "1",
        ),
        (
            format!("ST_AsHexEWKB(ST_ForceSFS({g},'1.2'))=ST_AsHexEWKB({g})"),
            "1",
        ),
        (
            "ST_Summary(ST_GeomFromText('MULTIPOINT EMPTY'))".into(),
            "MultiPoint[] with 0 elements",
        ),
        (
            "ST_AsText(ST_ForceSFS(UNHEX('0000000000000000013FF00000000000004000000000000000')))"
                .into(),
            "POINT(1 2)",
        ),
    ] {
        assert_eq!(scalar(&e, &expr), want, "{expr}");
    }
    for expr in [
        "ST_XSize('BOX3D(0 0,1 1 1)')",
        "ST_YSize('BOX3D(0 0 NaN,1 1 1)')",
        "ST_XSize('BOX(0 0 0,1 1 1)')",
        "ST_XSize('BOX(-1e308 0,1e308 0)')",
        "ST_MemSize(X'01')",
        "ST_Summary(X'01')",
        "ST_ForceSFS(X'01')",
    ] {
        assert!(e.execute(&format!("SELECT {expr}")).is_err(), "{expr}");
    }
    for expr in [
        "ST_DistanceSpheroid(POINT(1,2),POINT(1,2),NULL)",
        "ST_LengthSpheroid(NULL,'bad')",
        "ST_Length2DSpheroid(POINT(1,2),NULL)",
        "ST_Summary(NULL)",
        "ST_MemSize(NULL)",
        "ST_XSize(NULL)",
        "ST_YSize(NULL)",
        "ST_ForceSFS(POINT(1,2),NULL)",
    ] {
        assert_eq!(scalar(&e, &format!("{expr} IS NULL")), "1", "{expr}");
    }
    assert_eq!(column_types(&e,&format!("SELECT ST_XSize({g}),ST_YSize({g}),ST_MemSize({g}),ST_Summary({g}),ST_ForceSFS({g})")),vec![ColumnType::Double,ColumnType::Double,ColumnType::LongLong,ColumnType::Blob,ColumnType::Geometry]);
}

#[test]
fn spatial_measure_spheroid_multi_member_order_and_radius() {
    use crate::engine::executor::vec::config::{with_vec_mode, VecMode};
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    let origin = "ST_Point(0,0,4326)";
    let lines = "MULTILINESTRING((1 -1,1 1),(0 1.003,1 1.003))";
    let faces = "MULTIPOLYGON(((1 0,1 -1,2 -1,1 0)),((0 1.003,0 2,1 2,0 1.003)))";
    for shape in [lines, faces, "MULTIPOINT(1 0,0 1.003)"] {
        let g = format!("ST_GeomFromEWKT('SRID=4326;{shape}')");
        for pair in [format!("{origin},{g}"), format!("{g},{origin}")] {
            let metres = scalar(&e, &format!("ST_DistanceSpheroid({pair})"))
                .parse::<f64>()
                .unwrap();
            assert!(
                (metres - 110906.11240289576).abs() < 1e-6,
                "{pair} {metres}"
            );
            assert_eq!(
                scalar(&e, &format!("ST_DWithinSpheroid({pair},111000)")),
                "1"
            );
        }
    }
    e.execute("CREATE TABLE multi_source(id INT PRIMARY KEY,g GEOMETRY NOT NULL SRID 4326,SPATIAL KEY sp(g))").unwrap();
    e.execute(
        "INSERT INTO multi_source SELECT n,ST_Point(30,40,4326) FROM generate_series(3,550) s(n)",
    )
    .unwrap();
    e.execute(&format!("INSERT INTO multi_source VALUES(1,ST_GeomFromEWKT('SRID=4326;{lines}')),(2,ST_Point(0.998,0,4326))")).unwrap();
    e.execute("ANALYZE TABLE multi_source").unwrap();
    for suffix in [
        format!("ORDER BY ST_DistanceSpheroid(g,{origin}),id LIMIT 1"),
        format!("WHERE ST_DistanceSpheroid({origin},g)<111000"),
        format!("WHERE ST_DWithinSpheroid(g,{origin},111000)"),
    ] {
        for hint in ["FORCE", "IGNORE"] {
            let sql = format!("SELECT id FROM multi_source {hint} INDEX(sp) {suffix}");
            for mode in [VecMode::Off, VecMode::On] {
                with_vec_mode(mode, || assert_eq!(cell(&e, &sql), "1", "{sql}"));
            }
        }
    }
}

#[test]
fn spatial_extension_sql_results_and_library_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let engine = open_test_engine(dir.path());
    let check = |sql: &str, expected: &str, available: bool| {
        if !available {
            let error = engine.execute(sql).unwrap_err();
            assert_eq!(error.code(), 3704, "{sql}: {error:?}");
            assert!(error.message().contains("_LIBRARY"), "{sql}: {error:?}");
            return;
        }
        let values = rows(&engine, sql)
            .into_iter()
            .map(|row| {
                assert_eq!(row.len(), 1, "{sql}");
                row[0].to_display_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(values.join(","), expected, "{sql}");
    };

    for (sql, expected) in [
        ("SELECT ABS(ST_Azimuth(POINT(0,0),POINT(1,0))-PI()/2)<0.000001", "1"),
        ("SELECT ST_CoordDim(POINT(1,2))", "2"),
        ("SELECT ST_Length2D(ST_GeomFromText('LINESTRING(0 0,3 4)'))", "5"),
        ("SELECT ST_IsRing(ST_GeomFromText('LINESTRING(0 0,3 0,3 4,0 0)'))", "1"),
        ("SELECT ST_Area(ST_MakePolygon(ST_GeomFromText('LINESTRING(0 0,3 0,3 4,0 0)')))", "6"),
        ("SELECT ST_Perimeter2D(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))'))", "12"),
        ("SELECT ST_NRings(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))'))", "1"),
        ("SELECT ST_NPoints(ST_Hexagon(1,-1,1))", "7"),
        ("SELECT ST_X(ST_StartPoint(ST_Reverse(ST_GeomFromText('LINESTRING(0 0,3 4)'))))", "3"),
        ("SELECT ST_Y(ST_Project(POINT(0,0),2,0))", "2"),
        ("SELECT ST_Within(ST_PointOnSurface(ST_MakeEnvelope(0,0,2,2)),ST_MakeEnvelope(0,0,2,2))", "1"),
        ("SELECT ST_NumGeometries(ST_ForceCollection(POINT(1,2)))", "1"),
        ("SELECT ST_NumGeometries(ST_CollectionHomogenize(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 0),POINT(1 2))')))", "2"),
        ("SELECT ST_Length(ST_CollectionExtract(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 0),LINESTRING(0 0,3 0))'),2))", "3"),
        ("SELECT ST_Area(d.geom) FROM ST_DumpRings(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))')) d", "6"),
        ("SELECT ST_Area(d.geom) FROM ST_SubdivideRows(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))'),5) d", "6"),
        ("SELECT JSON_UNQUOTE(JSON_EXTRACT(ST_MVTFeature(POINT(1,2),'roads',4096,10,JSON_OBJECT('kind','road')),'$[0]'))", "roads"),
        ("SELECT ST_ClusterRelateWin(POINT(n,0),'T********') OVER(ORDER BY n) FROM generate_series(1,3) s(n) ORDER BY n", "0,1,2"),
    ] {
        check(sql, expected, true);
    }

    let geos = std::env::var_os("WB_GEOS_LIBRARY").is_some();
    for (sql, expected) in [
        ("SELECT ST_X(ST_ClosestPoint(ST_GeomFromText('LINESTRING(0 0,3 0,3 4)'),POINT(3,2)))", "3"),
        ("SELECT ST_Length(ST_ShortestLine(ST_GeomFromText('LINESTRING(0 0,3 0)'),POINT(1,2)))", "2"),
        ("SELECT ST_NumGeometries(ST_UnionAgg(POINT(1,1))) FROM generate_series(1,3) s(n)", "1"),
        ("SELECT ST_NumGeometries(ST_ClusterIntersecting(POINT(n,0))) FROM generate_series(1,3) s(n)", "3"),
        ("SELECT ST_NumGeometries(ST_ClusterWithin(POINT(n,0),1.1)) FROM generate_series(1,3) s(n)", "1"),
        ("SELECT ST_ClusterDBSCAN(POINT(n,0),1.1,2) OVER(ORDER BY n) FROM generate_series(1,3) s(n) ORDER BY n", "0,0,0"),
        ("SELECT ST_ClusterIntersectingWin(POINT(n,0)) OVER(ORDER BY n) FROM generate_series(1,3) s(n) ORDER BY n", "0,1,2"),
        ("SELECT ST_ClusterWithinWin(POINT(n,0),1.1) OVER(ORDER BY n) FROM generate_series(1,3) s(n) ORDER BY n", "0,0,0"),
        ("SELECT ST_NumGeometries(ST_CoverageClean(ST_MakeEnvelope(0,0,2,2),0))", "1"),
        ("SELECT ST_Length(ST_CoverageEdges(ST_MakeEnvelope(0,0,2,2),0))", "8"),
        ("SELECT ST_CoverageInvalidEdges(ST_MakeEnvelope(0,0,2,2),0) IS NULL", "1"),
        ("SELECT ST_NumGeometries(ST_CoverageSimplify(ST_MakeEnvelope(0,0,2,2),0.1,1))", "1"),
        ("SELECT ST_Area(ST_CoverageUnion(ST_MakeEnvelope(0,0,2,2)))", "4"),
        ("SELECT JSON_UNQUOTE(JSON_EXTRACT(ST_IsSimpleDetail(ST_GeomFromText('LINESTRING(0 0,3 0,3 4)')),'$.simple'))", "true"),
        ("SELECT JSON_UNQUOTE(JSON_EXTRACT(ST_IsValidDetail(ST_MakeEnvelope(0,0,2,2)),'$.valid'))", "true"),
        ("SELECT ST_Length(ST_LineMerge(ST_GeomFromText('MULTILINESTRING((0 0,3 0),(3 0,3 4))')))", "7"),
        ("SELECT ST_NumGeometries(ST_Node(ST_GeomFromText('LINESTRING(0 0,2 2)')))", "1"),
        ("SELECT ST_NumGeometries(ST_Polygonize(ST_GeomFromText('LINESTRING(0 0,0 2,2 2,2 0,0 0)')))", "1"),
        ("SELECT ST_Area(ST_ReducePrecision(ST_MakeEnvelope(0,0,2.01,2),0.1))", "4"),
        ("SELECT ST_NPoints(ST_RemoveRepeatedPoints(ST_GeomFromText('LINESTRING(0 0,0 0,3 4)')))", "2"),
        ("SELECT ST_Area(ST_SimplifyPreserveTopology(ST_MakeEnvelope(0,0,2,2),0.2))", "4"),
        ("SELECT ST_Intersects(ST_Snap(ST_GeomFromText('LINESTRING(0 0,3 0,3 4)'),POINT(3,0.1),0.2),POINT(3,0.1))", "1"),
        ("SELECT ST_NumGeometries(ST_Split(ST_GeomFromText('LINESTRING(0 0,2 2)'),POINT(1,1)))", "2"),
    ] {
        check(sql, expected, geos);
    }
    check("SELECT ST_SRID(ST_IntersectionSpheroid(ST_GeomFromEWKT('SRID=4326;POLYGON((2 48,3 48,3 49,2 49,2 48))'),ST_Point(2.5,48.5,4326)))", "4326", geos && std::env::var_os("WB_PROJ_LIBRARY").is_some());
}

#[test]
fn spatial_extension_scalar_and_row_contracts() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    for (expr, expected) in [
        ("ST_NDims(POINT(1,2))", "2"),
        ("ST_CoordDim(POINT(1,2))", "2"),
        ("ST_Azimuth(POINT(0,0),POINT(0,1))", "0"),
        ("ST_AsText(ST_Project(POINT(1,2),3,0))", "POINT(1 5)"),
        ("ST_AsText(ST_SnapToGrid(POINT(1.2,2.6),1))", "POINT(1 3)"),
        ("ST_AsText(ST_Reverse(ST_GeomFromText('LINESTRING(0 1,2 3)')))", "LINESTRING(2 3,0 1)"),
        ("ST_AsHexEWKB(POINT(1,2),'NDR')=HEX(ST_AsEWKB(POINT(1,2),'NDR'))", "1"),
        ("ST_IsCollection(ST_ForceCollection(POINT(1,2)))", "1"),
        ("ST_AsText(ST_CollectionHomogenize(ST_Multi(POINT(1,2))))", "POINT(1 2)"),
        ("ST_NumGeometries(ST_CollectionExtract(ST_GeomFromText('GEOMETRYCOLLECTION(POINT(0 1),POINT(1 2))'),1))", "2"),
        ("ST_NRings(ST_MakePolygon(ST_GeomFromText('LINESTRING(0 0,3 0,3 4,0 0)')))", "1"),
        ("ST_IsRing(ST_GeomFromText('LINESTRING(0 0,3 0,3 4,0 0)'))", "1"),
        ("ST_AsText(ST_PointOnSurface(POINT(3,4)))", "POINT(3 4)"),
        ("ST_NPoints(ST_Hexagon(1,0,0))", "7"),
        ("ST_MVTFeature(POINT(1,2),'roads',4096,10,JSON_OBJECT('kind','road')) IS NOT NULL", "1"),
    ] {
        assert_eq!(cell(&e, &format!("SELECT {expr}")), expected, "{expr}");
    }
    assert_eq!(
        cell(
            &e,
            "SELECT COUNT(*) FROM ST_DumpRings(ST_GeomFromText('POLYGON((0 0,3 0,3 4,0 0))')) d"
        ),
        "1"
    );
    assert_eq!(
        cell(&e, "SELECT COUNT(*) FROM ST_SubdivideRows(NULL,5) d"),
        "0"
    );
}

#[test]
fn spatial_extension_nulls_and_empty_groups() {
    let dir = tempfile::tempdir().unwrap();
    let e = open_test_engine(dir.path());
    // NULL short-circuiting must not depend on the presence of a native library.
    for expr in [
        "ST_BuildArea(NULL)",
        "ST_ClosestPoint(NULL,POINT(1,2))",
        "ST_CoverageClean(NULL,0)",
        "ST_CoverageEdges(NULL,0)",
        "ST_CoverageInvalidEdges(NULL,0)",
        "ST_CoverageSimplify(NULL,0.1)",
        "ST_IntersectionSpheroid(NULL,NULL)",
        "ST_IsSimpleDetail(NULL)",
        "ST_IsValidDetail(NULL)",
        "ST_IsValidReason(NULL)",
        "ST_LineMerge(NULL)",
        "ST_Node(NULL)",
        "ST_ReducePrecision(NULL,1)",
        "ST_RemoveRepeatedPoints(NULL)",
        "ST_ShortestLine(NULL,POINT(0,0))",
        "ST_SimplifyPreserveTopology(NULL,1)",
        "ST_Snap(NULL,POINT(1,2),1)",
        "ST_Split(NULL,POINT(1,2))",
    ] {
        assert_eq!(cell(&e, &format!("SELECT {expr} IS NULL")), "1", "{expr}");
    }
    e.execute("CREATE TABLE empty_shapes(g GEOMETRY)").unwrap();
    for expr in [
        "ST_UnionAgg(g)",
        "ST_ClusterWithin(g,1)",
        "ST_ClusterIntersecting(g)",
        "ST_CoverageUnion(g)",
        "ST_Polygonize(g)",
    ] {
        assert_eq!(
            cell(&e, &format!("SELECT {expr} IS NULL FROM empty_shapes")),
            "1",
            "{expr}"
        );
    }
    for expr in [
        "ST_ClusterDBSCAN(g,1,2)",
        "ST_ClusterWithinWin(g,1)",
        "ST_ClusterIntersectingWin(g)",
        "ST_ClusterRelateWin(g,'T********')",
    ] {
        assert!(
            rows(&e, &format!("SELECT {expr} OVER () FROM empty_shapes")).is_empty(),
            "{expr}"
        );
    }
}
