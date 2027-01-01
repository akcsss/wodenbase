#!/usr/bin/env python3
"""Exercise account administration with real TLS, text and binary clients on loopback."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from threading import Barrier
import os
import re
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import time

import mysql.connector
import pymysql

REQUIRES_SERVER = True


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def connect(port, user, password):
    return pymysql.connect(
        host="127.0.0.1", port=port, user=user, password=password, autocommit=True,
        ssl={"check_hostname": False}, read_timeout=30, write_timeout=30,
    )


def query(connection, sql):
    with connection.cursor() as cur:
        cur.execute(sql)
        return cur.fetchall() if cur.description else ()


def expect_error(connection, statement, code):
    try:
        query(connection, statement)
    except pymysql.MySQLError as error:
        require(error.args[0] == code, f"expected {code}, got {error.args[0]}")
        return
    raise AssertionError(f"expected error {code}")


@contextmanager
def instance(binary, root, plugin, secret):
    root.mkdir(exist_ok=True)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = {k: v for k, v in os.environ.items() if not k.startswith(("WB_", "MYDB_"))}
    env.update(WB_DATA_DIR=str(root / "data"), WB_ROOT_PASSWORD=secret,
               WB_DEFAULT_AUTH_PLUGIN=plugin, TMPDIR=str(root), WB_DURABILITY="strict")
    with (root / "server.log").open("ab") as log:
        proc = subprocess.Popen([str(binary), "--host", "127.0.0.1", "--port", str(port)],
                                cwd=root, env=env, stdout=log, stderr=subprocess.STDOUT)
    try:
        deadline = time.monotonic() + 90
        while True:
            if proc.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError("server did not become ready")
            try:
                conn = connect(port, "root", secret)
                break
            except pymysql.OperationalError as exc:
                if exc.args[0] != 2003:
                    raise
                time.sleep(0.1)
        with conn:
            yield port, conn
    finally:
        if proc.poll() is None:
            proc.terminate()
        try:
            code = proc.wait(timeout=40)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
            raise
        require(code == 0, f"server exited with {code}")


def status(admin, *fields):
    values = dict(query(admin, "SHOW WB AUTH STATUS"))
    return tuple(int(values[field]) for field in fields)


def check_prepared(port, password, text_rows, admin):
    with mysql.connector.connect(host="127.0.0.1", port=port, user="reader",
                                 password=password, use_pure=True, ssl_disabled=False,
                                 autocommit=True, connection_timeout=15) as conn:
        with conn.cursor(prepared=True) as cursor:
            cursor.execute("SHOW WB AUTH SOURCES")
            require(tuple(cursor.column_names) == ("Kind", "Principal", "Role_path", "Statement"),
                    "prepared output columns")
            require(tuple(cursor.fetchall()) == text_rows, "prepared and text reports differ")
            cursor.execute("SELECT id FROM test.t WHERE id=%s", (17,))
            require(cursor.fetchall() == [(17,)], "prepared role query")
            cursor.execute("SELECT id FROM test.t WHERE id=%s", (42,))
            require(cursor.fetchall() == [], "prepared rebind")
            fields = ("catalog_epoch", "catalog_publications", "column_bindings")
            before = status(admin, *fields)
            for statement in [
                "CREATE USER IF NOT EXISTS reader",
                "ALTER USER IF EXISTS absent ACCOUNT LOCK",
                "DROP USER IF EXISTS absent",
                "GRANT report_r TO reader",
                "GRANT USAGE ON *.* TO reader",
                "SET DEFAULT ROLE ALL TO reader",
            ]:
                query(admin, statement)
                cursor.execute("SELECT id FROM test.t WHERE id=%s", (17,))
                require(cursor.fetchall() == [(17,)], "prepared read after " + statement)
                require(status(admin, *fields) == before, "unexpected invalidation by " + statement)
            query(admin, "CREATE USER idle ACCOUNT LOCK")
            query(admin, "CREATE ROLE idle_r")
            for statement in [
                "GRANT idle_r TO idle",
                "REVOKE idle_r FROM idle",
                "GRANT SELECT(id) ON test.t TO idle",
                "REVOKE SELECT(id) ON test.t FROM idle",
            ]:
                query(admin, statement)
                cursor.execute("SELECT id FROM test.t WHERE id=%s", (17,))
                require(cursor.fetchall() == [(17,)], "unrelated grant changed row")
                require(status(admin, "column_bindings") == before[2:], "unrelated rebind")
            query(admin, "REVOKE SELECT(id) ON test.t FROM base_r")
            try:
                cursor.execute("SELECT id FROM test.t WHERE id=%s", (17,))
            except mysql.connector.Error as exc:
                require(exc.errno in (1142, 1143), "unexpected error after revoke")
            else:
                raise AssertionError("prepared read retained revoked privileges")
            query(admin, "GRANT SELECT(id) ON test.t TO base_r")


def check_pool(port, admin):
    password = secrets.token_hex(20)
    query(admin, f"CREATE USER pooled IDENTIFIED BY '{password}' "
                 "DEFAULT ROLE report_r WITH MAX_USER_CONNECTIONS 8")
    barrier = Barrier(8, timeout=30)

    def worker(_):
        with mysql.connector.connect(host="127.0.0.1", port=port, user="pooled",
                                     password=password, use_pure=True, ssl_disabled=False,
                                     autocommit=True, connection_timeout=15) as conn:
            with conn.cursor() as cur:
                cur.execute("SELECT CONNECTION_ID()")
                cid, = cur.fetchone()
                for _ in range(8):
                    cur.execute("SET ROLE NONE")
                    conn.cmd_reset_connection()
                    cur.execute("SELECT CURRENT_ROLE()")
                    require(cur.fetchone() == ("NONE",), "RESET reactivated a role")
                    cur.execute("BEGIN")
                    cur.execute("SELECT 1")
                    cur.fetchall()
                    barrier.wait()
                    conn.cmd_change_user(username="pooled", password=password, database="test")
                    cur.execute("SELECT CONNECTION_ID(), CURRENT_ROLE()")
                    require(cur.fetchone() == (cid, "`report_r`@`%`"), "CHANGE_USER identity")
                barrier.wait()

    with ThreadPoolExecutor(8) as pool:
        list(pool.map(worker, range(8)))


def check_rotation(port, admin):
    old = secrets.token_hex(20)
    query(admin, f"CREATE USER rotating IDENTIFIED BY '{old}'")

    def login(password, lookups):
        before, = status(admin, "account_matches")
        with connect(port, "rotating", password) as client:
            require(query(client, "SELECT CURRENT_USER()") == (("rotating@%",),), "rotation")
        require(status(admin, "account_matches") == (before + lookups,), "credential lookup count")

    for prefix in ["ALTER USER rotating IDENTIFIED BY ", "SET PASSWORD FOR rotating="]:
        new = secrets.token_hex(20)
        query(admin, f"{prefix}'{new}' RETAIN CURRENT PASSWORD")
        login(new, 1)
        login(old, 2)
        query(admin, "FLUSH PRIVILEGES")
        login(old, 2)
        login(old, 1)
        login(new, 2)
        login(new, 1)
        query(admin, "ALTER USER rotating DISCARD OLD PASSWORD")
        old = new


def check(binary, root):
    secret = secrets.token_hex(24)
    reader = secrets.token_hex(20)
    export = "SHOW WB AUTH EXPORT FOR 'reader'@'%'"
    default = "caching_sha2_password"
    for plugin in [default, "mysql_native_password", "sha256_password"]:
        with instance(binary, root / plugin, plugin, secret) as (port, admin):
            require(query(admin, "SELECT @@GLOBAL.default_authentication_plugin") == ((plugin,),),
                    "startup plugin variable")
            require(query(admin, "SHOW GLOBAL VARIABLES LIKE 'default_authentication_plugin'")[0][1]
                    == plugin, "startup plugin SHOW")
            if plugin == default:
                page = Path(__file__).resolve().parents[1] / "docs/statement/account/show-privileges.md"
                index = page.read_text().split("## Dynamic privilege index")[1].split("## ")[0]
                documented = re.findall(r"`([A-Z][A-Z0-9_]+)`", index)
                reported = [name for name, _, comment in query(admin, "SHOW PRIVILEGES")
                            if comment == "Dynamic privilege"]
                require(sorted(documented) == sorted(reported), "privilege index differs from SHOW")
            query(admin, "CREATE TABLE test.t(id INT PRIMARY KEY)")
            query(admin, "INSERT INTO test.t VALUES (17)")
            query(admin, "CREATE ROLE base_r, report_r")
            query(admin, "GRANT SELECT(id) ON test.t TO base_r")
            query(admin, "GRANT base_r TO report_r WITH ADMIN OPTION")
            query(admin, f"CREATE USER reader IDENTIFIED BY '{reader}' "
                         "DEFAULT ROLE report_r, report_r REQUIRE SSL")
            require(query(admin, "SELECT plugin FROM mysql.user WHERE User='reader'") == ((plugin,),),
                    "new account default")
            matches, = status(admin, "account_matches")
            with connect(port, "reader", reader) as client:
                if plugin == default:
                    require(status(admin, "account_matches") == (matches + 1,), "hot login rematched")
                require(query(client, "SELECT id FROM test.t") == ((17,),), "default role login")
                query(client, "ALTER USER CURRENT_USER() DEFAULT ROLE report_r")
                query(client, "SET ROLE DEFAULT")
                sources = query(client, "SHOW WB AUTH SOURCES")
                require(any("base_r" in row[2] and "SELECT" in row[3] for row in sources),
                        "inherited role path")
                if plugin == default:
                    check_prepared(port, reader, sources, admin)
                    check_pool(port, admin)
                    check_rotation(port, admin)
            if plugin == default:
                query(admin, "FLUSH PRIVILEGES")
                matches, = status(admin, "account_matches")
                with connect(port, "reader", reader) as client:
                    require(query(client, "SELECT id FROM test.t") == ((17,),), "cold login")
                require(status(admin, "account_matches") == (matches + 2,), "full login matches")
            for suffix in ["NONE", "ALL", "report_r"]:
                query(admin, "ALTER USER IF EXISTS absent DEFAULT ROLE " + suffix)
                warnings = query(admin, "SHOW WARNINGS")
                require(len(warnings) == 1 and warnings[0][:2] == ("Note", 3162), "missing Note")
            for sql in ["CREATE USER incomplete WITH", "ALTER USER reader REQUIRE CIPHER 'x' AND"]:
                expect_error(admin, sql, 1064)
            require(query(admin, "SELECT COUNT(*) FROM mysql.default_roles WHERE User='reader'")
                    == ((1,),), "duplicate defaults")
            if plugin == default:
                original = query(admin, export)
                require(all(reader not in line[2] and "IDENTIFIED" not in line[2] for line in original),
                        "unexpected authentication material in grant export")
        print(plugin, "passed", flush=True)
    with instance(binary, root / default, default, secret) as (_, admin):
        require(query(admin, export) == original, "source reopen changed export")
    for create in [True, False]:
        with instance(binary, root / "restore", default, secret) as (_, target):
            if create:
                query(target, "CREATE TABLE test.t(id INT PRIMARY KEY)")
                for _, _, statement in original:
                    query(target, statement)
            require(query(target, export) == original, "restored role graph differs")
            require(query(target, "SELECT account_locked FROM mysql.user WHERE User='reader'")
                    == (("Y",),), "restored account should be locked")
    print("SQL replay and restart passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    scratch = Path("/tmp/mydb/auth-management")
    scratch.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch) as path:
        check(args.binary.resolve(strict=True), Path(path))
