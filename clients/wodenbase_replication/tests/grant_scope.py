"""Exercise actual database access after scoped and full grant migration."""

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
        raise ValueError("two distinct disposable servers required")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    tag = "sc" + secrets.token_hex(5)
    db = tag + "_a"
    sibling = tag + "xa"
    second = tag + "_b"
    literal = tag + r"\_a"
    pattern = tag + r"\_%"
    users = ("literal", "some", "single", "combo", "nested", "normal", "other")
    pw = secrets.token_hex(16)

    def q(e, statement):
        return sql(ports[e], passwords[e], statement)

    def use(e, user, statement, allowed=True):
        p = subprocess.run(
            [
                os.getenv("MYSQL", "mysql"),
                "--no-defaults",
                "-h127.0.0.1",
                f"-P{ports[e]}",
                f"-u{tag}{user}",
                "-BN",
                "-e",
                statement,
            ],
            env=dict(os.environ, MYSQL_PWD=pw),
            text=True,
            capture_output=True,
            check=False,
            timeout=60,
        )
        if allowed and p.returncode:
            raise AssertionError((e, user, statement, p.stderr))
        if not allowed and (not p.returncode or "1142" not in p.stderr):
            raise AssertionError((e, user, statement, p.returncode, p.stderr))
        return p.stdout.strip()

    def cmd(e, op, d, *args, error=None):
        p = subprocess.run(
            [WR, op, "--dir", d, "-P", str(ports[e]), "--threads", "3", *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            text=True,
            capture_output=True,
            check=False,
            timeout=90,
        )
        if error and (not p.returncode or error not in p.stderr):
            raise AssertionError((op, error, p.stderr))
        if not error and p.returncode:
            raise RuntimeError(p.stderr)

    def account(u):
        return f"'{tag}{u}'@'localhost'"

    def clean(e):
        q(
            e,
            "DROP USER IF EXISTS "
            + ",".join(map(account, users))
            + f";DROP ROLE IF EXISTS '{tag}leaf','{tag}parent'; DROP DATABASE IF EXISTS {db}; DROP DATABASE IF EXISTS {sibling};DROP DATABASE IF EXISTS {second}",
        )

    def extras(e):
        q(
            e,
            f"CREATE DATABASE {sibling};CREATE TABLE {sibling}.t(id INT PRIMARY KEY);INSERT INTO {sibling}.t VALUES (9); CREATE DATABASE {second};CREATE TABLE {second}.t(id INT PRIMARY KEY);INSERT INTO {second}.t VALUES(8)",
        )

    def seed(e):
        extras(e)
        q(
            e,
            f"CREATE DATABASE {db};CREATE TABLE {db}.t(id INT PRIMARY KEY);INSERT INTO {db}.t VALUES(1); "
            + ";".join(f"CREATE USER {account(u)} ACCOUNT LOCK" for u in users),
        )
        q(
            e,
            f"""
        CREATE ROLE '{tag}leaf','{tag}parent';
        GRANT SELECT ON `{literal}`.* TO {account("literal")};
        GRANT SELECT ON `{pattern}`.* TO {account("some")} WITH GRANT OPTION;
        GRANT SELECT ON `{db}`.* TO {account("single")};
        GRANT SELECT ON `{pattern}`.* TO {account("combo")};
        GRANT INSERT ON `{literal}`.* TO {account("combo")};
        GRANT SELECT ON `{pattern}`.* TO '{tag}leaf';
        GRANT '{tag}leaf' TO '{tag}parent';
        GRANT '{tag}parent' TO {account("nested")} WITH ADMIN OPTION;
        SET DEFAULT ROLE '{tag}parent' TO {account("nested")};
        GRANT SELECT ON {db}.t TO {account("normal")};
        GRANT '{tag}leaf' TO {account("normal")};
        GRANT UPDATE ON {second}.t TO {account("normal")};
        GRANT SELECT ON {sibling}.* TO {account("other")};""",
        )

    def unlock(e, selected):
        for u in selected:
            q(e, f"ALTER USER {account(u)} IDENTIFIED BY '{pw}' ACCOUNT UNLOCK")

    active = ("combo", "single", "some")

    def scoped(e, source):
        selected = users[:-1]
        for u in selected:
            assert (
                q(e, f"SELECT ACCOUNT_LOCKED FROM mysql.user WHERE User='{tag}{u}'")
                == ("N" if u in active else "Y")
            )
        assert not q(e, f"SELECT User FROM mysql.user WHERE User='{tag}other'")
        unlock(e, [u for u in selected if u not in active])
        for u in selected:
            allowed = u != "combo" or source == "wb"
            result = use(e, u, f"SELECT id FROM {db}.t", allowed)
            if allowed:
                assert result == "1"
            for outside in (sibling, second):
                use(e, u, f"SELECT id FROM {outside}.t", False)
        use(e, "combo", f"INSERT INTO {db}.t VALUES(2)")
        assert q(e, f"SELECT COUNT(*) FROM {db}.t") == "2"
        q(e, f"DELETE FROM {db}.t WHERE id=2")
        assert (
            q(e, f"SELECT DISTINCT HEX(Db) FROM mysql.db WHERE User LIKE '{tag}%'")
            == literal.encode().hex().upper()
        )
        assert "WITH GRANT OPTION" in q(e, f"SHOW GRANTS FOR {account('some')}")
        assert "WITH ADMIN OPTION" in q(e, f"SHOW GRANTS FOR {account('nested')}")
        assert second not in q(e, f"SHOW GRANTS FOR {account('normal')}")

    for e in ports:
        if q(e, f"SELECT User FROM mysql.user WHERE User LIKE '{tag}%'") or q(
            e,
            f"SELECT schema_name FROM information_schema.schemata WHERE schema_name LIKE '{tag}%'",
        ):
            raise RuntimeError("existing fixture")
    try:
        for src in ports:
            seed(src)
            # Establish effective input permissions independently of SHOW.
            unlock(src, active)
            use(src, "combo", f"SELECT id FROM {db}.t", src == "wb")
            use(src, "combo", f"INSERT INTO {db}.t VALUES(2)")
            q(src, f"DELETE FROM {db}.t WHERE id=2")
            assert use(src, "single", f"SELECT id FROM {sibling}.t") == "9"
            assert use(src, "some", f"SELECT id FROM {second}.t") == "8"
            folder = root / src
            cmd(src, "dump", folder, "-D", db)
            m = json.loads((folder / "manifest.json").read_text())
            assert m["auth"]["policy"] == {
                "related": True,
                "wodenbase": src == "wb",
                "fold_identifiers": q(src, "SELECT @@lower_case_table_names") != "0",
                "partial_revokes": False,
            }
            assert pw not in (folder / "manifest.json").read_text()
            assert all(pw not in f.read_text() for f in (folder / "auth").glob("*.sql"))
            listed = root / f"listed-{src}"
            cmd(src, "dump", listed, "-D", db, "--users", f"{tag}single@localhost")
            clean(src)
            for dst in ports:
                extras(dst)
                cmd(dst, "load", folder)
                cmd(dst, "verify", folder)
                scoped(dst, src)
                cmd(dst, "verify", folder)
                q(
                    dst,
                    f"SET DEFAULT ROLE '{tag}leaf' TO {account('normal')}; UPDATE {db}.t SET id=71",
                )
                cmd(
                    dst,
                    "load",
                    folder,
                    "--on-existing",
                    "drop",
                    error="authorization mismatch",
                )
                assert q(dst, f"SELECT id FROM {db}.t") == "71"
                q(dst, f"UPDATE {db}.t SET id=1")
                cmd(dst, "verify", folder, error="authorization mismatch")
                q(
                    dst,
                    f"SET DEFAULT ROLE NONE TO {account('normal')}; GRANT DELETE ON `{literal}`.* TO {account('normal')}",
                )
                cmd(dst, "verify", folder, error="authorization mismatch")
                q(dst, f"REVOKE DELETE ON `{literal}`.* FROM {account('normal')}")
                cmd(dst, "verify", folder)
                q(dst, f"GRANT SELECT ON {second}.t TO {account('normal')}")
                cmd(dst, "verify", folder)
                clean(dst)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "target": dst,
                            "case": "related",
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
                extras(dst)
                cmd(dst, "load", listed)
                cmd(dst, "verify", listed)
                assert q(dst, f"SELECT ACCOUNT_LOCKED FROM mysql.user WHERE User='{tag}single'") == "N"
                assert use(dst, "single", f"SELECT id FROM {sibling}.t") == "9"
                assert use(dst, "single", f"SELECT id FROM {db}.t") == "1"
                use(dst, "single", f"SELECT id FROM {second}.t", False)
                clean(dst)
                print(
                    json.dumps(
                        {"source": src, "target": dst, "case": "listed", "status": "ok"}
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
