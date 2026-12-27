"""Cross-schema stored program bindings and cases that must fail before DDL."""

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
    suffix = secrets.token_hex(5)
    app = "wr_api_" + suffix
    ref = "wr_impl_" + suffix

    def q(e, stmt):
        return sql(ports[e], passwords[e], stmt)

    def cmd(e, op, d, *args, error=None):
        p = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "4", "--dir", d, *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            check=False,
            timeout=90,
        )
        if error:
            if not p.returncode or error not in p.stderr:
                raise AssertionError((error, p.stderr[-1500:]))
        elif p.returncode:
            raise RuntimeError(p.stderr[-1800:])
        return p.stderr

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {app}; DROP DATABASE IF EXISTS {ref}")

    def marker(e):
        assert q(e, f"SELECT id FROM {app}.keep") == "71"

    def check(e):
        got = q(
            e,
            f"""USE {app};
            CALL p();
            SELECT ext_f(3);
            CALL mutate(13);
            CALL dynamic_query();
            SELECT COUNT(*) FROM {ref}.audit_t;
            INSERT INTO keep VALUES(7);
            SELECT id,n FROM {ref}.audit_t;
            SELECT STATUS FROM information_schema.events WHERE EVENT_SCHEMA='{app}';
            DELETE FROM keep WHERE id=7;
            DELETE FROM {ref}.audit_t WHERE id=7;""",
        )
        assert got == "8\n6\n27\n7\n0\n7\t14\nDISABLED", (e, got)

    seed = f"""CREATE DATABASE {app};
CREATE DATABASE {ref};
USE {ref};
CREATE TABLE src(id INT PRIMARY KEY,n INT);
INSERT INTO src VALUES(1,4);
CREATE VIEW source_view AS SELECT id,n FROM src;
CREATE TABLE audit_t(id INT PRIMARY KEY,n INT);
CREATE TABLE mutate_t(id INT PRIMARY KEY,n INT);
CREATE FUNCTION twice(x INT) RETURNS INT DETERMINISTIC RETURN x*2;
CREATE PROCEDURE child() SELECT twice(n) FROM source_view ORDER BY id;
USE {app};
CREATE TABLE keep(id INT PRIMARY KEY);
INSERT INTO keep VALUES(1);
CREATE FUNCTION ext_f(x INT) RETURNS INT DETERMINISTIC RETURN {ref}.twice(x);
CREATE PROCEDURE p() CALL {ref}.child();
CREATE TRIGGER tr AFTER INSERT ON keep FOR EACH ROW INSERT INTO {ref}.audit_t(id,n) VALUES(NEW.id,{ref}.twice(NEW.id));
CREATE EVENT ev ON SCHEDULE EVERY 1 DAY STARTS '2098-01-01 09:00:00' DISABLE DO CALL {ref}.child();
DELIMITER //
CREATE PROCEDURE mutate(IN k INT)
BEGIN
 INSERT INTO {ref}.mutate_t(id,n) VALUES(k,{ref}.twice(k)) ON DUPLICATE KEY UPDATE n=n+1;
 UPDATE {ref}.mutate_t SET n=n+1 WHERE id=k;
 SELECT n FROM {ref}.mutate_t WHERE id=k;
 DELETE FROM {ref}.mutate_t WHERE id=k;
END//
CREATE PROCEDURE dynamic_query()
BEGIN
 SET @example='SELECT * FROM fake.missing';
 SET @q='SELECT 7';
 PREPARE stmt FROM @q;
 EXECUTE stmt;
 DEALLOCATE PREPARE stmt;
END//
DELIMITER ;
"""
    for e in ports:
        if q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name IN ('{app}','{ref}')",
        ):
            raise RuntimeError("existing fixture")
    try:
        for src in ports:
            q(src, seed)
            check(src)
            dirs = {}
            for fmt in ("csv", "parquet", "sql"):
                a = root / f"{src}-{fmt}-app"
                b = root / f"{src}-{fmt}-ref"
                log = cmd(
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
                assert "runtime-dependent SQL" in log
                m = json.loads((a / "manifest.json").read_text())
                meta = {p["name"]: p for p in m["programs"]}
                assert set(meta) == {
                    "p",
                    "ext_f",
                    "ev",
                    "tr",
                    "dynamic_query",
                    "mutate",
                }
                assert (
                    meta["dynamic_query"]["runtime_sql"]
                    and not meta["dynamic_query"]["dependencies"]
                )
                for name in ("p", "ev"):
                    assert {
                        (d["database"], d["name"], d["kind"])
                        for d in meta[name]["dependencies"]
                    } == {
                        (ref, "child", "PROCEDURE"),
                        (ref, "twice", "FUNCTION"),
                        (ref, "src", "TABLE"),
                        (ref, "source_view", "VIEW"),
                    }
                assert {
                    (d["database"], d["name"]) for d in meta["tr"]["dependencies"]
                } == {(app, "keep"), (ref, "audit_t"), (ref, "twice")}
                cmd(src, "verify", a)
                dirs[fmt] = (a, b)
            drop(src)
            dirs["fallback"] = dirs["csv"]
            for dst in ports:
                for fmt, (a, b) in dirs.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    q(
                        dst,
                        f"CREATE DATABASE {app}; CREATE TABLE {app}.keep(id INT PRIMARY KEY); INSERT INTO {app}.keep VALUES(71)",
                    )
                    cmd(dst, "load", a, "--on-existing", "drop", error="dependency")
                    marker(dst)
                    path = a / "manifest.json"
                    saved = path.read_bytes()
                    try:
                        broken = json.loads(saved)
                        next(p for p in broken["programs"] if p["name"] == "p")[
                            "dependencies"
                        ].clear()
                        path.write_text(json.dumps(broken))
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
                    finally:
                        path.write_bytes(saved)
                    cmd(dst, "load", a, "--dir", b, "--on-existing", "drop", *opts)
                    check(dst)
                    cmd(dst, "verify", a, "--dir", b)
                    cmd(dst, "verify", a)
                    q(
                        dst,
                        f"USE {ref}; DROP FUNCTION twice; CREATE FUNCTION twice(x INT) RETURNS INT DETERMINISTIC RETURN x*3",
                    )
                    assert q(dst, f"CALL {app}.p()") == "12"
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
                    q(
                        dst,
                        f"USE {ref}; DROP FUNCTION twice; CREATE FUNCTION twice(x INT) RETURNS INT DETERMINISTIC RETURN x*2; ALTER TABLE audit_t MODIFY n BIGINT",
                    )
                    cmd(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="TRIGGER dependency mismatch",
                    )
                    marker(dst)
                    q(
                        dst,
                        f"USE {ref};ALTER TABLE audit_t MODIFY n INT;ALTER TABLE mutate_t MODIFY n BIGINT",
                    )
                    cmd(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="PROCEDURE dependency mismatch",
                    )
                    marker(dst)
                    q(
                        dst,
                        f"USE {ref};ALTER TABLE mutate_t MODIFY n INT;DROP PROCEDURE child",
                    )
                    cmd(
                        dst,
                        "load",
                        a,
                        "--on-existing",
                        "drop",
                        error="dependency PROCEDURE",
                    )
                    marker(dst)
                    cmd(dst, "load", b, "--dir", a, "--on-existing", "drop", *opts)
                    check(dst)
                    q(dst, f"DROP DATABASE {app}")
                    cmd(dst, "load", a, *opts)
                    cmd(dst, "verify", a)
                    check(dst)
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
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
