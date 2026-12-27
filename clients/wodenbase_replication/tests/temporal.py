"""Temporal round trips on isolated servers with America/New_York installed."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from decimal import Decimal
from pathlib import Path

from benchmark import WR, sql

MODE = "SET sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES';"
UTC = "SET time_zone='+00:00';"
CALENDAR = """
CREATE TABLE calendar_t(id INT PRIMARY KEY,d DATE,dt DATETIME(6),ts TIMESTAMP(6) NULL,t TIME(6),y YEAR);
INSERT INTO calendar_t VALUES
(1,'2023-02-29','2024-04-31 15:00:00.000001','1970-01-01 00:00:01.000001','-00:00:00.000001',0),
(2,'0000-01-01','0000-00-00 00:00:00.000001','2038-01-19 03:14:07.999999','838:59:59',2155),
(3,'2024-00-15','0000-00-00 12:34:56.123456','0000-00-00 00:00:00','-838:59:59',1901),
(4,'0000-12-00','0000-12-00 23:59:59.999999',NULL,'00:00:00',NULL),
(5,'0001-01-01','0000-00-00 00:00:00','2024-11-03 05:30:00.123456',NULL,2024),
(6,'0000-00-00','2024-02-29 11:00:00','2024-11-03 06:30:00.123456',NULL,2024),
(7,NULL,NULL,'2024-03-10 06:59:59.999999',NULL,NULL),
(8,NULL,NULL,'2024-03-10 07:00:00',NULL,NULL);
CREATE TABLE defaults_t(id INT PRIMARY KEY,d DATE DEFAULT '2023-02-29',
 dt DATETIME(6) DEFAULT '2024-04-31 15:00:00.000001');
"""
EXPECTED = """1	2023-02-29	2024-04-31 15:00:00.000001	1970-01-01 00:00:01.000001	-00:00:00.000001	0000
2	0000-01-01	0000-00-00 00:00:00.000001	2038-01-19 03:14:07.999999	838:59:59.000000	2155
3	2024-00-15	0000-00-00 12:34:56.123456	0000-00-00 00:00:00.000000	-838:59:59.000000	1901
4	0000-12-00	0000-12-00 23:59:59.999999	NULL	00:00:00.000000	NULL
5	0001-01-01	0000-00-00 00:00:00.000000	2024-11-03 05:30:00.123456	NULL	2024
6	0000-00-00	2024-02-29 11:00:00.000000	2024-11-03 06:30:00.123456	NULL	2024
7	NULL	NULL	2024-03-10 06:59:59.999999	NULL	NULL
8	NULL	NULL	2024-03-10 07:00:00.000000	NULL	NULL"""
DST = [
    ("2024-11-03 01:30:00.123456", Decimal("1730611800.123456")),
    ("2024-11-03 01:30:00.123456", Decimal("1730615400.123456")),
    ("2024-03-10 01:59:59.999999", Decimal("1710053999.999999")),
    ("2024-03-10 03:00:00.000000", Decimal(1710054000)),
]


def run(mysql, wb, root):
    assert mysql != wb
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    suffix = secrets.token_hex(5)
    db, peer = "wr_clock_" + suffix, "wr_early_" + suffix

    def q(e, stmt):
        return sql(ports[e], passwords[e], UTC + stmt)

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
            assert "DROP TABLE" not in r.stderr and "TRUNCATE TABLE" not in r.stderr
        elif r.returncode:
            raise RuntimeError(r.stderr[-1800:])
        return r.stderr

    def check(e):
        actual = q(e, f"SELECT * FROM {db}.calendar_t ORDER BY id")
        assert actual == EXPECTED, actual
        dst = q(
            e,
            "SET time_zone='America/New_York';"
            + f"SELECT ts,UNIX_TIMESTAMP(ts) FROM {db}.calendar_t WHERE id>=5 ORDER BY id",
        )
        assert [
            (d, Decimal(n)) for d, n in (s.split("\t") for s in dst.splitlines())
        ] == DST, dst
        local = q(
            e,
            f"SET time_zone='+05:45'; SELECT ts FROM {db}.calendar_t WHERE id IN(5,6) ORDER BY id",
        )
        assert local == "2024-11-03 11:15:00.123456\n2024-11-03 12:15:00.123456"
        assert (
            q(
                e,
                MODE
                + f"INSERT INTO {db}.defaults_t(id) VALUES(1); SELECT d,dt FROM {db}.defaults_t; DELETE FROM {db}.defaults_t",
            )
            == "2023-02-29\t2024-04-31 15:00:00.000001"
        )

    def report(case, src, dst, fmt):
        print(
            json.dumps(
                {
                    "case": case,
                    "source": src,
                    "target": dst,
                    "format": fmt,
                    "status": "ok",
                }
            ),
            flush=True,
        )

    def dumps(src, name, group=False):
        files = {}
        for fmt in ("csv", "sql", "parquet"):
            path = root / f"{src}-{name}-{fmt}"
            extra = ["--dir", str(path) + "-peer", "-D", peer] if group else []
            cmd(
                src,
                "dump",
                path,
                "-D",
                db,
                "--users",
                "none",
                "--format",
                fmt,
                "--chunk-rows",
                "2",
                *extra,
            )
            cmd(src, "verify", path)
            files[fmt] = path
        files["fallback"] = files["csv"]
        return files

    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db}','{peer}')",
        )
    try:
        for src in ports:
            q(src, MODE + f"CREATE DATABASE {db}; USE {db};" + CALENDAR)
            check(src)
            files = dumps(src, "calendar")
            clean(src)
            for dst in ports:
                for fmt, path in files.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", path, *opts)
                    check(dst)
                    cmd(dst, "verify", path)
                    q(
                        dst,
                        f"UPDATE {db}.calendar_t SET ts='2024-11-03 06:30:00.123456' WHERE id=5",
                    )
                    cmd(dst, "verify", path, error="content mismatch")
                    for policy in ("truncate", "drop"):
                        cmd(dst, "load", path, "--on-existing", policy, *opts)
                        check(dst)
                        cmd(dst, "verify", path)
                    clean(dst)
                    report("calendar", src, dst, fmt)

        for name in ("range", "default"):
            declaration = "TIMESTAMP(6) NULL"
            if name == "default":
                declaration += " DEFAULT '2038-01-19 03:14:08.000001'"
            schema = f"CREATE DATABASE {db}; CREATE TABLE {db}.t(id INT PRIMARY KEY,ts {declaration}); CREATE DATABASE {peer}; CREATE TABLE {peer}.t(id INT PRIMARY KEY)"
            data = (
                ""
                if name == "default"
                else f"""; INSERT INTO {db}.t VALUES(1,NULL),(2,'2038-01-19 03:14:07.999999'),(3,'2038-01-19 03:14:08.000001'),(4,'9999-12-31 23:59:59.999999')"""
            )
            q("wb", schema + f"; INSERT INTO {peer}.t VALUES(1)" + data)
            files = dumps("wb", name, True)
            clean("wb")
            for fmt, path in files.items():
                opts = ["--no-local-infile"] if fmt == "fallback" else []
                cmd("wb", "load", path, *opts)
                cmd("wb", "verify", path)
                if name == "default":
                    q("wb", f"INSERT INTO {db}.t(id) VALUES(3)")
                assert (
                    q("wb", f"SELECT ts FROM {db}.t WHERE id=3")
                    == "2038-01-19 03:14:08.000001"
                )
                clean("wb")
                report(name, "wb", "wb", fmt)
                error = (
                    "checking temporal defaults"
                    if name == "default"
                    else "checking temporal values"
                )
                q(
                    "mysql",
                    f"CREATE DATABASE {peer}; CREATE TABLE {peer}.t(id INT PRIMARY KEY); INSERT INTO {peer}.t VALUES(72)",
                )
                group = str(path) + "-peer"
                cmd(
                    "mysql",
                    "load",
                    group,
                    "--dir",
                    path,
                    "--on-existing",
                    "drop",
                    *opts,
                    error=error,
                )
                assert q("mysql", f"SELECT id FROM {peer}.t") == "72"
                assert not q(
                    "mysql",
                    f"SELECT TABLE_NAME FROM information_schema.tables WHERE TABLE_SCHEMA='{db}'",
                )
                q(
                    "mysql",
                    f"CREATE DATABASE IF NOT EXISTS {db};CREATE TABLE {db}.t(id INT PRIMARY KEY,ts TIMESTAMP(6) NULL);INSERT INTO {db}.t VALUES(71,NULL)",
                )
                for policy in (
                    ["drop"] if name == "default" else ["drop", "append", "truncate"]
                ):
                    cmd(
                        "mysql",
                        "load",
                        group,
                        "--dir",
                        path,
                        "--on-existing",
                        policy,
                        *opts,
                        error=error,
                    )
                    assert q("mysql", f"SELECT id FROM {peer}.t") == "72"
                    assert q("mysql", f"SELECT id FROM {db}.t") == "71"
                cmd("mysql", "load", path, "--on-existing", "skip", *opts)
                assert q("mysql", f"SELECT id FROM {db}.t") == "71"
                clean("mysql")
                report(name, "wb", "reject-mysql", fmt)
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
