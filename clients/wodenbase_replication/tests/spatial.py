"""Spatial transfers between two disposable servers, including MySQL SRS DDL."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql

FORMATS = ("csv", "parquet", "sql", "fallback")
SCHEMA = """
CREATE TABLE geom(id INT PRIMARY KEY,g GEOMETRY);
INSERT INTO geom SELECT SRS_ID,ST_GeomFromText('POINT(1 2)',SRS_ID)
FROM information_schema.st_spatial_reference_systems;
CREATE TABLE regions(id INT PRIMARY KEY,p POINT NOT NULL SRID 0,SPATIAL INDEX sp(p));
INSERT INTO regions VALUES(1,ST_GeomFromText('POINT(12 45)')),(2,ST_GeomFromText('POINT(-20 -75)'));
CREATE TABLE special(id INT PRIMARY KEY,p POINT NOT NULL SRID 4326,g GEOMETRY, SPATIAL INDEX sp(p));
INSERT INTO special VALUES
(1,ST_GeomFromText('POINT(12 45)',4326),ST_GeomFromText('GEOMETRYCOLLECTION EMPTY')),
(2,ST_GeomFromText('POINT(179 -89)',4326,'axis-order=long-lat'),
   ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 2),GEOMETRYCOLLECTION(POINT(0 0)))')),
(3,ST_GeomFromText('POINT(-20 -75)',4326),NULL);
CREATE TABLE freeindex(id INT PRIMARY KEY,p POINT NOT NULL,SPATIAL KEY sp(p));
INSERT INTO freeindex VALUES(1,POINT(1,2)),(2,ST_GeomFromText('POINT(10 110)',4326));
CREATE TABLE empty_map(id INT PRIMARY KEY,p POINT SRID 3857);
CREATE TABLE gen(id INT PRIMARY KEY,p POINT GENERATED ALWAYS AS (ST_GeomFromText('POINT(12 45)',4326)) STORED SRID 4326);
INSERT INTO gen(id) VALUES(1);
"""
SRS = "information_schema.st_spatial_reference_systems"


def run(mysql, wb, root):
    assert mysql != wb
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    suffix = secrets.token_hex(6)
    db, peer = "wr_geo_" + suffix, "wr_maps_" + suffix
    srid = 1000000000 + secrets.randbelow(900000000)
    other = srid + 1

    def q(e, stmt):
        return sql(ports[e], passwords[e], "SET NAMES utf8mb4;" + stmt)

    def clean(e):
        q(e, f"DROP DATABASE IF EXISTS {db}; DROP DATABASE IF EXISTS {peer}")

    def cmd(e, op, path, *args, error=None):
        r = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "3", "--dir", path, *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )
        if error:
            assert r.returncode and error in r.stderr, (error, r.stderr[-1800:])
            assert "DROP TABLE" not in r.stderr and "TRUNCATE TABLE" not in r.stderr
        elif r.returncode:
            raise RuntimeError(r.stderr[-1800:])
        return r.stderr

    def dumps(e, label, group=False):
        output = {}
        for fmt in FORMATS[:-1]:
            a = root / f"{label}-{fmt}"
            opts = ["-D", peer, "--dir", str(a) + "-peer"] if group else []
            cmd(
                e,
                "dump",
                a,
                "-D",
                db,
                "--users",
                "none",
                "--format",
                fmt,
                "--chunk-rows",
                "547",
                *opts,
            )
            cmd(e, "verify", a)
            output[fmt] = a
        output["fallback"] = output["csv"]
        return output

    def report(case, src, dst, fmt):
        print(
            json.dumps(
                {
                    "source": src,
                    "target": dst,
                    "case": case,
                    "format": fmt,
                    "status": "ok",
                }
            ),
            flush=True,
        )

    def snapshot(e):
        return q(
            e,
            f"SELECT id,ST_SRID(g),HEX(g),HEX(ST_AsWKB(g)) FROM {db}.geom ORDER BY id; SELECT id,HEX(p),HEX(g) FROM {db}.special ORDER BY id",
        )

    def check(e):
        assert (
            q(e, f"SELECT ST_Longitude(p),ST_Latitude(p) FROM {db}.special ORDER BY id")
            == "45\t12\n179\t-89\n-75\t-20"
        )
        assert q(e, f"SELECT ST_Longitude(p),ST_Latitude(p) FROM {db}.gen") == "45\t12"
        assert q(e, f"SELECT id,ST_SRID(p),HEX(p) FROM {db}.freeindex ORDER BY id") == (
            "1\t0\t000000000101000000000000000000F03F0000000000000040\n"
            "2\t4326\tE610000001010000000000000000805B400000000000002440"
        )
        assert (
            q(
                e,
                f"SELECT INDEX_TYPE FROM information_schema.statistics WHERE TABLE_SCHEMA='{db}' AND TABLE_NAME='freeindex' AND INDEX_NAME='sp'",
            )
            == "SPATIAL"
        )
        for hint in ("FORCE INDEX(sp)", "IGNORE INDEX(sp)"):
            assert (
                q(
                    e,
                    f"SELECT id FROM {db}.regions {hint} WHERE MBRContains(ST_GeomFromText('POLYGON((11 44,11 46,13 46,13 44,11 44))'),p)",
                )
                == "1"
            )

    def systems():
        return q(
            "mysql",
            f"SELECT SRS_ID,SRS_NAME,DEFINITION,ORGANIZATION,ORGANIZATION_COORDSYS_ID,DESCRIPTION FROM {SRS} WHERE SRS_ID IN({srid},{other}) ORDER BY SRS_ID",
        )

    def drop_systems():
        for n in (srid, other):
            q("mysql", f"DROP SPATIAL REFERENCE SYSTEM IF EXISTS {n}")

    def markers(e):
        q(
            e,
            f"CREATE DATABASE {db}; CREATE DATABASE {peer}; CREATE TABLE {db}.t(id INT PRIMARY KEY,g GEOMETRY); INSERT INTO {db}.t VALUES(71,NULL); CREATE TABLE {peer}.s(id INT PRIMARY KEY); INSERT INTO {peer}.s VALUES(72)",
        )

    def intact(e):
        assert q(e, f"SELECT id FROM {db}.t; SELECT id FROM {peer}.s") == "71\n72"

    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db}','{peer}')",
        )
    assert not systems()
    try:
        expected = None
        for src in ports:
            q(src, f"CREATE DATABASE {db};USE {db};" + SCHEMA)
            check(src)
            image = snapshot(src)
            if expected is None:
                expected = image
            assert image == expected
            ids = {int(n) for n in q(src, f"SELECT SRS_ID FROM {SRS}").splitlines()}
            assert len(ids) >= 5152 and len(image.splitlines()) == len(ids) + 3
            files = dumps(src, src)
            clean(src)
            for fmt, a in files.items():
                info = json.loads((a / "manifest.json").read_text())["spatial"]
                assert set(info["refs"]["tables"]["geom"]) == ids
                assert info["refs"]["tables"]["empty_map"] == [3857]
                assert info["refs"]["tables"]["gen"] == [4326]
                assert info["refs"]["tables"]["regions"] == [0]
                assert set(map(int, info["systems"])) == ids
                assert (a / "schema/spatial.sql").read_text().count(
                    "CREATE SPATIAL REFERENCE SYSTEM "
                ) == len(ids) - 1
                for dst in ports:
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    result = cmd(dst, "load", a, *opts)
                    if dst == "mysql":
                        assert "DDL warning 3674" in result
                    assert snapshot(dst) == expected
                    check(dst)
                    cmd(dst, "verify", a)
                    q(
                        dst,
                        f"UPDATE {db}.special SET p=ST_GeomFromText('POINT(45 12)',4326) WHERE id=1",
                    )
                    cmd(dst, "verify", a, error="content mismatch")
                    clean(dst)
                    report("catalog", src, dst, fmt)

        base = q("mysql", f"SELECT DEFINITION FROM {SRS} WHERE SRS_ID=4326")
        flipped = base.replace(
            'AXIS["Lat",NORTH],AXIS["Lon",EAST]', 'AXIS["Lon",EAST],AXIS["Lat",NORTH]'
        )
        assert base != flipped

        def create(n, wkt):
            q(
                "mysql",
                f"CREATE SPATIAL REFERENCE SYSTEM {n} NAME 'Geo {n}' DEFINITION '{wkt}' ORGANIZATION 'WR' IDENTIFIED BY {n} DESCRIPTION 'North''s reference'",
            )

        create(srid, base)
        create(other, base)
        originals = systems()
        q(
            "mysql",
            f"CREATE DATABASE {db};CREATE TABLE {db}.t(id INT PRIMARY KEY,g GEOMETRY); INSERT INTO {db}.t VALUES(1,ST_GeomFromText('POINT(12 45)',{srid}));CREATE DATABASE {peer}; CREATE TABLE {peer}.s(id INT PRIMARY KEY);INSERT INTO {peer}.s VALUES(1); CREATE TABLE {peer}.empty_map(p POINT SRID {other})",
        )
        files = dumps("mysql", "custom", True)
        clean("mysql")
        drop_systems()
        for fmt, a in files.items():
            sibling = str(a) + "-peer"
            group = ["--dir", sibling, "--on-existing", "drop"]
            flags = ["--no-local-infile"] if fmt == "fallback" else []
            for dst in ports:
                markers(dst)
                for policy in ("drop", "truncate", "append"):
                    cmd(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        policy,
                        *flags,
                        error=f"missing spatial reference system {srid}",
                    )
                    intact(dst)
                cmd(dst, "load", a, "--on-existing", "skip", *flags)
                intact(dst)
                cmd(
                    dst,
                    "load",
                    a,
                    *group,
                    *flags,
                    error="missing spatial reference system",
                )
                intact(dst)
                if dst == "wb":
                    cmd(
                        dst,
                        "load",
                        a,
                        *group,
                        "--create-missing-srs",
                        error="missing spatial reference system",
                    )
                    intact(dst)
                    clean(dst)
                    report("missing", "mysql", "reject-wb", fmt)
            assert not systems()
            create(other, flipped)
            cmd(
                "mysql",
                "load",
                a,
                *group,
                "--create-missing-srs",
                error=f"spatial reference system {other} differs",
            )
            assert systems().startswith(str(other) + "\t")
            intact("mysql")
            drop_systems()
            create(srid, flipped)
            q(
                "mysql",
                f"UPDATE {db}.t SET id=1,g=ST_GeomFromText('POINT(12 45)',{srid})",
            )
            assert (
                q("mysql", f"SELECT ST_Longitude(g),ST_Latitude(g) FROM {db}.t")
                == "12\t45"
            )
            cmd("mysql", "verify", a, error=f"spatial reference system {srid} differs")
            cmd(
                "mysql",
                "load",
                a,
                *group,
                "--create-missing-srs",
                error=f"spatial reference system {srid} differs",
            )
            drop_systems()
            cfg = root / "srs.toml"
            cfg.write_text("[load]\ncreate-missing-srs=true\n")
            create_opts = (
                ["--config", cfg] if fmt == "sql" else ["--create-missing-srs"]
            )
            cmd("mysql", "load", a, *group, *create_opts, *flags)
            assert systems() == originals
            assert (
                q("mysql", f"SELECT ST_Longitude(g),ST_Latitude(g) FROM {db}.t")
                == "45\t12"
            )
            cmd("mysql", "verify", a, "--dir", sibling)
            cmd("mysql", "load", a, *group, *flags)
            assert systems() == originals
            clean("mysql")
            drop_systems()
            report("custom", "mysql", "mysql", fmt)
        a = files["csv"]
        markers("mysql")
        path = a / "manifest.json"
        previous = path.read_bytes()
        manifest = json.loads(previous)
        meta = manifest.pop("spatial")
        path.write_text(json.dumps(manifest))
        cmd(
            "mysql",
            "load",
            a,
            "--on-existing",
            "drop",
            error="missing spatial reference metadata",
        )
        intact("mysql")
        manifest["spatial"] = meta
        meta["systems"][str(srid)]["definition"] = flipped
        path.write_text(json.dumps(manifest))
        cmd(
            "mysql",
            "load",
            a,
            "--on-existing",
            "drop",
            "--create-missing-srs",
            error="spatial reference metadata checksum mismatch",
        )
        intact("mysql")
        path.write_bytes(previous)
        (a / "schema/spatial.sql").write_text("SELECT 1;\n")
        cmd(
            "mysql",
            "load",
            a,
            "--on-existing",
            "drop",
            "--create-missing-srs",
            error="checksum mismatch",
        )
        intact("mysql")
        assert not systems()
        report("integrity", "mysql", "mysql", "csv")
    finally:
        for e in ports:
            clean(e)
        drop_systems()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
