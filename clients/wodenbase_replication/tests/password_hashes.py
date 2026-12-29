"""Check actual client logins on two disposable local servers, MySQL 8 and Wodenbase."""
import argparse
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile

from benchmark import WR, sql


def check(mysql, wb, root):
    db = "wra" + secrets.token_hex(5)
    src = os.getenv("WR_MYSQL_PASSWORD", "")
    dst = os.getenv("WR_WB_PASSWORD", "")
    password = "T!" + secrets.token_hex(14) + "a9"
    plugins = {"cache": "caching_sha2_password", "native": "mysql_native_password",
               "sha": "sha256_password", "locked": "caching_sha2_password",
               "expired": "caching_sha2_password", "cert": "caching_sha2_password"}
    policy = {"cache": "REQUIRE SSL PASSWORD EXPIRE INTERVAL 90 DAY",
              "native": "PASSWORD EXPIRE NEVER", "locked": "ACCOUNT LOCK",
              "expired": "PASSWORD EXPIRE", "cert": "REQUIRE SUBJECT '/CN=wr'"}
    users = [*plugins, "role", "empty"]

    def account(key):
        return f"'{db}{key}'@'%'"

    def query(port, stmt):
        return sql(port, src if port == mysql else dst, stmt)

    def login(port, key, pwd, success, tls=True):
        cmd = [os.getenv("MYSQL", "mysql"), "--no-defaults", "-h127.0.0.1",
               "-P", str(port), "-u", db + key, "-BN",
               "--ssl-mode=" + ("REQUIRED" if tls else "DISABLED"),
               "-e", f"SELECT i FROM {db}.t"]
        proc = sp.run(cmd, capture_output=True, env=dict(os.environ, MYSQL_PWD=pwd))
        if success:
            assert proc.returncode == 0 and proc.stdout.strip() == b"17", (key, proc.stderr)
        elif key == "expired":
            assert proc.returncode and (b"expired-password" in proc.stdout or
                                        b"ERROR 1862" in proc.stderr or b"ERROR 1820" in proc.stderr)
        else:
            assert proc.returncode and (b"ERROR 1045" in proc.stderr or b"ERROR 3118" in proc.stderr), (key, proc.stderr)

    def run(cmd, *opts, fail=None):
        args = [WR, cmd, "-P", str(wb if cmd in ("load", "verify") else mysql)]
        if cmd == "copy":
            args += ["--target-port", str(wb)]
        if cmd in ("dump", "copy"):
            args += ["-D", db]
        env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src,
                   WB_REPLICATION_TARGET_PASSWORD=dst,
                   WB_REPLICATION_PASSWORD=src if cmd == "dump" else dst)
        p = sp.run([*args, *opts], env=env, capture_output=True, timeout=60)
        assert all(x not in p.stdout + p.stderr for x in (password.encode(), b"$A$", b"$5$"))
        if fail:
            assert p.returncode and fail in p.stderr, p.stderr
        else:
            assert not p.returncode, p.stderr

    def cleanup(port):
        query(port, f"DROP DATABASE IF EXISTS {db}; DROP USER IF EXISTS " +
              ",".join(map(account, users)))

    for port in (mysql, wb):
        assert not query(port, f"SHOW DATABASES LIKE '{db}'")
        assert not query(port, f"SELECT User FROM mysql.user WHERE User LIKE '{db}%'")
    try:
        query(mysql, f"CREATE DATABASE {db}; CREATE TABLE {db}.t(i INT PRIMARY KEY); INSERT INTO {db}.t VALUES (17);"
              f"CREATE ROLE {account('role')}; GRANT SELECT ON {db}.* TO {account('role')};"
              f"CREATE USER {account('empty')}; GRANT SELECT ON {db}.* TO {account('empty')}")
        for key, plugin in plugins.items():
            user = account(key)
            query(mysql, f"CREATE USER {user} IDENTIFIED WITH {plugin} BY '{password}' {policy.get(key,'')};"
                  f"GRANT {account('role')} TO {user}; SET DEFAULT ROLE {account('role')} TO {user}")
        for key in ("cache", "native", "sha"):
            login(mysql, key, password, True)
        fields = ("SELECT User,plugin,HEX(authentication_string),account_locked,password_expired,"
                  "ssl_type,HEX(x509_subject),password_lifetime FROM mysql.user "
                  f"WHERE User LIKE '{db}%' AND User NOT IN ('{db}role','{db}empty') ORDER BY User")
        expected = query(mysql, fields)
        for method in ("copy", "dump"):
            if method == "copy":
                run("copy")
            else:
                folder = root / "accounts"
                run("dump", "--dir", folder)
                files = list((folder / "auth").glob("*.sql"))
                assert files
                if os.name == "posix":
                    assert (folder / "auth").stat().st_mode & 0o077 == 0
                    assert all(f.stat().st_mode & 0o077 == 0 for f in files)
                assert all(password.encode() not in f.read_bytes() for f in files)
                assert b"$A$" not in (folder / "manifest.json").read_bytes()
                # A duplicate row fails after identity creation. No new user
                # may be activated on a partial restore.
                query(wb, f"CREATE DATABASE {db}; CREATE TABLE {db}.t(i INT PRIMARY KEY); "
                          f"INSERT INTO {db}.t VALUES (17)")
                run("load", "--dir", folder, "--on-existing", "append", fail=b"loading")
                assert query(wb, f"SELECT account_locked FROM mysql.user WHERE User='{db}native'") == "Y"
                login(wb, "native", password, False)
                cleanup(wb)
                run("load", "--dir", folder)
                run("verify", "--dir", folder)
            assert expected == query(wb, fields), "credential or policy mismatch"
            for key in ("cache", "native", "sha"):
                login(wb, key, password, True)
                login(wb, key, password + "x", False)
                login(wb, key, password, True)
            login(wb, "cache", password, False, tls=False)
            for key in ("locked", "expired", "cert", "role", "empty"):
                login(wb, key, "" if key in ("role", "empty") else password, False)
            if method == "dump":
                query(wb, f"ALTER USER {account('native')} IDENTIFIED BY '{password}B'")
                run("load", "--dir", folder, "--on-existing", "drop")
                login(wb, "native", password + "B", True)
                login(wb, "native", password, False)
            cleanup(wb)
            print(method, "original passwords, wrong passwords, roles and policies OK")
        run("copy", "--skip-password-hashes")
        login(wb, "native", password, False)
        assert query(wb, f"SELECT account_locked,LENGTH(authentication_string) FROM mysql.user "
                         f"WHERE User='{db}native'") == "Y\t0"
        cleanup(wb)
        run("copy", "--users", "none")
        assert not query(wb, f"SELECT User FROM mysql.user WHERE User LIKE '{db}%'")
        query(mysql, f"ALTER USER {account('cache')} IDENTIFIED BY '{password}C' RETAIN CURRENT PASSWORD")
        run("dump", "--dir", root / "dual", fail=b"dual-password")
        run("dump", "--dir", root / "skip", "--include-password-hashes=false")
        assert all(b"IDENTIFIED" not in f.read_bytes() for f in (root / "skip/auth").glob("*.sql"))
        print("opt-outs, existing accounts and dual password guard OK")
    finally:
        for port in (mysql, wb):
            cleanup(port)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    assert args.mysql != args.wb
    with tempfile.TemporaryDirectory() as temp:
        check(args.mysql, args.wb, Path(temp))
