"""Exercise static PREPARE dependencies, unresolved input and real execution."""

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
    tag = secrets.token_hex(6)
    app = "wr_dyn_" + tag
    ref = "wr_link_" + tag

    def q(e, query):
        return sql(ports[e], passwords[e], query)

    def cmd(e, op, directory, *args, error=None):
        p = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--dir", directory, "--threads", "4", *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            text=True,
            capture_output=True,
            timeout=90,
            check=False,
        )
        if error:
            assert p.returncode and error in p.stderr, (error, p.stderr[-1600:])
        elif p.returncode:
            raise RuntimeError(p.stderr[-1600:])
        return p.stderr

    def clean(e):
        q(e, f"DROP DATABASE IF EXISTS {app};DROP DATABASE IF EXISTS {ref}")

    def check(e):
        # Neither inspection nor verification should run dynamic DML.
        assert q(e, f"SELECT COUNT(*) FROM {ref}.log_t") == "0"
        got = q(
            e,
            f"""USE {app};
            CALL direct_sql(2);
            CALL built_sql();
            CALL via_call();
            CALL runtime_query('SELECT 17');
            CALL write_log(9);
            SELECT id,n FROM {ref}.log_t;
            DELETE FROM {ref}.log_t WHERE id=9;""",
        )
        assert got == "14\n7\n21\n17\n9\t18", got

    def marker(e):
        assert q(e, f"SELECT id FROM {app}.keep") == "71"

    seed = f"""CREATE DATABASE {ref};
    USE {ref};
    CREATE TABLE raw_t(id INT PRIMARY KEY,n INT);
    CREATE TABLE log_t(id INT PRIMARY KEY,n INT);
    INSERT INTO raw_t VALUES(2,7);
    CREATE VIEW available AS SELECT id,n FROM raw_t;
    CREATE FUNCTION double_it(n INT) RETURNS INT DETERMINISTIC RETURN n*2;
    CREATE PROCEDURE pick_one() SELECT n*3 FROM available;
    CREATE DATABASE {app};
    USE {app};
    CREATE TABLE keep(id INT PRIMARY KEY);
    INSERT INTO keep VALUES(1);
    SET SESSION sql_mode='NO_BACKSLASH_ESCAPES';
DELIMITER //
CREATE PROCEDURE direct_sql(IN k INT)
BEGIN
 SET @k=k;
 PREPARE s FROM 'SELECT {ref}.double_it(n) FROM {ref}.available WHERE id=? AND ''FROM imaginary.t'' <> ''''';
 EXECUTE s USING @k;
 DEALLOCATE PREPARE s;
END//
CREATE PROCEDURE built_sql()
BEGIN
 SET @prefix='SELECT n FROM ';
 SET @stmt=CONCAT(@prefix,'{ref}', '.raw_t');
 PREPARE s FROM @stmt;
 EXECUTE s;
 DEALLOCATE PREPARE s;
END//
CREATE PROCEDURE via_call()
BEGIN
 PREPARE s FROM 'CALL {ref}.pick_one()';
 EXECUTE s;
 DEALLOCATE PREPARE s;
END//
CREATE PROCEDURE write_log(IN k INT)
BEGIN
 SET @k=k;
 SET @stmt=CONCAT('INSERT INTO {ref}.log_t(id,n) ', 'VALUES(?,{ref}.double_it(?))');
 PREPARE s FROM @stmt;
 EXECUTE s USING @k,@k;
 DEALLOCATE PREPARE s;
END//
CREATE PROCEDURE runtime_query(IN statement_text VARCHAR(200))
BEGIN
 SET @stmt='SELECT * FROM ignored.t';
 SET @stmt=statement_text;
 PREPARE s FROM @stmt;
 EXECUTE s;
 DEALLOCATE PREPARE s;
END//
CREATE PROCEDURE wrapper() BEGIN CALL direct_sql(2); CALL runtime_query('SELECT 17'); END//
DELIMITER ;
"""
    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{app}','{ref}')",
        )
    try:
        for src in ports:
            q(src, seed)
            check(src)
            files = {}
            for fmt in ("csv", "sql", "parquet"):
                a = root / f"{src}-{fmt}-a"
                b = root / f"{src}-{fmt}-b"
                output = cmd(
                    src,
                    "dump",
                    a,
                    "-D",
                    app,
                    "-D",
                    ref,
                    "--dir",
                    b,
                    "--users",
                    "none",
                    "--format",
                    fmt,
                )
                assert "unresolved: 1" in output
                meta = json.loads((a / "manifest.json").read_text())
                programs = {p["name"]: p for p in meta["programs"]}
                expected = {
                    "direct_sql": {"raw_t", "available", "double_it"},
                    "built_sql": {"raw_t"},
                    "via_call": {"pick_one", "raw_t", "available"},
                    "write_log": {"log_t", "double_it"},
                    "runtime_query": set(),
                }
                for name, links in expected.items():
                    p = programs[name]
                    known = int(name != "runtime_query")
                    assert p["prepared"] == {"fixed": known, "unresolved": 1 - known}, p
                    assert {(d["database"], d["name"]) for d in p["dependencies"]} == {
                        (ref, n) for n in links
                    }, p
                wrapper = programs["wrapper"]
                assert wrapper["prepared"] == {"fixed": 1, "unresolved": 1}
                assert {d["name"] for d in wrapper["dependencies"]} == expected[
                    "direct_sql"
                ] | {"direct_sql", "runtime_query"}
                cmd(src, "verify", a)
                assert q(src, f"SELECT COUNT(*) FROM {ref}.log_t") == "0"
                files[fmt] = (a, b)
            clean(src)
            files["fallback"] = files["csv"]
            for dst in ports:
                for fmt, (a, b) in files.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    q(
                        dst,
                        f"CREATE DATABASE {app}; CREATE TABLE {app}.keep(id INT PRIMARY KEY); INSERT INTO {app}.keep VALUES(71)",
                    )
                    cmd(dst, "load", a, "--on-existing", "drop", error="dependency")
                    marker(dst)
                    path = a / "manifest.json"
                    original = path.read_bytes()
                    try:
                        edited = json.loads(original)
                        edited["programs"][0]["prepared"]["unresolved"] += 1
                        path.write_text(json.dumps(edited))
                        cmd(
                            dst,
                            "load",
                            a,
                            "--dir",
                            b,
                            "--on-existing",
                            "drop",
                            error="stored program metadata checksum mismatch",
                        )
                        marker(dst)
                        assert not q(
                            dst,
                            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{ref}'",
                        )
                    finally:
                        path.write_bytes(original)
                    cmd(dst, "load", a, "--dir", b, "--on-existing", "drop", *opts)
                    cmd(dst, "verify", a)
                    check(dst)
                    q(dst, f"ALTER TABLE {ref}.log_t MODIFY n BIGINT")
                    cmd(dst, "verify", a, error="stored program dependency mismatch")
                    q(dst, f"UPDATE {app}.keep SET id=71")
                    cmd(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="dependency mismatch",
                    )
                    marker(dst)
                    cmd(dst, "load", b, "--dir", a, "--on-existing", "drop", *opts)
                    cmd(dst, "verify", b, "--dir", a)
                    check(dst)
                    clean(dst)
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
            clean(e)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
