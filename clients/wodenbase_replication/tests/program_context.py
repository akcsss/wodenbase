"""Creation environments, versioning and execution on two disposable servers."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR

DDL = r"""
CREATE TABLE items(id INT PRIMARY KEY, seen INT, note VARCHAR(80));
INSERT INTO items VALUES (1,11,'original');
SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
CREATE FUNCTION inner_ci() RETURNS INT DETERMINISTIC RETURN 'a'='A';
SET NAMES utf8mb4 COLLATE utf8mb4_bin;
SET sql_mode='STRICT_ALL_TABLES,NO_BACKSLASH_ESCAPES';
CREATE FUNCTION outer_bin() RETURNS INT DETERMINISTIC RETURN inner_ci()*10 + ('a'='A');
CREATE PROCEDURE show_lit() SQL SECURITY INVOKER SELECT COLLATION('a'),HEX('a\n'),'a'='A',outer_bin();
CREATE PROCEDURE break_bin() SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='expected failure';
CREATE TRIGGER tr_bin BEFORE INSERT ON items FOR EACH ROW SET NEW.seen=('a'='A');
CREATE VIEW binary_view AS SELECT 'a'='A' AS flag,COLLATION('text') AS col;
SET time_zone='+05:30';
CREATE EVENT scheduled ON SCHEDULE EVERY 1 DAY STARTS '2098-01-01 16:30:00'
  ENABLE COMMENT 'ENABLE is data' DO INSERT INTO items VALUES(99,9,'DO ENABLE');
SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
SET sql_mode='';
CREATE VIEW outer_view AS SELECT flag,col,'a'='A' AS same_ci FROM binary_view;
CREATE TRIGGER tr_ci BEFORE INSERT ON items FOR EACH ROW FOLLOWS tr_bin SET NEW.seen=NEW.seen*10+('a'='A');
CREATE FUNCTION normal_ci() RETURNS INT DETERMINISTIC RETURN 'a'='A';
SET collation_connection='latin1_bin';
CREATE PROCEDURE separate_charsets() SELECT @@character_set_client,@@character_set_connection,COLLATION('x'),HEX('é');
"""


def run(mysql, wb, root):
    if mysql == wb:
        raise ValueError("two different disposable instances required")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {k: os.environ.get("WR_" + k.upper() + "_PASSWORD", "") for k in ports}
    db = "wr_context_" + secrets.token_hex(6)

    def query(engine, sql, use=True, charset="utf8mb4"):
        codec = "utf8" if charset == "utf8mb4" else charset
        prefix = f"USE {db};\n" if use else ""
        p = subprocess.run(
            [
                os.getenv("MYSQL", "mysql"),
                "--no-defaults",
                "-h127.0.0.1",
                f"-P{ports[engine]}",
                "-uroot",
                "-BN",
                f"--default-character-set={charset}",
            ],
            input=(prefix + sql + "\n").encode(codec),
            env=dict(os.environ, MYSQL_PWD=passwords[engine]),
            capture_output=True,
            check=False,
            timeout=60,
        )
        if p.returncode:
            raise RuntimeError(p.stderr.decode(errors="replace")[:500])
        return p.stdout.decode(codec).strip()

    def cmd(engine, op, folder, *options, error=None):
        p = subprocess.run(
            [
                WR,
                op,
                "-P",
                str(ports[engine]),
                "--dir",
                folder,
                "--threads",
                "4",
                *options,
            ],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error is None and p.returncode:
            raise RuntimeError(p.stderr[-1400:])
        if error is not None and (not p.returncode or error not in p.stderr):
            raise AssertionError(f"expected {error}, got {p.stderr[-900:]}")

    def drop(engine):
        query(engine, f"DROP DATABASE IF EXISTS {db}", False)

    def expect(engine, stmt, value):
        got = query(engine, stmt)
        if got != value:
            raise AssertionError(f"{engine}: {stmt}: expected {value!r}, got {got!r}")

    def check(engine):
        prefix = "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci; "
        expect(
            engine,
            prefix + "SELECT inner_ci(),outer_bin(),normal_ci(),'a'='A'",
            "1\t10\t1\t1",
        )
        expect(
            engine,
            prefix + "CALL show_lit(); SELECT @@collation_connection",
            "utf8mb4_bin\t615C6E\t0\t10\nutf8mb4_0900_ai_ci",
        )
        expect(engine, prefix + "CALL p_gbk()", "D6D0CEC4\tgbk_bin")
        expect(engine, prefix + "SELECT * FROM outer_view", "0\tutf8mb4_bin\t1")
        expect(
            engine,
            prefix
            + "CALL p_latin(); SELECT @@character_set_connection,@@collation_connection",
            "636166E9\tlatin1_bin\nutf8mb4\tutf8mb4_0900_ai_ci",
        )
        expect(
            engine,
            prefix + "CALL separate_charsets()",
            "utf8mb4\tlatin1\tlatin1_bin\tE9",
        )
        expect(
            engine,
            "SET NAMES utf8mb4 COLLATE utf8mb4_bin; SELECT inner_ci(),outer_bin(),normal_ci(),'a'='A'",
            "1\t10\t1\t0",
        )
        expect(
            engine,
            prefix
            + "INSERT INTO items VALUES(2,0,'new');SELECT seen FROM items ORDER BY id",
            "11\n1",
        )
        query(engine, "DELETE FROM items WHERE id=2")
        expect(
            engine,
            f"SELECT STATUS,TIME_ZONE,COLLATION_CONNECTION FROM information_schema.events WHERE EVENT_SCHEMA='{db}'",
            "DISABLED\t+05:30\tutf8mb4_bin",
        )
        try:
            query(engine, prefix + "CALL break_bin()")
        except RuntimeError as err:
            if "1644" not in str(err):
                raise
        else:
            raise AssertionError("SIGNAL not propagated")

    for e in ports:
        if query(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
            False,
        ):
            raise RuntimeError("existing fixture")
    try:
        for src in ports:
            query(src, f"CREATE DATABASE {db}", False)
            query(src, DDL)
            query(
                src,
                "SET NAMES latin1 COLLATE latin1_bin; CREATE PROCEDURE p_latin() SELECT HEX('café'),COLLATION('x');",
                charset="latin1",
            )
            query(
                src,
                "SET NAMES gbk COLLATE gbk_bin; CREATE PROCEDURE p_gbk() SELECT HEX('中文'),COLLATION('x');",
                charset="gbk",
            )
            folders = {}
            for fmt in ("csv", "sql", "parquet"):
                d = root / f"{src}-{fmt}"
                cmd(src, "dump", d, "-D", db, "--format", fmt, "--users", "none")
                m = json.loads((d / "manifest.json").read_text())
                assert m["version"] == 3 and len(m["objects"]) == 13
                assert all("creation" in obj for obj in m["objects"])
                settings = {o["name"]: o["creation"] for o in m["objects"]}
                assert settings["p_latin"]["character_set_client"] == "latin1"
                assert (
                    settings["separate_charsets"]["character_set_client"] == "utf8mb4"
                )
                assert (
                    settings["separate_charsets"]["collation_connection"]
                    == "latin1_bin"
                )
                folders[fmt] = d
            drop(src)
            for target in ports:
                for fmt in ("csv", "fallback", "sql", "parquet"):
                    d = folders["csv" if fmt == "fallback" else fmt]
                    cmd(
                        target,
                        "load",
                        d,
                        *(["--no-local-infile"] if fmt == "fallback" else []),
                    )
                    cmd(target, "verify", d)
                    check(target)
                    cmd(target, "verify", d)
                    query(
                        target,
                        "SET NAMES utf8mb4 COLLATE utf8mb4_bin; SET sql_mode=''; DROP FUNCTION normal_ci; CREATE FUNCTION normal_ci() RETURNS INT DETERMINISTIC RETURN 'a'='A';",
                    )
                    cmd(target, "verify", d, error="creation environment mismatch")
                    query(target, "UPDATE items SET seen=73 WHERE id=1")
                    path = d / "manifest.json"
                    saved = path.read_bytes()
                    try:
                        for failure in (
                            "missing",
                            "invalid",
                            "downgrade",
                            "future",
                            "encoding",
                            "sqlmode",
                            "timezone",
                            "db_collation",
                        ):
                            broken = json.loads(saved)
                            if failure == "missing":
                                del broken["objects"][0]["creation"]
                            elif failure == "invalid":
                                broken["objects"][0]["creation"][
                                    "collation_connection"
                                ] = "bad-collation"
                            elif failure == "encoding":
                                obj = next(
                                    v
                                    for v in broken["objects"]
                                    if v["name"] == "p_latin"
                                )
                                obj["creation"]["character_set_client"] = "ascii"
                            elif failure == "sqlmode":
                                del broken["objects"][0]["sql_mode"]
                            elif failure == "timezone":
                                obj = next(
                                    v for v in broken["objects"] if v["kind"] == "EVENT"
                                )
                                del obj["time_zone"]
                            elif failure == "db_collation":
                                broken["objects"][0]["creation"][
                                    "database_collation"
                                ] = "latin1_bin"
                            elif failure == "downgrade":
                                broken["version"] = 1
                            else:
                                broken["version"] = 4
                            path.write_text(json.dumps(broken))
                            cmd(
                                target,
                                "load",
                                d,
                                "--on-existing",
                                "drop",
                                error={
                                    "missing": "inconsistent creation context",
                                    "invalid": "invalid charset or collation name",
                                    "encoding": "encoding PROCEDURE p_latin",
                                    "sqlmode": "inconsistent session settings",
                                    "timezone": "inconsistent session settings",
                                    "db_collation": "different database collation",
                                    "downgrade": "unsupported manifest",
                                    "future": "unsupported manifest",
                                }[failure],
                            )
                            expect(target, "SELECT seen FROM items", "73")
                    finally:
                        path.write_bytes(saved)
                    drop(target)
                    print(
                        json.dumps(
                            {
                                "source": src,
                                "target": target,
                                "format": fmt,
                                "version": 3,
                                "status": "ok",
                            }
                        ),
                        flush=True,
                    )
        for src in ports:
            # Only the database default differs. The client and connection
            # use the ordinary defaults and the caller uses a third setting.
            query(
                src,
                f"CREATE DATABASE {db} CHARACTER SET utf8mb4 COLLATE utf8mb4_bin",
                False,
            )
            query(
                src,
                """SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci;
CREATE FUNCTION compare_db(s VARCHAR(10)) RETURNS INT DETERMINISTIC RETURN s='a';
DELIMITER //
CREATE PROCEDURE local_db(s VARCHAR(10))
BEGIN
  DECLARE b VARCHAR(10) DEFAULT 'A';
  DECLARE ci CHAR(1) CHARACTER SET latin1 DEFAULT 'A';
  SELECT s='a',b='a',COERCIBILITY(s),COLLATION(b),COLLATION(ci),'A'='a';
END//
DELIMITER ;
""",
            )
            folder = root / f"db-{src}"
            cmd(src, "dump", folder, "-D", db, "--users", "none")
            m = json.loads((folder / "manifest.json").read_text())
            assert m["version"] == 3 and len(m["objects"]) == 2
            for obj in m["objects"]:
                assert obj["creation"] == {
                    "character_set_client": "utf8mb4",
                    "collation_connection": "utf8mb4_0900_ai_ci",
                    "database_collation": "utf8mb4_bin",
                }
            drop(src)
            for target in ports:
                cmd(target, "load", folder)
                cmd(target, "verify", folder)
                expect(
                    target,
                    "SET NAMES utf8mb4 COLLATE utf8mb4_general_ci; "
                    "SELECT compare_db('A'),compare_db('a'),compare_db(NULL); "
                    "CALL local_db('A'); SELECT @@collation_connection",
                    "0\t1\tNULL\n0\t0\t2\tutf8mb4_bin\tlatin1_swedish_ci\t1\nutf8mb4_general_ci",
                )
                drop(target)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "target": target,
                            "format": "database_default",
                            "version": 3,
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
        for src in ports:
            query(src, f"CREATE DATABASE {db}", False)
            query(
                src,
                "SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci; CREATE FUNCTION plain() RETURNS INT DETERMINISTIC RETURN 1",
            )
            folder = root / f"default-{src}"
            cmd(src, "dump", folder, "-D", db, "--users", "none")
            m = json.loads((folder / "manifest.json").read_text())
            assert m["version"] == 3
            assert m["objects"][0]["creation"] == {
                "character_set_client": "utf8mb4",
                "collation_connection": "utf8mb4_0900_ai_ci",
                "database_collation": "utf8mb4_0900_ai_ci",
            }
            drop(src)
            for target in ports:
                cmd(target, "load", folder)
                cmd(target, "verify", folder)
                expect(target, "SELECT plain()", "1")
                drop(target)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "target": target,
                            "format": "default_context",
                            "version": 3,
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
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(
            args.mysql,
            args.wb,
            Path(tmp),
        )
