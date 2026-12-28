"""Grant-only account selection when stored scopes retain mixed case."""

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
    suffix = secrets.token_hex(6)
    db = "WrGrants" + suffix
    other = "WrDifferent" + suffix
    users = ["wr" + s + suffix for s in ("tbl", "col", "proc", "out")]
    table_user, column_user, procedure_user, outsider = users
    password = secrets.token_hex(16)

    def q(e, stmt):
        return sql(ports[e], passwords[e], stmt)

    def invoke(e, op, *args):
        p = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--dir", root, *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if p.returncode:
            raise RuntimeError(p.stderr[-1500:])

    def login(e, user, text, expected=None):
        p = subprocess.run(
            [
                os.environ.get("MYSQL", "mysql"),
                "--no-defaults",
                "-h127.0.0.1",
                "-P",
                str(ports[e]),
                "-BN",
                "-u",
                user,
                "-e",
                text,
            ],
            env=dict(os.environ, MYSQL_PWD=password),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        if expected is None:
            assert p.returncode and any(
                code in p.stderr for code in ("1142", "1143", "1370", "1044")
            ), p.stderr
        else:
            assert not p.returncode and p.stdout.strip() == expected, (
                p.stderr,
                p.stdout,
            )

    accounts = ",".join(f"'{u}'@'localhost'" for u in users)
    names = ",".join(f"'{u}'" for u in users)

    def clean(e):
        q(
            e,
            f"DROP USER IF EXISTS {accounts}; DROP DATABASE IF EXISTS {db.lower()}; DROP DATABASE IF EXISTS {other.lower()}",
        )

    for e in ports:
        assert not q(e, f"SELECT User FROM mysql.user WHERE User IN ({names})")
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db.lower()}','{other.lower()}')",
        )
    try:
        q(
            "wb",
            f"""CREATE DATABASE {db};CREATE DATABASE {other};USE {db};
        CREATE TABLE Notes(ItemId INT PRIMARY KEY,n INT);
        INSERT INTO Notes VALUES(11,23);
        CREATE PROCEDURE ReadMe() SELECT n FROM notes;
        CREATE TABLE {other}.Notes(ItemId INT);
        CREATE USER {accounts};
        GRANT SELECT ON {db}.Notes TO '{table_user}'@'localhost';
        GRANT SELECT(ItemId) ON {db}.Notes TO '{column_user}'@'localhost';
        GRANT EXECUTE ON PROCEDURE {db}.ReadMe TO '{procedure_user}'@'localhost';
        GRANT SELECT ON {other}.Notes TO '{outsider}'@'localhost';""",
        )
        invoke("wb", "dump", "-D", db.lower(), "--users", "related")
        manifest = json.loads((root / "manifest.json").read_text())
        assert [o["name"] for o in manifest["objects"] if o["kind"] == "PROCEDURE"] == ["ReadMe"]
        principals = {
            s["account"][0] for s in manifest["auth"]["statements"] if s["identity"]
        }
        assert principals == set(users[:3]), principals
        invoke("wb", "verify")
        clean("wb")
        for e in ports:
            invoke(e, "load")
            invoke(e, "verify")
            assert not q(e, f"SELECT User FROM mysql.user WHERE User='{outsider}'")
            q(
                e,
                f"CREATE DATABASE {other.lower()}; CREATE TABLE {other.lower()}.notes(ItemId INT)",
            )
            for u in users[:3]:
                q(
                    e,
                    f"ALTER USER '{u}'@'localhost' IDENTIFIED BY '{password}' ACCOUNT UNLOCK",
                )
                login(e, u, f"SELECT * FROM {other.lower()}.notes")
            scope = db.lower()
            login(e, table_user, f"SELECT n FROM {scope}.notes", "23")
            login(e, column_user, f"SELECT ItemId FROM {scope}.notes", "11")
            login(e, column_user, f"SELECT n FROM {scope}.notes")
            login(e, procedure_user, f"CALL {scope}.readme()", "23")
            login(e, procedure_user, f"CALL {scope}.ReadMe()", "23")
            login(e, procedure_user, f"SELECT * FROM {scope}.notes")
            print(
                json.dumps({"source": "wb", "target": e, "status": "ok", "users": 3}),
                flush=True,
            )
            clean(e)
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
