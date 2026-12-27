"""Exercise parallel writers and pre-commit rollback on two disposable instances."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile

from benchmark import WR, sql


def check(mysql, wb, large=False):
    db = "wr_batch_" + secrets.token_hex(5)
    source = os.getenv("WR_MYSQL_PASSWORD", "")
    target = os.getenv("WR_WB_PASSWORD", "")
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=source,
               WB_REPLICATION_TARGET_PASSWORD=target)

    def run(*args, status=0):
        result = sp.run([WR, *args, "-P", str(mysql), "--target-port", str(wb),
                         "--threads", "4", "-D", db], env=env, timeout=180,
                        capture_output=True, text=True)
        assert result.returncode == status, (args, result.stderr[-1600:])
        if status == 1:
            return result.stderr
        if result.stdout:
            return json.loads(result.stdout)
        return None

    def dst(stmt):
        return sql(wb, target, f"USE {db}; {stmt}")

    for port, password in [(mysql, source), (wb, target)]:
        assert not sql(port, password, f"SHOW DATABASES LIKE '{db}'")

    try:
        sql(mysql, source, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE t(id INT PRIMARY KEY, v VARCHAR(1500));
            CREATE TABLE u(id INT PRIMARY KEY, n INT UNIQUE);
            INSERT INTO u VALUES (1,1),(2,2);
            SET SESSION cte_max_recursion_depth=5000;
            INSERT INTO t WITH RECURSIVE s AS
                (SELECT 1 i UNION ALL SELECT i+1 FROM s WHERE i<4096)
                SELECT i, CONCAT('a;''b', REPEAT('c',1200),i) FROM s;""")
        if large:
            sql(mysql, source, f"""USE {db};
                CREATE TABLE big(id INT PRIMARY KEY, v VARCHAR(800));
                SET SESSION cte_max_recursion_depth=100005;
                INSERT INTO big WITH RECURSIVE s AS
                   (SELECT 1 i UNION ALL SELECT i+1 FROM s WHERE i<100001)
                   SELECT i,REPEAT('w',700) FROM s""")
        sp.run([WR, "copy", "-P", str(mysql), "--target-port", str(wb), "-D", db],
               check=True, env=env, stdout=sp.PIPE, timeout=180)
        dst("""UPDATE t SET v='bad'; DELETE FROM t WHERE id<=600;
               INSERT INTO t SELECT id+5000,'extra' FROM t WHERE id<=1200""")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "diff.json"
            report = run("diff", status=2)
            path.write_text(json.dumps(report))
            assert path.stat().st_size > 4 * 1024**2
            args = ["repair", "--parallel", "--input", path]
            preview = run(*args, "--dry-run")
            expected = dict(insert=600, update=3496, delete=600)
            assert preview["workers"] == 4 and preview["planned"] == expected, preview
            assert not any(preview["applied"].values())
            dst("UPDATE t SET v='newer' WHERE id=4096")
            assert "stale" in run(*args, status=1)
            assert dst("SELECT count(*) FROM t WHERE v='bad'") == "3495"
            dst("UPDATE t SET v='bad' WHERE id=4096")
            applied = run(*args)
            assert applied["applied"] == expected and applied["workers"] == 4
            assert run(*args)["already_equal"] == 4696
            assert run("diff")["summary"]["reported"] == 0
            report["differences"].append(report["differences"][0])
            path.write_text(json.dumps(report))
            assert "duplicate repair identity" in run(*args, status=1)
        print("parallel inserts, updates, deletes, spill, stale input and replay OK")
        dst("""UPDATE t SET v='again'; UPDATE u SET n=3 WHERE id=1;
            UPDATE u SET n=1 WHERE id=2; UPDATE u SET n=2 WHERE id=1""")
        err = run("repair", "--parallel", status=1)
        assert "rolled back" in err and "duplicate" in err.lower(), err
        assert dst("SELECT count(*) FROM t WHERE v='again'") == "4096"
        dst("UPDATE u SET n=3 WHERE id=1; UPDATE u SET n=2 WHERE id=2; UPDATE u SET n=1 WHERE id=1")
        outcome = run("repair", "--parallel")
        assert outcome["workers"] == 4 and outcome["applied"]["update"] == 4096, outcome
        assert run("diff")["summary"]["reported"] == 0
        print("parallel rollback across workers and live repair OK")
        # The changed field is tiny but each live row carries 32 KiB.
        # The first block must be subdivided after reading the source.
        sql(mysql, source, f"""USE {db};
            CREATE TABLE wide(id INT PRIMARY KEY, v INT, pad MEDIUMTEXT);
            INSERT INTO wide SELECT id,1,REPEAT('x',32768) FROM t WHERE id<=600""")
        dst("""CREATE TABLE wide(id INT PRIMARY KEY, v INT, pad MEDIUMTEXT);
            INSERT INTO wide SELECT id,2,REPEAT('x',32768) FROM t WHERE id<=600""")
        wide = run("repair", "--parallel", "-t", "wide")
        assert wide["applied"] == dict(insert=0, update=600, delete=0), wide
        assert not run("diff", "-t", "wide")["differences"]
        print("wide rows subdivided and verified OK")
        if large:
            expected = dict(insert=0, update=100001, delete=0)
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp) / "large.json"
                dst("UPDATE big SET v='changed'")
                run("diff", "-t", "big", "--output", path, status=2)
                assert path.stat().st_size > 64 * 1024**2
                saved = run("repair", "--parallel", "--input", path)
                assert saved["applied"] == expected and saved["workers"] == 4
                assert not run("diff", "-t", "big")["differences"]
            dst("UPDATE big SET v='changed'")
            live = run("repair", "--parallel", "-t", "big")
            assert live["applied"] == expected and live["workers"] == 4
            assert not run("diff", "-t", "big")["differences"]
            print("100001 rows and >64 MiB from both saved and live reports OK")
    finally:
        for port, password in [(wb, target), (mysql, source)]:
            sql(port, password, f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    parser.add_argument("--large", action="store_true", help="exercise >100000 rows and >64 MiB")
    args = parser.parse_args()
    if args.mysql == args.wb:
        parser.error("use distinct disposable servers")
    check(args.mysql, args.wb, args.large)
