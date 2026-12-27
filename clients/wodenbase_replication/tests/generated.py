"""Compare generated values, ordinal positions and destructive-load preflight."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql

DDL = """
CREATE TABLE calc(
  id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
  amount INT,
  twice INT GENERATED ALWAYS AS (amount*2) STORED,
  txt VARCHAR(60) COLLATE utf8mb4_bin,
  next_n INT AS(twice+1) VIRTUAL,
  tag VARBINARY(160) AS(UNHEX(HEX(txt))) VIRTUAL,
  y FLOAT AS(amount/3) STORED,
  z DECIMAL(20,3) AS(amount * 0.125) VIRTUAL,
  j JSON AS(JSON_ARRAY(amount,txt)) VIRTUAL,
  KEY ix(twice));
INSERT INTO calc(id,amount,txt) VALUES
  (1,4,'ABC'),(2,8,'中文'),(3,NULL,NULL),(4,-9,'INSERT INTO `calc`, (x)'),
  (5,0,''),(6,1,'é');
CREATE TABLE defaults_only(z INT AS (42) STORED, n INT AS(NULL) VIRTUAL);
INSERT INTO defaults_only () VALUES (),(),(),(),();
CREATE TABLE empty_defaults(z INT AS(9) VIRTUAL);
"""

QUERY = """SELECT id,amount,twice,HEX(txt),next_n,HEX(tag),CAST(y AS DOUBLE),z,j FROM calc ORDER BY id;
SELECT COUNT(*),SUM(z),COUNT(n) FROM defaults_only;
SELECT COUNT(*) FROM empty_defaults;
SELECT id FROM calc WHERE twice=16;
SELECT COLUMN_NAME FROM information_schema.columns WHERE table_schema=DATABASE() AND table_name='calc' ORDER BY ordinal_position;"""

PADDED = """CREATE TABLE padded(id INT PRIMARY KEY,c CHAR(8),n INT AS(CHAR_LENGTH(c)) STORED);
SET SESSION sql_mode='PAD_CHAR_TO_FULL_LENGTH';
INSERT INTO padded(id,c) VALUES (1,'A');
SET SESSION sql_mode='';
INSERT INTO padded(id,c) VALUES (2,'A');"""


def run(mysql, wb, root):
    if mysql == wb:
        raise ValueError("Use two distinct disposable servers")
    ports = {"mysql": mysql, "wb": wb}
    pw = {k: os.getenv("WR_" + k.upper() + "_PASSWORD", "") for k in ports}
    db = "wr_calc_" + secrets.token_hex(5)
    sibling = db + "_first"

    def q(e, stmt, use=True):
        return sql(ports[e], pw[e], (f"USE {db};" if use else "") + stmt)

    def cmd(e, op, d, *opts, error=None):
        result = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "3", "--dir", d, *opts],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=pw[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error:
            if not result.returncode or error not in result.stderr:
                raise AssertionError(f"{op} wanted {error}: {result.stderr[-1800:]}")
        elif result.returncode:
            raise RuntimeError(result.stderr[-1800:])

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {db};DROP DATABASE IF EXISTS {sibling}", False)

    def folders(src, tag):
        dirs = {}
        for fmt in ("csv", "sql", "parquet"):
            d = root / f"{src}-{tag}-{fmt}"
            cmd(
                src,
                "dump",
                d,
                "-D",
                db,
                "--format",
                fmt,
                "--chunk-rows",
                "2",
                "--users",
                "none",
            )
            m = json.loads((d / "manifest.json").read_text())
            assert m["version"] == 3
            if tag == "typed":
                tables = {t["name"]: t for t in m["tables"]}
                assert [v["name"] for v in tables["calc"]["columns"]] == [
                    "id",
                    "amount",
                    "txt",
                ]
                assert [v["ordinal"] for v in tables["calc"]["generated"]] == [
                    3,
                    5,
                    6,
                    7,
                    8,
                    9,
                ]
                assert not tables["defaults_only"]["columns"]
                assert tables["defaults_only"]["rows"] == 5
                assert not tables["empty_defaults"]["rows"]
                if fmt == "csv":
                    marks = []
                    for part in m["parts"]:
                        if m["tables"][part["table"]]["name"] == "defaults_only":
                            marks.extend(
                                (d / part["file"]["path"]).read_bytes().splitlines()
                            )
                    assert marks == [b"DEFAULT"] * 5
            cmd(src, "verify", d)
            dirs[fmt] = d
        dirs["fallback"] = dirs["csv"]
        return dirs

    for e in ports:
        if q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name IN ('{db}','{sibling}')",
            False,
        ):
            raise RuntimeError("existing fixture")
    try:
        for src in ports:
            q(src, f"CREATE DATABASE {db}; USE {db};" + DDL, False)
            expected = q(src, QUERY)
            assert "5\t210\t0\n0\n2\nid\namount\ntwice\ntxt\n" in expected
            dirs = folders(src, "typed")
            drop(src)
            for dst in ports:
                for fmt, d in dirs.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", d, *opts)
                    cmd(dst, "verify", d)
                    assert q(dst, QUERY) == expected
                    q(
                        dst,
                        "ALTER TABLE calc MODIFY twice INT GENERATED ALWAYS AS (amount*2) STORED AFTER txt",
                    )
                    cmd(dst, "verify", d, error="generated column definition mismatch")
                    cmd(
                        dst,
                        "load",
                        d,
                        "--on-existing",
                        "truncate",
                        error="generated column definition mismatch",
                    )
                    assert q(dst, "SELECT COUNT(*) FROM calc") == "6"
                    cmd(dst, "load", d, "--on-existing", "drop", *opts)
                    assert q(dst, QUERY) == expected
                    q(dst, "UPDATE calc SET amount=73 WHERE id=1")
                    path = d / "manifest.json"
                    original = path.read_bytes()
                    try:
                        for bad in ("ordinal", "missing"):
                            m = json.loads(original)
                            cols = next(t for t in m["tables"] if t["name"] == "calc")[
                                "generated"
                            ]
                            if bad == "ordinal":
                                cols[0]["ordinal"] = 1
                            else:
                                cols.pop()
                            path.write_text(json.dumps(m))
                            cmd(
                                dst,
                                "load",
                                d,
                                "--on-existing",
                                "drop",
                                error="generated column",
                            )
                            assert q(dst, "SELECT twice FROM calc WHERE id=1") == "146"
                    finally:
                        path.write_bytes(original)
                    cmd(dst, "load", d, "--on-existing", "truncate", *opts)
                    cmd(dst, "verify", d)
                    assert q(dst, QUERY) == expected
                    q(
                        dst,
                        "DELETE FROM calc WHERE id>1;UPDATE calc SET id=11 WHERE id=1;DELETE FROM defaults_only",
                    )
                    cmd(dst, "load", d, "--on-existing", "append", *opts)
                    assert q(dst, "SELECT COUNT(*),SUM(twice) FROM calc") == "7\t16"
                    drop(dst)
                    print(
                        json.dumps(
                            {
                                "case": "typed",
                                "source": src,
                                "target": dst,
                                "format": fmt,
                                "status": "ok",
                            }
                        ),
                        flush=True,
                    )

        q("mysql", f"CREATE DATABASE {db};USE {db};" + PADDED, False)
        assert q("mysql", "SELECT n FROM padded ORDER BY id") == "8\n1"
        dirs = folders("mysql", "mode")
        q(
            "mysql",
            f"CREATE DATABASE {sibling};CREATE TABLE {sibling}.marker(id INT PRIMARY KEY);INSERT INTO {sibling}.marker VALUES(1)",
            False,
        )
        first = root / "marker"
        cmd("mysql", "dump", first, "-D", sibling, "--users", "none")
        drop("mysql")
        for dst in ports:
            q(
                dst,
                f"""CREATE DATABASE {sibling};CREATE TABLE {sibling}.marker(id INT PRIMARY KEY);INSERT INTO {sibling}.marker VALUES(73);
CREATE DATABASE {db};USE {db};CREATE TABLE padded(id INT PRIMARY KEY,c CHAR(8),n INT AS(CHAR_LENGTH(c)) STORED);
INSERT INTO padded(id,c) VALUES(1,'A'),(2,'A')""",
                False,
            )
            for fmt, d in dirs.items():
                cmd(dst, "verify", d, error="content mismatch")
                for policy in ("drop", "truncate", "append"):
                    cmd(
                        dst,
                        "load",
                        first,
                        "--dir",
                        d,
                        "--on-existing",
                        policy,
                        *(["--no-local-infile"] if fmt == "fallback" else []),
                        error="generated column preflight mismatch",
                    )
                    assert (
                        q(
                            dst,
                            f"SELECT id FROM {sibling}.marker;SELECT n FROM padded ORDER BY id",
                        )
                        == "73\n1\n1"
                    )
                print(
                    json.dumps(
                        {
                            "case": "mode",
                            "source": "mysql",
                            "target": dst,
                            "format": fmt,
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
    finally:
        for e in ports:
            drop(e)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
