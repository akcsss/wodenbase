"""Restore routines, triggers and events that predate ALTER DATABASE."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql

OPT = "--restore-database-collations"
CI = "utf8mb4_0900_ai_ci"
BIN = "utf8mb4_bin"


def run(mysql, wb, root):
    if mysql == wb:
        raise ValueError("Use two distinct disposable servers")
    db = "wr_history_" + secrets.token_hex(6)
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.environ.get("WR_" + e.upper() + "_PASSWORD", "") for e in ports}

    def q(engine, query):
        return sql(ports[engine], passwords[engine], query)

    def cmd(engine, op, folder, *flags, error=None):
        result = subprocess.run(
            [
                WR,
                op,
                "--dir",
                folder,
                "-P",
                str(ports[engine]),
                "--threads",
                "3",
                *flags,
            ],
            check=False,
            text=True,
            capture_output=True,
            timeout=60,
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
        )
        if error:
            assert result.returncode and error in result.stderr, result.stderr
        elif result.returncode:
            raise RuntimeError(result.stderr)
        return result.stderr

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {db}")

    def check(e, mixed):
        # Confirm the current default with a newly declared column as well
        # as the observed collation and behavior of the restored objects.
        actual = q(
            e,
            f"""USE {db};
SET NAMES utf8mb4 COLLATE utf8mb4_bin;
SELECT @@collation_database,fn_old('A'),fn_old(NULL);
CREATE TABLE fresh(s VARCHAR(10));
SELECT COLLATION_NAME FROM information_schema.columns WHERE table_schema='{db}' AND table_name='fresh';
DROP TABLE fresh;""",
        )
        assert actual == f"{BIN}\t1\tNULL\n{BIN}", (e, actual)
        if mixed:
            actual = q(
                e,
                f"""USE {db};
SELECT fn_new('A');
CALL sp_old('A');
INSERT INTO items VALUES(2,99);
SELECT n FROM items ORDER BY id;
DELETE FROM items WHERE id=2;
SELECT status,database_collation FROM information_schema.events WHERE event_schema='{db}';""",
            )
            assert actual == "0\nlatin1\tlatin1_bin\t0\n91\n0\nDISABLED\tlatin1_bin", (
                e,
                actual,
            )

    config = root / "restore.toml"
    config.write_text("[load]\nrestore-database-collations=true\n")
    for e in ports:
        if q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name='{db}'",
        ):
            raise RuntimeError("fixture already exists")
    try:
        for src in ports:
            for mixed in (False, True):
                q(
                    src,
                    f"""CREATE DATABASE {db} CHARACTER SET utf8mb4 COLLATE {CI};
USE {db};
SET NAMES utf8mb4 COLLATE {CI};
CREATE FUNCTION fn_old(s VARCHAR(8)) RETURNS INT DETERMINISTIC RETURN s='a';
ALTER DATABASE {db} CHARACTER SET utf8mb4 COLLATE {BIN};""",
                )
                if mixed:
                    q(
                        src,
                        f"""USE {db};
SET NAMES utf8mb4 COLLATE {CI};
CREATE TABLE items(id INT PRIMARY KEY,n INT);
INSERT INTO items VALUES(1,91);
ALTER DATABASE {db} CHARACTER SET latin1 COLLATE latin1_bin;
CREATE PROCEDURE sp_old(s VARCHAR(8)) SELECT CHARSET(s),COLLATION(s),s='a';
DELIMITER //
CREATE TRIGGER tr_old BEFORE INSERT ON items FOR EACH ROW BEGIN DECLARE s CHAR(1) DEFAULT 'A'; SET NEW.n=s='a'; END//
DELIMITER ;
CREATE EVENT ev_old ON SCHEDULE EVERY 1 DAY STARTS '2098-01-01 14:00:00' DISABLE DO SELECT 1;
ALTER DATABASE {db} CHARACTER SET utf8mb4 COLLATE {BIN};
CREATE FUNCTION fn_new(s VARCHAR(8)) RETURNS INT DETERMINISTIC RETURN s='a';""",
                    )
                else:
                    q(
                        src,
                        f"USE {db};CREATE TABLE t(id INT PRIMARY KEY);INSERT INTO t VALUES(1)",
                    )
                check(src, mixed)
                folders = {}
                for fmt in ("csv", "sql", "parquet") if mixed else ("csv",):
                    folder = root / f"{src}-{mixed}-{fmt}"
                    cmd(
                        src,
                        "dump",
                        folder,
                        "-D",
                        db,
                        "--users",
                        "none",
                        "--format",
                        fmt,
                    )
                    manifest = json.loads((folder / "manifest.json").read_text())
                    assert manifest["version"] == 3
                    expected = {"fn_old": CI}
                    if mixed:
                        expected.update(
                            fn_new=BIN,
                            sp_old="latin1_bin",
                            tr_old="latin1_bin",
                            ev_old="latin1_bin",
                        )
                    assert {
                        o["name"]: o["creation"]["database_collation"]
                        for o in manifest["objects"]
                    } == expected
                    folders[fmt] = folder
                drop(src)
                if mixed:
                    folders["fallback"] = folders["csv"]
                for target in ports:
                    for fmt, folder in folders.items():
                        options = ["--no-local-infile"] if fmt == "fallback" else []
                        cmd(
                            target, "load", folder, error="different database collation"
                        )
                        assert not q(
                            target,
                            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name='{db}'",
                        )
                        log = cmd(target, "load", folder, OPT, *options)
                        assert log.count("recovery SQL:") == (4 if mixed else 1), log
                        check(target, mixed)
                        cmd(target, "verify", folder)
                        if mixed:
                            q(target, f"UPDATE {db}.items SET n=73")
                            cmd(
                                target,
                                "load",
                                folder,
                                "--on-existing",
                                "drop",
                                error="different database collation",
                            )
                            assert q(target, f"SELECT n FROM {db}.items") == "73"
                        cmd(
                            target,
                            "load",
                            folder,
                            "--config",
                            config,
                            "--on-existing",
                            "drop",
                            *options,
                        )
                        check(target, mixed)
                        cmd(target, "verify", folder, "--config", config)
                        log = cmd(target, "load", folder, OPT, "--on-existing", "skip")
                        assert "recovery SQL:" not in log
                        check(target, mixed)
                        cmd(target, "load", folder, OPT, error="target conflicts")
                        if not mixed:
                            q(target, f"UPDATE {db}.t SET id=2")
                            for policy, expected_rows in [
                                ("append", "1\n2"),
                                ("truncate", "1"),
                            ]:
                                log = cmd(
                                    target, "load", folder, OPT, "--on-existing", policy
                                )
                                assert "recovery SQL:" not in log
                                assert (
                                    q(target, f"SELECT id FROM {db}.t ORDER BY id")
                                    == expected_rows
                                )
                                check(target, mixed)
                            cmd(target, "verify", folder)
                        drop(target)
                        print(
                            json.dumps(
                                {
                                    "source": src,
                                    "target": target,
                                    "format": fmt,
                                    "mixed": mixed,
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
