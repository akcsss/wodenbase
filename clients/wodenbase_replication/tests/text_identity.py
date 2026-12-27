"""Byte aliases, same bytes with different characters, and protected groups."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql


def run(mysql, wb, root):
    assert mysql != wb
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    suffix = secrets.token_hex(5)
    db = "wr_native_" + suffix
    peer = "wr_sibling_" + suffix

    def q(e, stmt):
        return sql(ports[e], passwords[e], stmt)

    def clean(e):
        q(e, f"DROP DATABASE IF EXISTS {db};DROP DATABASE IF EXISTS {peer}")

    def cmd(e, op, path, *opts, error=None):
        r = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--dir", path, "--threads", "3", *opts],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error:
            assert r.returncode and error in r.stderr, (error, r.stderr[-1800:])
        elif r.returncode:
            raise RuntimeError(r.stderr[-1800:])

    def read(e):
        return q(
            e, f"SELECT id,HEX(v),HEX(CONVERT(v USING utf8mb4)) FROM {db}.t ORDER BY id"
        )

    def protected(e):
        assert q(e, f"SELECT id FROM {db}.t") == "71"
        assert q(e, f"SELECT id FROM {peer}.other") == "72"

    cases = [
        (
            "mysql",
            "cp932",
            "(1,X'EEEF'),(2,X'8790'),(3,X'FA40'),(4,X'81E0')",
            "1\tEEEF\tE285B0\n2\t8790\tE28992\n3\tFA40\tE285B0\n4\t81E0\tE28992",
            "UPDATE {db}.t SET v=X'FA40' WHERE id=1",
        ),
        (
            "mysql",
            "sjis",
            "(1,X'815F'),(2,X'5C')",
            "1\t815F\t5C\n2\t5C\t5C",
            "UPDATE {db}.t SET v=X'5C' WHERE id=1",
        ),
        (
            "wb",
            "sjis",
            "(1,'～'),(2,'〜'),(3,'X'),(4,NULL)",
            "1\t8160\tEFBD9E\n2\t8160\tE3809C\n3\t58\t58\n4\tNULL\tNULL",
            "UPDATE {db}.t SET v='〜' WHERE id=1",
        ),
    ]
    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db}','{peer}')",
        )
    try:
        for src, cs, rows, expected, change in cases:
            other = "mysql" if src == "wb" else "wb"
            schema = f"CREATE DATABASE {db}; CREATE TABLE {db}.t(id INT PRIMARY KEY,v VARCHAR(16) CHARACTER SET {cs}); CREATE DATABASE {peer}; CREATE TABLE {peer}.other(id INT PRIMARY KEY);"
            q(
                src,
                schema
                + f"INSERT INTO {db}.t VALUES{rows}; INSERT INTO {peer}.other VALUES(1)",
            )
            assert read(src) == expected, read(src)
            dirs = {}
            for fmt in ("csv", "parquet", "sql"):
                a = root / f"{src}-{cs}-{fmt}"
                b = root / f"{src}-{cs}-{fmt}-peer"
                cmd(
                    src,
                    "dump",
                    a,
                    "-D",
                    db,
                    "-D",
                    peer,
                    "--dir",
                    b,
                    "--format",
                    fmt,
                    "--chunk-rows",
                    "1",
                    "--users",
                    "none",
                )
                m = json.loads((a / "manifest.json").read_text())
                assert sum(p.get("text_aliases", False) for p in m["parts"]) == (
                    1 if src == "wb" else 0
                ), m["parts"]
                cmd(src, "verify", a)
                dirs[fmt] = (a, b)
            dirs["fallback"] = dirs["csv"]
            clean(src)
            for fmt, (a, b) in dirs.items():
                opts = ["--no-local-infile"] if fmt == "fallback" else []
                cmd(src, "load", a, *opts)
                assert read(src) == expected, read(src)
                cmd(src, "verify", a)
                q(src, change.format(db=db))
                assert read(src) != expected
                cmd(src, "verify", a, error="content mismatch")
                cmd(src, "load", a, "--on-existing", "drop", *opts)
                assert read(src) == expected
                clean(src)
                q(
                    other,
                    schema
                    + f"INSERT INTO {db}.t VALUES(71,'safe'); INSERT INTO {peer}.other VALUES(72)",
                )
                for policy in ("drop", "truncate", "append"):
                    cmd(
                        other,
                        "load",
                        b,
                        "--dir",
                        a,
                        "--on-existing",
                        policy,
                        *opts,
                        error="text encoding",
                    )
                    protected(other)
                if src == "wb":
                    path = a / "manifest.json"
                    original = path.read_bytes()
                    try:
                        m = json.loads(original)
                        next(p for p in m["parts"] if p.get("text_aliases"))[
                            "text_aliases"
                        ] = False
                        path.write_text(json.dumps(m))
                        cmd(
                            other,
                            "load",
                            a,
                            "--on-existing",
                            "drop",
                            error="text encoding metadata checksum mismatch",
                        )
                        protected(other)
                    finally:
                        path.write_bytes(original)
                clean(other)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "charset": cs,
                            "format": fmt,
                            "incompatible": other,
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
    finally:
        for e in ports:
            clean(e)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
