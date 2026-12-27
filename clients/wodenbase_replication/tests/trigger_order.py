"""Check trigger ownership, partial restoration and actual firing order."""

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
        raise ValueError("use two distinct disposable instances")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {k: os.getenv("WR_" + k.upper() + "_PASSWORD", "") for k in ports}
    suffix = secrets.token_hex(6)
    db = "wr_tr_" + suffix
    peer = "wr_peer_" + suffix
    names = ["z_first", "second", "A_anchor", "middle", "b锚", "end_act"]

    def q(e, statement):
        return sql(ports[e], passwords[e], statement)

    def call(e, op, directory, *args, error=None):
        p = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "4", "--dir", directory, *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error:
            assert p.returncode and error in p.stderr, (error, p.stderr[-1600:])
        elif p.returncode:
            raise RuntimeError(p.stderr[-1600:])

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {db}; DROP DATABASE IF EXISTS {peer}")

    def actions(indices):
        return "".join(
            f"CREATE TRIGGER {names[i]} BEFORE INSERT ON t FOR EACH ROW SET NEW.n=NEW.n*10+{i + 1};"
            for i in indices
        )

    def order(e):
        return [
            name.lower()
            for name in q(
                e,
                f"SELECT TRIGGER_NAME FROM information_schema.triggers WHERE TRIGGER_SCHEMA='{db}' "
                "AND EVENT_OBJECT_TABLE='t' AND ACTION_TIMING='BEFORE' "
                "AND EVENT_MANIPULATION='INSERT' ORDER BY ACTION_ORDER",
            ).splitlines()
        ]

    def no_writes(e):
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{peer}'",
        )
        assert q(e, f"SHOW TABLES FROM {db} LIKE 'audit_t'") == ""
        assert q(e, f"SELECT n FROM {db}.t WHERE id=1") == "71"

    def exercise(e):
        assert order(e) == [n.lower() for n in names]
        result = q(
            e,
            f"USE {db}; INSERT INTO t VALUES(2,0); SELECT n FROM t WHERE id=2; "
            "SELECT n FROM audit_t WHERE id=2; UPDATE t SET n=10 WHERE id=2; "
            "SELECT n FROM t WHERE id=2; DELETE FROM t WHERE id=2; DELETE FROM audit_t;",
        )
        assert result == "123456\n123456\n17", result

    start = f"USE {db}; SET SESSION sql_mode=''; SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;"
    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db}','{peer}')",
        )
    try:
        # Two distinct Wodenbase names collapse into one MySQL trigger name.
        q(
            "wb",
            f"CREATE DATABASE {db};"
            + start
            + "CREATE TABLE t(id INT PRIMARY KEY,n INT);"
            "CREATE TRIGGER act1 BEFORE INSERT ON t FOR EACH ROW SET NEW.n=NEW.n*2;"
            "CREATE TRIGGER àct1 BEFORE INSERT ON t FOR EACH ROW SET NEW.n=NEW.n+3;",
        )
        accents = root / "accent_pair"
        call("wb", "dump", accents, "-D", db, "--users", "none")
        drop("wb")
        call("wb", "load", accents)
        call("wb", "verify", accents)
        assert q("wb", start + "INSERT INTO t VALUES(1,1);SELECT n FROM t") == "5"
        drop("wb")
        q(
            "mysql",
            f"CREATE DATABASE {db};"
            + start
            + "CREATE TABLE t(id INT PRIMARY KEY,n INT);INSERT INTO t VALUES(1,71)",
        )
        call(
            "mysql",
            "load",
            accents,
            "--on-existing",
            "drop",
            error="trigger names collide on target",
        )
        no_writes("mysql")
        drop("mysql")
        for src in ports:
            q(
                src,
                f"CREATE DATABASE {db}; CREATE DATABASE {peer}; CREATE TABLE {peer}.s(n INT);"
                f"{start} CREATE TABLE t(id INT PRIMARY KEY,n INT); INSERT INTO t VALUES(1,5);",
            )
            plain = root / f"{src}-plain"
            call(src, "dump", plain, "-D", db, "--users", "none")
            q(
                src,
                start
                + "CREATE TABLE audit_t(id INT PRIMARY KEY,n INT);"
                + actions(range(6))
                + "CREATE TRIGGER extra_update BEFORE UPDATE ON t FOR EACH ROW SET NEW.n=NEW.n+7;"
                + "CREATE TRIGGER record_it AFTER INSERT ON t FOR EACH ROW "
                + "INSERT INTO audit_t VALUES(NEW.id,NEW.n);",
            )
            exercise(src)
            dumps = {}
            for fmt in ("csv", "sql", "parquet"):
                a = root / f"{src}-{fmt}"
                b = root / f"{src}-peer-{fmt}"
                call(
                    src,
                    "dump",
                    a,
                    "-D",
                    db,
                    "-D",
                    peer,
                    "--dir",
                    b,
                    "--users",
                    "none",
                    "--format",
                    fmt,
                )
                dumps[fmt] = (a, b)
            dumps["fallback"] = dumps["csv"]
            drop(src)
            for target in ports:
                for fmt, (a, b) in dumps.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    call(target, "load", plain, *opts)
                    q(
                        target,
                        start
                        + "CREATE TRIGGER unexpected BEFORE INSERT ON t FOR EACH ROW SET NEW.n=NEW.n+100;",
                    )
                    call(
                        target,
                        "verify",
                        plain,
                        error="trigger order or membership mismatch",
                    )
                    q(target, start + "UPDATE t SET n=71 WHERE id=1;")
                    for policy in ("drop", "skip"):
                        call(
                            target,
                            "load",
                            b,
                            "--dir",
                            a,
                            "--on-existing",
                            policy,
                            error="unrelated trigger",
                        )
                        no_writes(target)
                    q(
                        target,
                        start
                        + "DROP TRIGGER unexpected; CREATE TABLE other(n INT);"
                        + "CREATE TRIGGER a_anchor BEFORE INSERT ON other FOR EACH ROW SET NEW.n=NEW.n*3;",
                    )
                    call(
                        target,
                        "load",
                        b,
                        "--dir",
                        a,
                        "--on-existing",
                        "drop",
                        error="belongs to unrelated table",
                    )
                    no_writes(target)
                    assert (
                        q(
                            target,
                            start + "INSERT INTO other VALUES(5);SELECT n FROM other",
                        )
                        == "15"
                    )
                    q(target, start + "DROP TRIGGER a_anchor;" + actions([4, 2]))
                    call(
                        target,
                        "load",
                        b,
                        "--dir",
                        a,
                        "--on-existing",
                        "skip",
                        error="retained trigger order mismatch",
                    )
                    no_writes(target)
                    assert order(target) == [names[4], names[2].lower()]
                    q(
                        target,
                        start
                        + "DROP TRIGGER a_anchor; DROP TRIGGER b锚;"
                        + "CREATE TRIGGER unrelated BEFORE INSERT ON other FOR EACH ROW SET NEW.n=NEW.n+100;"
                        + actions([2, 4]),
                    )
                    call(target, "load", a, "--on-existing", "skip", *opts)
                    assert q(target, f"SELECT n FROM {db}.t WHERE id=1") == "71"
                    exercise(target)
                    call(target, "load", a, "--on-existing", "drop", *opts)
                    exercise(target)
                    call(target, "verify", a)
                    assert (
                        q(
                            target,
                            start
                            + "INSERT INTO other VALUES(2);SELECT MAX(n) FROM other",
                        )
                        == "102"
                    )
                    q(target, start + "DROP TRIGGER z_first;" + actions([0]))
                    call(
                        target,
                        "verify",
                        a,
                        error="trigger order or membership mismatch",
                    )
                    drop(target)
                    print(
                        json.dumps(
                            {
                                "source": src,
                                "target": target,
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
