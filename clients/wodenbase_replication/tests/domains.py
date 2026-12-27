"""Compare numeric ENUM/SET identity, including values with identical labels."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql


def run(mysql, wb, root, old):
    if mysql == wb:
        raise ValueError("use distinct disposable servers")
    db = "wr_domains_" + secrets.token_hex(6)
    ports = {"mysql": mysql, "wb": wb}
    passwords = {k: os.getenv("WR_" + k.upper() + "_PASSWORD", "") for k in ports}

    def q(engine, query):
        return sql(ports[engine], passwords[engine], query)

    def cmd(engine, op, folder, *args, error=None, exe=WR):
        result = subprocess.run(
            [
                exe,
                op,
                "--dir",
                folder,
                "-P",
                str(ports[engine]),
                "--threads",
                "3",
                *args,
            ],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
            check=False,
            text=True,
            capture_output=True,
            timeout=90,
        )
        if error:
            if not result.returncode or error not in result.stderr:
                raise RuntimeError(f"expected {error}: {result.stderr}")
        elif result.returncode:
            raise RuntimeError(result.stderr)
        return result.stderr

    def drop(engine):
        q(engine, f"DROP DATABASE IF EXISTS {db}")

    def expect(engine, statement, expected):
        actual = q(engine, f"USE {db};" + statement)
        if actual != expected:
            raise AssertionError((engine, statement, expected, actual))

    def check(engine, case):
        if case == "zero":
            expect(
                engine,
                "SELECT id,CAST(e AS UNSIGNED),CAST(f AS UNSIGNED) FROM t ORDER BY id",
                "1\t0\t0\n2\t1\t2\n3\tNULL\tNULL",
            )
        elif case == "mixed":
            expect(
                engine,
                "SELECT id,CAST(e AS UNSIGNED),CAST(s AS UNSIGNED),CAST(b AS UNSIGNED),CAST(c AS UNSIGNED) FROM t ORDER BY id",
                "\n".join(f"{i}\t{i % 4}\t{i}\t{i}\t{i}" for i in range(8))
                + "\n8\tNULL\tNULL\tNULL\tNULL",
            )
            expect(
                engine,
                "SELECT id, HEX(s),HEX(b),HEX(c) FROM t WHERE id=7",
                "7\t792C7A\t782C2C7A\t782C792C",
            )
            expect(engine, "SELECT id FROM t WHERE s=3 ORDER BY id", "3")
            expect(
                engine,
                "SELECT CAST(flags AS UNSIGNED) FROM wide ORDER BY id",
                "18446744073709551615\n9223372036854775809\n0\nNULL",
            )
            expect(engine, "SELECT check_case()", "0")
        else:
            expect(
                engine,
                "SELECT id,CAST(e AS UNSIGNED),CAST(s AS UNSIGNED) FROM t",
                "1\t2\t3",
            )
            if case == "function":
                expect(engine, "SELECT check_case()", "0")

    def seed(engine, case):
        ddl = f"CREATE DATABASE {db};USE {db};SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;"
        if case == "zero":
            ddl += """CREATE TABLE t(id INT PRIMARY KEY,e ENUM('1','2'), f ENUM('a','b'));
            INSERT IGNORE INTO t VALUES(1,0,0);
            INSERT INTO t VALUES(2,1,2),(3,NULL,NULL);"""
        elif case == "mixed":
            members = ",".join(f"'m{i}'" for i in range(64))
            ddl += f"""CREATE TABLE t(id INT PRIMARY KEY,e ENUM('','0','x'),s SET('','y','z'),b SET('x','','z'),c SET('x','y',''),note VARCHAR(120));
            CREATE TABLE wide(id INT PRIMARY KEY,flags SET({members}));
            INSERT INTO wide VALUES(1,18446744073709551615),(2,9223372036854775809),(3,0),(4,NULL);"""
            for i in range(8):
                ddl += f"INSERT IGNORE INTO t VALUES({i},{i % 4},{i},{i},{i},'comma, ) ''quote'' ( 空');"
            ddl += "INSERT INTO t VALUES(8,NULL,NULL,NULL,NULL,NULL);"
        else:
            ddl += (
                """CREATE TABLE t(id INT PRIMARY KEY,e ENUM('a','abc'),s SET('a','b'));"""
                + "INSERT INTO t VALUES(1,2,3);"
            )
        if case in ("mixed", "function"):
            ddl += "SET NAMES utf8mb4 COLLATE utf8mb4_bin; CREATE FUNCTION check_case() RETURNS INT DETERMINISTIC RETURN 'A'='a';"
        q(engine, ddl)
        check(engine, case)

    for e in ports:
        if q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name='{db}'",
        ):
            raise RuntimeError("fixture already exists")
    try:
        for src in ports:
            for case in ("zero", "mixed", "simple", "function"):
                seed(src, case)
                version = 3
                folders = {}
                for fmt in ("csv", "sql", "parquet"):
                    folder = root / f"{src}-{case}-{fmt}"
                    cmd(
                        src,
                        "dump",
                        folder,
                        "-D",
                        db,
                        "--users",
                        "none",
                        "--chunk-rows",
                        "3",
                        "--format",
                        fmt,
                    )
                    path = folder / "manifest.json"
                    m = json.loads(path.read_text())
                    assert m["version"] == version
                    if old:
                        cmd(
                            src, "verify", folder, exe=old, error="unsupported manifest"
                        )
                    if fmt == "csv" and case in ("simple", "function"):
                        csv = next((folder / "data").rglob("*.csv"))
                        assert csv.read_bytes() == b"1,2,3\n"
                    cmd(src, "verify", folder)
                    folders[fmt] = folder
                drop(src)
                folders["fallback"] = folders["csv"]
                for target in ports:
                    for fmt, folder in folders.items():
                        extra = ["--no-local-infile"] if fmt == "fallback" else []
                        cmd(target, "load", folder, *extra)
                        cmd(target, "verify", folder)
                        check(target, case)
                        path = folder / "manifest.json"
                        saved = path.read_bytes()
                        try:
                            for invalid in (1, 2, 4):
                                m = json.loads(saved)
                                m["version"] = invalid
                                path.write_text(json.dumps(m))
                                cmd(
                                    target,
                                    "load",
                                    folder,
                                    "--on-existing",
                                    "drop",
                                    error="unsupported manifest version",
                                )
                                cmd(
                                    target,
                                    "verify",
                                    folder,
                                    error="unsupported manifest version",
                                )
                                check(target, case)
                        finally:
                            path.write_bytes(saved)
                        if case == "mixed":
                            # Both updates leave the displayed text unchanged.
                            q(target, f"UPDATE {db}.t SET e=1 WHERE id=0")
                            cmd(target, "verify", folder, error="content mismatch")
                            cmd(
                                target,
                                "load",
                                folder,
                                "--on-existing",
                                "drop",
                                *extra,
                            )
                            q(target, f"UPDATE {db}.t SET s=2 WHERE id=3")
                            cmd(target, "verify", folder, error="content mismatch")
                        else:
                            cmd(
                                target,
                                "load",
                                folder,
                                "--on-existing",
                                "append",
                                *extra,
                                error="1062",
                            )
                            check(target, case)
                        cmd(target, "load", folder, "--on-existing", "drop", *extra)
                        cmd(target, "verify", folder)
                        check(target, case)
                        drop(target)
                        print(
                            json.dumps(
                                {
                                    "source": src,
                                    "target": target,
                                    "case": case,
                                    "format": fmt,
                                    "version": version,
                                    "status": "ok",
                                }
                            ),
                            flush=True,
                        )
    finally:
        for engine in ports:
            drop(engine)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    parser.add_argument("--old-client", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(
            args.mysql,
            args.wb,
            Path(tmp),
            args.old_client.resolve() if args.old_client else None,
        )
