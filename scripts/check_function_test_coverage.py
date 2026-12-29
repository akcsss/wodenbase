#!/usr/bin/env python3
"""Check function docs, registrations, oracle fixtures and Rust tests agree."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DOC_ROOT = ROOT / "docs/function"
TEST_ROOT = ROOT / "src/engine/executor/tests/function_compat"
FIXTURE_ROOT = ROOT / "tests/fixtures/function-compat"
INTERNAL_SCALAR_NAMES = {"CHAR_USING", "EXTRACT_COMPOUND", "WEIGHT_STRING_TYPED"}
CONSTRUCTIVE_SPATIAL = {
    "ST_BUFFER",
    "ST_UNION",
    "ST_INTERSECTION",
    "ST_DIFFERENCE",
    "ST_SYMDIFFERENCE",
}
WINDOW_NAMES = {
    "ROW_NUMBER",
    "RANK",
    "DENSE_RANK",
    "NTILE",
    "PERCENT_RANK",
    "CUME_DIST",
    "LAG",
    "LEAD",
    "FIRST_VALUE",
    "LAST_VALUE",
    "NTH_VALUE",
}

# Extensions with dedicated SQL integration suites rather than oracle fixtures.
# Keep these explicit so a newly registered function still requires coverage.
INTEGRATION_SUITES = {
    "geometry_type.rs": {
        "BOX2D", "ST_ADDPOINT", "ST_AFFINE", "ST_ANGLE", "ST_AREA2D", "ST_AREASPHEROID",
        "ST_ASENCODEDPOLYLINE", "ST_ASEWKB", "ST_ASEWKT", "ST_ASFLATGEOBUF", "ST_ASGEOBUF",
        "ST_ASGML", "ST_ASHEXEWKB", "ST_ASKML", "ST_ASLATLONTEXT", "ST_ASMARC21", "ST_ASMVT",
        "ST_ASMVTGEOM", "ST_ASSVG", "ST_ASTWKB", "ST_ASX3D", "ST_AZIMUTH", "ST_BDMPOLYFROMTEXT",
        "ST_BDPOLYFROMTEXT", "ST_BOUNDARY", "ST_BOUNDINGDIAGONAL", "ST_BOX2DFROMGEOHASH",
        "ST_BUFFERSPHEROID", "ST_BUILDAREA", "ST_CATMULLROMSMOOTHING", "ST_CHAIKINSMOOTHING",
        "ST_CLEANGEOMETRY", "ST_CLIPBYBOX2D", "ST_CLOSESTPOINT", "ST_CLUSTERDBSCAN",
        "ST_CLUSTERINTERSECTING", "ST_CLUSTERINTERSECTINGWIN", "ST_CLUSTERKMEANS",
        "ST_CLUSTERRELATEWIN", "ST_CLUSTERWITHIN", "ST_CLUSTERWITHINWIN", "ST_COLLECTIONEXTRACT",
        "ST_COLLECTIONHOMOGENIZE", "ST_COMBINEBBOX", "ST_CONCAVEHULL", "ST_CONTAINSPROPERLY",
        "ST_COORDDIM", "ST_COVERAGECLEAN", "ST_COVERAGEEDGES", "ST_COVERAGEINVALIDEDGES",
        "ST_COVERAGESIMPLIFY", "ST_COVERAGEUNION", "ST_COVEREDBY", "ST_COVEREDBYSPHEROID",
        "ST_COVERS", "ST_COVERSSPHEROID", "ST_DELAUNAYTRIANGLES", "ST_DFULLYWITHIN",
        "ST_DISTANCESPHERE", "ST_DISTANCESPHEROID", "ST_DUMP", "ST_DUMPPOINTS", "ST_DUMPRINGS",
        "ST_DUMPSEGMENTS", "ST_DWITHIN", "ST_DWITHINSPHEROID", "ST_ESTIMATEDEXTENT", "ST_EXPAND",
        "ST_EXTENT", "ST_FINDEXTENT", "ST_FLIPCOORDINATES", "ST_FORCECOLLECTION",
        "ST_FORCEPOLYGONCCW", "ST_FORCEPOLYGONCW", "ST_FORCERHR", "ST_FORCESFS",
        "ST_FROMFLATGEOBUF", "ST_FROMFLATGEOBUFTOTABLE", "ST_GENERATEPOINTS",
        "ST_GEOMETRICMEDIAN", "ST_GEOMFROMEWKB", "ST_GEOMFROMEWKT", "ST_GEOMFROMGEOHASH",
        "ST_GEOMFROMGML", "ST_GEOMFROMKML", "ST_GEOMFROMMARC21", "ST_GEOMFROMTWKB",
        "ST_GMLTOSQL", "ST_HEXAGON", "ST_HEXAGONGRID", "ST_INTERSECTIONSPHEROID",
        "ST_INTERSECTSSPHEROID", "ST_INVERSETRANSFORMPIPELINE", "ST_ISCOLLECTION",
        "ST_ISPOLYGONCCW", "ST_ISPOLYGONCW", "ST_ISRING", "ST_ISSIMPLEDETAIL",
        "ST_ISVALIDDETAIL", "ST_ISVALIDREASON", "ST_LARGESTEMPTYCIRCLE", "ST_LENGTH2D",
        "ST_LENGTH2DSPHEROID", "ST_LENGTHSPHEROID", "ST_LINECROSSINGDIRECTION", "ST_LINEEXTEND",
        "ST_LINEFROMENCODEDPOLYLINE", "ST_LINEFROMMULTIPOINT", "ST_LINELOCATEPOINT",
        "ST_LINEMERGE", "ST_LINESUBSTRING", "ST_LONGESTLINE", "ST_MAKEBOX2D", "ST_MAKELINE",
        "ST_MAKEPOINT", "ST_MAKEPOLYGON", "ST_MAKEVALID", "ST_MAXDISTANCE",
        "ST_MAXIMUMINSCRIBEDCIRCLE", "ST_MEMSIZE", "ST_MEMUNION", "ST_MINIMUMBOUNDINGCIRCLE",
        "ST_MINIMUMBOUNDINGRADIUS", "ST_MINIMUMCLEARANCE", "ST_MINIMUMCLEARANCELINE",
        "ST_MINIMUMSPANNINGTREE", "ST_MULTI", "ST_MULTILINEFROMWKB", "ST_MULTIPOLYFROMWKB",
        "ST_MVTFEATURE", "ST_NDIMS", "ST_NODE", "ST_NORMALIZE", "ST_NPOINTS", "ST_NRINGS",
        "ST_OFFSETCURVE", "ST_ORDERINGEQUALS", "ST_ORIENTEDENVELOPE", "ST_PERIMETER",
        "ST_PERIMETER2D", "ST_PERIMETERSPHEROID", "ST_POINT", "ST_POINTINSIDECIRCLE",
        "ST_POINTONSURFACE", "ST_POINTS", "ST_POLYGON", "ST_POLYGONIZE", "ST_PROJECT",
        "ST_QUANTIZECOORDINATES", "ST_REDUCEPRECISION", "ST_RELATE", "ST_RELATEMATCH",
        "ST_REMOVEIRRELEVANTPOINTSFORVIEW", "ST_REMOVEPOINT", "ST_REMOVEREPEATEDPOINTS",
        "ST_REMOVESMALLPARTS", "ST_REVERSE", "ST_ROTATE", "ST_ROTATEZ", "ST_SCALE", "ST_SCROLL",
        "ST_SEGMENTIZE", "ST_SETPOINT", "ST_SETSRID", "ST_SHAREDPATHS", "ST_SHIFTLONGITUDE",
        "ST_SHORTESTLINE", "ST_SIMPLIFYPOLYGONHULL", "ST_SIMPLIFYPRESERVETOPOLOGY",
        "ST_SIMPLIFYVW", "ST_SNAP", "ST_SNAPTOGRID", "ST_SPLIT", "ST_SQUARE", "ST_SQUAREGRID",
        "ST_SUBDIVIDE", "ST_SUBDIVIDEROWS", "ST_SUMMARY", "ST_SWAPORDINATES",
        "ST_SYMMETRICDIFFERENCE", "ST_TILEENVELOPE", "ST_TRANSFORMPIPELINE", "ST_TRANSLATE",
        "ST_TRANSSCALE", "ST_TRIANGULATEPOLYGON", "ST_UNARYUNION", "ST_UNIONAGG",
        "ST_VORONOILINES", "ST_VORONOIPOLYGONS", "ST_WKBTOSQL", "ST_WKTTOSQL", "ST_WRAPX",
        "ST_XMAX", "ST_XMIN", "ST_XSIZE", "ST_YMAX", "ST_YMIN", "ST_YSIZE",
    },
    "expression_contract.rs": CONSTRUCTIVE_SPATIAL,
    "sort_group_contract.rs": {"PERCENTILE_CONT"},
    "mysql80_compat_binlog_multi.rs": {"WAIT_FOR_EXECUTED_GTID_SET", "SOURCE_POS_WAIT", "MASTER_POS_WAIT"},
    "sm_crypto.rs": {'SM4_GCM_DECRYPT', 'SM2_DECRYPT', 'SM4_DECRYPT', 'SM2_SIGN', 'SM3', 'SM4_GCM_ENCRYPT', 'SM2_ENCRYPT', 'SM2_VERIFY', 'SM4_ENCRYPT'},
    "prime_functions.rs": {"IS_PRIME", "PRIME", "PRIME_FACTORS"},
    "ai.rs": {"AI_GENERATE", "AI_GENERATE_DETAIL", "AI_EMBED", "AI_EMBED_DETAIL"},
    "xml_functions.rs": {"EXTRACTVALUE", "UPDATEXML"},
    "rls.rs": {"RLS_CONTEXT"},
    "fulltext.rs": {"BM25F", "FT_EXPLAIN", "FT_HIGHLIGHT", "FT_TOKENS", "FT_TOKEN_TRACE"},
    "vector_datatypes.rs": {
        "VECTOR_DATATYPE", "VECTOR_FROM_BINARY", "VECTOR_TO_BINARY", "JACCARD_DISTANCE",
    },
    "vector_quality.rs": {"HAMMING_DISTANCE"},
}


def names_from_const(path: Path, const_name: str) -> set[str]:
    text = path.read_text()
    block = text[text.index(f"const {const_name}") :]
    block = block[: block.index("];")]
    return set(re.findall(r'"([A-Z0-9_]+)"', block))


def registered_names() -> set[str]:
    expr = (ROOT / "src/engine/expr.rs").read_text()
    body = expr[
        expr.index("pub(crate) fn eval_function") : expr.index(
            "\npub(crate) fn expect_arg_count"
        )
    ]
    scalar: set[str] = set()
    # rustfmt splits long match arms across several lines. Collect all
    # alternatives up to the arrow, including those on continuation lines.
    arms = re.finditer(r'^        ("[A-Z0-9_]+"(?:\s+\|\s+"[A-Z0-9_]+")*) =>', body, re.M)
    for match in arms:
        scalar.update(re.findall(r'"([A-Z0-9_]+)"', match.group(1)))
    scalar = {
        name for name in scalar if not name.startswith("__")
    } - INTERNAL_SCALAR_NAMES
    # Transcendental functions dispatch through the shared math registry before
    # the scalar match; keep this inventory tied to its from_name mapping.
    math = (ROOT / "src/engine/expr/math.rs").read_text()
    math = math[math.index("fn from_name(") : math.index("\n    pub(crate) fn name(")]
    scalar.update(re.findall(r'"([A-Z0-9_]+)"\s*=>\s*Self::', math))

    geo_source = (ROOT / "src/engine/geo/sql.rs").read_text()
    geo_match = re.search(r"spatial_functions!\s*\{(.*?)\n\}", geo_source, re.S)
    if geo_match is None:
        raise ValueError("missing spatial_functions registry invocation")
    geo = set(re.findall(r'"([A-Z0-9_]+)"', geo_match.group(1)))
    vector = names_from_const(ROOT / "src/engine/vector/sql.rs", "VEC_FUNCTIONS")

    convert = (ROOT / "src/parser/convert.rs").read_text()
    # Table functions, standalone schema operations and spatial windows
    # have separate dispatch sites outside the scalar registry.
    geo.update(names_from_const(ROOT / "src/parser/convert.rs", "SPATIAL_SELECTORS"))
    parser = (ROOT / "src/parser.rs").read_text()
    ddl = parser.split("fn flatgeobuf_ddl(", 1)[1].split("\n}", 1)[0]
    geo.update(re.findall(r'eq_ignore_ascii_case\("(ST_[A-Z0-9_]+)"\)', ddl))
    window = (ROOT / "src/engine/executor/dispatch/window.rs").read_text()
    partition = window.split("fn evaluate_window_per_partition_inner(", 1)[1].split("\n}", 1)[0]
    geo.update(re.findall(r'"(ST_[A-Z0-9_]+)"', partition))
    aggregate_block = convert[convert.index("pub fn is_aggregate_function") :]
    aggregate_block = aggregate_block[: aggregate_block.index("\n}")]
    aggregate = set(re.findall(r'"([A-Z0-9_]+)"', aggregate_block))
    aggregate.discard("__HIDDEN_FIRST_VALUE")
    # These handlers dispatch before the scalar match and must not disappear
    # from the inventory merely because they have a separate implementation.
    ai_source = (ROOT / "src/engine/ai/runtime.rs").read_text()
    ai_body = ai_source.split("pub(crate) fn is_function(", 1)[1].split("\n}", 1)[0]
    ai = set(re.findall(r'"(AI_[A-Z_]+)"', ai_body))
    xml_source = (ROOT / "src/engine/expr/xml.rs").read_text()
    xml_body = xml_source.split("pub(crate) fn is_xml(", 1)[1].split("\n}", 1)[0]
    xml = set(re.findall(r'"([A-Z_]+)"', xml_body))
    prime_source = (ROOT / "src/engine/expr/prime.rs").read_text()
    prime_body = prime_source.split("pub(crate) fn is_function(", 1)[1].split("\n}", 1)[0]
    prime = set(re.findall(r'"([A-Z_]+)"', prime_body))
    return scalar | geo | vector | aggregate | WINDOW_NAMES | ai | xml | prime


def documented_names() -> set[str]:
    names: set[str] = set()
    for path in DOC_ROOT.glob("*/README.md"):
        names.update(re.findall(
            r'^(?:\| |[-*] )\[`?([A-Z][A-Z0-9_]*)`?\]', path.read_text(), re.M
        ))
    return names


def check_documentation_pages(errors: list[str]) -> None:
    linked: set[Path] = set()
    for index in DOC_ROOT.glob("*/README.md"):
        for name, destination in re.findall(
            r'^(?:\| |[-*] )\[`?([A-Z][A-Z0-9_]*)`?\]\(([^)]+)\)',
            index.read_text(), re.M,
        ):
            page = (index.parent / destination).resolve()
            linked.add(page)
            if not page.is_file():
                errors.append(f"{index}: missing function page {destination}")
            elif not re.match(rf"# `?{re.escape(name)}`?\s*\n", page.read_text()):
                errors.append(f"{page}: title does not match index name {name}")
    for page in DOC_ROOT.glob("*/*.md"):
        if page.name != "README.md" and page.resolve() not in linked:
            errors.append(f"{page}: function page is not linked by its category")


def integration_names(errors: list[str]) -> set[str]:
    names: set[str] = set()
    for filename, expected in INTEGRATION_SUITES.items():
        path = TEST_ROOT.parent / filename
        source = path.read_text()
        if "#[test]" not in source:
            errors.append(f"{path}: no integration tests")
        for name in expected:
            if not re.search(rf"\b{re.escape(name)}\s*\(", source, re.I):
                errors.append(f"{path}: missing SQL coverage for {name}")
        names.update(expected)
    return names


def test_names() -> list[str]:
    names = []
    for path in TEST_ROOT.glob("*.rs"):
        if path.name == "mod.rs":
            continue
        names.extend(
            re.findall(
                r'function_fixture_test!\(\s*[a-z0-9_]+,\s*"([A-Z][A-Z0-9_]*)",\s*FIXTURE\s*\);',
                path.read_text(),
                re.S,
            )
        )
    return names


def fixture_functions(errors: list[str]) -> dict[str, dict[str, object]]:
    functions: dict[str, dict[str, object]] = {}
    for path in sorted(FIXTURE_ROOT.glob("*.json")):
        fixture = json.loads(path.read_text())
        if fixture.get("schema_version") != 1:
            errors.append(f"{path}: schema_version must be 1")
        if fixture.get("mysql_version") != "8.0.46":
            errors.append(f"{path}: mysql_version must be 8.0.46")
        for function in fixture.get("functions", []):
            name = function.get("name")
            if name in functions:
                errors.append(f"duplicate fixture function {name}")
            functions[name] = function
    return functions


def required_tags(profile: str) -> set[str]:
    if profile == "alias":
        return {"nominal", "metadata", "boundary", "invalid", "wrong_arity"}
    if profile == "no_arg":
        return {"nominal", "metadata", "boundary", "invalid", "wrong_arity"}
    if profile in {"aggregate", "window"}:
        return {"nominal", "metadata", "null", "boundary", "invalid"}
    if profile == "stateful":
        return {"nominal", "metadata", "boundary", "invalid"}
    return {"nominal", "metadata", "null", "boundary", "invalid", "column"}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--check", action="store_true", help="fail on any mismatch")
    args = parser.parse_args()
    errors: list[str] = []
    registered = registered_names()
    documented = documented_names()
    tests = test_names()
    fixtures = fixture_functions(errors)
    check_documentation_pages(errors)
    # External HTTP functions have deterministic loopback integration tests,
    # rather than MySQL oracle fixtures (MySQL has no corresponding functions).
    catalog = (ROOT / "src/engine/builtin_catalog.rs").read_text()
    external = set(re.findall(r'\("(HTTP_[A-Z_]+)",\s*"http_[a-z_]+"\)', catalog))
    registered |= external
    registered |= set(re.findall(r'\("(SM[234](?:_[A-Z]+)*)",\s*"sm[234][a-z_]*"\)', catalog))
    external_tests = names_from_const(ROOT / "src/engine/executor/tests/http.rs", "HTTP_TEST_FUNCTIONS")
    if external_tests != external:
        errors.append("HTTP function registrations and live integration coverage differ")
    if not external.issubset(documented):
        errors.append("HTTP function documentation is incomplete")
    integration = integration_names(errors) | external

    if len(tests) != len(set(tests)):
        errors.append("duplicate function_fixture_test invocation")
    surfaces = {
        "registered": registered,
        "documented": documented,
        "tests": set(tests) | integration,
        "fixtures or integration": set(fixtures) | integration,
    }
    union = set().union(*surfaces.values())
    for label, names in surfaces.items():
        missing = sorted(union - names)
        extra = sorted(names - union)
        if missing:
            errors.append(f"{label} missing: {' '.join(missing)}")
        if extra:
            errors.append(f"{label} extra: {' '.join(extra)}")

    for name, function in fixtures.items():
        cases = function.get("cases", [])
        ids = [case.get("id") for case in cases]
        if len(ids) != len(set(ids)):
            errors.append(f"{name}: duplicate case id")
        tags = {tag for case in cases for tag in case.get("tags", [])}
        required = required_tags(str(function.get("profile", "")))
        if missing := sorted(required - tags):
            errors.append(f"{name}: missing tags {' '.join(missing)}")
        if function.get("profile") == "alias" and not function.get("canonical"):
            errors.append(f"{name}: alias lacks canonical function")
        for case in cases:
            if case.get("expected", {}).get("status") == "uncaptured":
                errors.append(f"{name}/{case.get('id')}: oracle outcome is uncaptured")
            for probe in ("mysql_probe", "wb_probe"):
                if case.get(probe, {}).get("status") not in {"ok", "error"}:
                    errors.append(f"{name}/{case.get('id')}: missing {probe} outcome")
            if "table_input" in case.get("tags", []):
                if not case.get("setup") or not case.get("cleanup"):
                    errors.append(f"{name}/{case.get('id')}: table case lacks setup or cleanup")
                if not case.get("expected", {}).get("column_types"):
                    errors.append(f"{name}/{case.get('id')}: table case lacks internal result types")
            comparison = case.get("comparison", "exact")
            if comparison != "exact" and not case.get("difference_reason"):
                errors.append(
                    f"{name}/{case.get('id')}: {comparison} comparison lacks a reason"
                )
            if "metadata" in case.get("tags", []):
                metadata_comparison = case.get("metadata_comparison", "exact")
                if metadata_comparison != "exact" and not case.get(
                    "metadata_difference_reason"
                ):
                    errors.append(
                        f"{name}/{case.get('id')}: metadata contract lacks a reason"
                    )
                if (
                    case.get("comparison") != "offline_contract"
                    and case.get("wb_probe", {}).get("status") == "ok"
                    and not case.get("wb_probe", {}).get("columns")
                ):
                    errors.append(
                        f"{name}/{case.get('id')}: missing captured wodenbase column metadata"
                    )

    print(
        f"registered={len(registered)} documented={len(documented)} "
        f"fixtures={len(fixtures)} tests={len(tests)} "
        f"integration={len(integration)} errors={len(errors)}"
    )
    for error in errors:
        print(f"ERROR: {error}")
    return 1 if errors and args.check else 0


if __name__ == "__main__":
    raise SystemExit(main())
