"""View dependency preflight, projection metadata and actual view DML."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql


def run(mysql, wb, root):
    if mysql == wb:
        raise ValueError("two disposable instances required")
    ports = {"mysql": mysql, "wb": wb}
    pw = {k: os.getenv("WR_" + k.upper() + "_PASSWORD", "") for k in ports}
    token = secrets.token_hex(5)
    app = "wr_views_" + token
    ref = "wr_ref_" + token

    def q(e, query):
        return sql(ports[e], pw[e], query)

    def fail_sql(e, query, code):
        p = subprocess.run(
            [
                os.getenv("MYSQL", "mysql"),
                "--no-defaults",
                "-h127.0.0.1",
                f"-P{ports[e]}",
                "-uroot",
                "-e",
                query,
            ],
            env=dict(os.environ, MYSQL_PWD=pw[e]),
            check=False,
            capture_output=True,
            text=True,
            timeout=30,
        )
        if not p.returncode or f"ERROR {code} " not in p.stderr:
            raise AssertionError((code, p.stderr))

    def wr(e, op, d, *args, error=None):
        p = subprocess.run(
            [WR, op, "--dir", d, "-P", str(ports[e]), "--threads", "4", *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=pw[e]),
            check=False,
            capture_output=True,
            text=True,
            timeout=90,
        )
        if error:
            if not p.returncode or error not in p.stderr:
                raise AssertionError(f"wanted {error}: {p.stderr[-1700:]}")
        elif p.returncode:
            raise RuntimeError(p.stderr[-1700:])

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {app};DROP DATABASE IF EXISTS {ref}")

    def marker(e):
        assert q(e, f"SELECT id FROM {app}.keep") == "71"

    def check(e):
        prefix = f"USE {app}; SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;"
        assert q(e, prefix + "SELECT * FROM a_output") == "4\t8\tok"
        assert q(e, prefix + "SELECT * FROM joined") == "1\tfirst\t8\tFIRST\t0"
        assert (
            q(
                e,
                prefix
                + f"SELECT COLUMN_NAME FROM information_schema.columns WHERE TABLE_SCHEMA='{app}' AND TABLE_NAME='z_base' ORDER BY ORDINAL_POSITION",
            )
            == "the_id\ntxt"
        )
        assert (
            q(
                e,
                prefix
                + f"SELECT SECURITY_TYPE,CHECK_OPTION,IS_UPDATABLE FROM information_schema.views WHERE TABLE_SCHEMA='{app}' AND TABLE_NAME='z_base'",
            )
            == "INVOKER\tLOCAL\tYES"
        )
        q(e, prefix + "UPDATE z_base SET txt='pass' WHERE the_id=4")
        assert q(e, f"SELECT x FROM {ref}.items") == "pass"
        fail_sql(e, prefix + "UPDATE z_base SET the_id=-1 WHERE the_id=4", 1369)
        q(e, prefix + "UPDATE z_base SET txt='ok' WHERE the_id=4")
        assert q(e, prefix + "SELECT * FROM a_output") == "4\t8\tok"
        q(
            e,
            prefix
            + "UPDATE joined SET raw_name=CONCAT(cap,'!') WHERE cap='FIRST' AND flag=0",
        )
        assert (
            q(e, prefix + "SELECT id,v FROM aa ORDER BY id") == "1\tFIRST!\n2\tsecond"
        )
        fail_sql(e, prefix + "UPDATE joined SET cap='bad' WHERE row_id=1", 1348)
        fail_sql(
            e, prefix + "UPDATE joined SET raw_name='oops',bid=9 WHERE row_id=1", 1393
        )
        assert q(e, prefix + "SELECT raw_name,bid FROM joined") == "FIRST!\t8"
        q(e, prefix + "UPDATE joined SET raw_name='first' WHERE row_id=1")

    seed = f"""CREATE DATABASE {app}; CREATE DATABASE {ref};
    USE {ref};
    SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
    CREATE TABLE items(id INT PRIMARY KEY,x VARCHAR(20));
    INSERT INTO items VALUES(4,'ok');
    CREATE FUNCTION in_ref(a INT) RETURNS INT DETERMINISTIC RETURN a*2;
    CREATE VIEW refv AS SELECT id,x FROM items;
    USE {app};
    CREATE TABLE keep(id INT PRIMARY KEY);
    INSERT INTO keep VALUES(1);
    CREATE TABLE aa(id INT PRIMARY KEY,v VARCHAR(20));
    CREATE TABLE bb(id INT PRIMARY KEY,aid INT);
    INSERT INTO aa VALUES(1,'first'),(2,'second');
    INSERT INTO bb VALUES(8,1);
    CREATE ALGORITHM=MERGE SQL SECURITY INVOKER VIEW z_base(the_id,txt) AS SELECT id,x FROM {ref}.refv WHERE id>0 WITH LOCAL CHECK OPTION;
    CREATE VIEW a_output AS SELECT the_id,{ref}.in_ref(the_id) AS n,txt FROM z_base;
    SET NAMES utf8mb4 COLLATE utf8mb4_bin;
    CREATE ALGORITHM=MERGE SQL SECURITY INVOKER VIEW joined AS SELECT a.id AS row_id,a.v AS raw_name,b.id AS bid,UPPER(a.v) AS cap,'a'='A' AS flag FROM aa a JOIN bb b ON a.id=b.aid WHERE a.id>0;"""
    for e in ports:
        if q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name IN ('{app}','{ref}')",
        ):
            raise RuntimeError("fixture already exists")
    try:
        for src in ports:
            q(src, seed)
            check(src)
            folders = {}
            for fmt in ("csv", "parquet", "sql"):
                a = root / f"{src}-{fmt}-app"
                b = root / f"{src}-{fmt}-ref"
                wr(
                    src,
                    "dump",
                    a,
                    "--dir",
                    b,
                    "-D",
                    app,
                    "-D",
                    ref,
                    "--users",
                    "none",
                    "--format",
                    fmt,
                )
                m = json.loads((a / "manifest.json").read_text())
                assert m["version"] == 3
                assert m["views"]["z_base"]["columns"] == ["the_id", "txt"]
                assert m["views"]["joined"]["updatable"]
                assert {
                    (d["database"], d["name"], d["kind"])
                    for d in m["views"]["a_output"]["dependencies"]
                } == {
                    (app, "z_base", "VIEW"),
                    (ref, "refv", "VIEW"),
                    (ref, "in_ref", "FUNCTION"),
                    (ref, "items", "TABLE"),
                }
                wr(src, "verify", a)
                folders[fmt] = (a, b)
            drop(src)
            folders["fallback"] = folders["csv"]
            for dst in ports:
                for fmt, (a, b) in folders.items():
                    options = ["--no-local-infile"] if fmt == "fallback" else []
                    q(
                        dst,
                        f"CREATE DATABASE {app};CREATE TABLE {app}.keep(id INT PRIMARY KEY);INSERT INTO {app}.keep VALUES(71)",
                    )
                    wr(dst, "load", a, "--on-existing", "drop", error="view dependency")
                    marker(dst)
                    path = a / "manifest.json"
                    saved = path.read_bytes()
                    try:
                        broken = json.loads(saved)
                        broken["views"]["a_output"]["dependencies"].clear()
                        path.write_text(json.dumps(broken))
                        wr(
                            dst,
                            "load",
                            a,
                            "--dir",
                            b,
                            "--on-existing",
                            "drop",
                            error="view metadata checksum mismatch",
                        )
                        marker(dst)
                    finally:
                        path.write_bytes(saved)
                    wr(dst, "load", a, "--dir", b, "--on-existing", "drop", *options)
                    check(dst)
                    wr(dst, "verify", b, "--dir", a)
                    q(
                        dst,
                        f"USE {ref}; DROP FUNCTION in_ref; CREATE FUNCTION in_ref(a INT) RETURNS INT DETERMINISTIC RETURN a*3",
                    )
                    assert q(dst, f"SELECT n FROM {app}.a_output") == "12"
                    wr(dst, "verify", a, error="view dependency mismatch")
                    q(dst, f"UPDATE {app}.keep SET id=71")
                    wr(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="view dependency mismatch",
                    )
                    marker(dst)
                    for policy in ("skip", "append", "truncate"):
                        wr(
                            dst,
                            "load",
                            a,
                            "--dir",
                            b,
                            "--on-existing",
                            policy,
                            error="definition mismatch",
                        )
                        marker(dst)
                    q(dst, f"USE {ref};DROP FUNCTION in_ref")
                    wr(dst, "load", a, "--on-existing", "drop", error="view dependency")
                    marker(dst)
                    q(
                        dst,
                        f"USE {ref}; CREATE FUNCTION in_ref(a INT) RETURNS INT DETERMINISTIC RETURN a*2; ALTER TABLE items MODIFY x VARCHAR(40)",
                    )
                    wr(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="view dependency mismatch",
                    )
                    marker(dst)
                    q(
                        dst,
                        f"USE {ref};ALTER TABLE items MODIFY x VARCHAR(20); ALTER VIEW refv AS SELECT id,x FROM items WHERE id<0",
                    )
                    wr(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="view dependency mismatch",
                    )
                    marker(dst)
                    wr(dst, "load", b, "--dir", a, "--on-existing", "drop", *options)
                    check(dst)
                    wr(dst, "verify", a, "--dir", b)
                    q(dst, f"DROP DATABASE {app}")
                    wr(dst, "load", a, *options)
                    check(dst)
                    wr(dst, "verify", a)
                    drop(dst)
                    print(
                        json.dumps(
                            {
                                "source": src,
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
    with tempfile.TemporaryDirectory() as temp:
        run(args.mysql, args.wb, Path(temp))
