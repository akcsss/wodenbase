"""Exercise target session foreign key checks on disposable servers."""
import argparse
import os
from pathlib import Path
import secrets
import subprocess
import tempfile

from benchmark import WR, sql


def check(mysql, wb, root):
    assert mysql != wb
    src, dst = (os.getenv(f"WR_{server}_PASSWORD", "") for server in ("MYSQL", "WB"))
    db = "wr_fk_" + secrets.token_hex(6)
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src,
               WB_REPLICATION_TARGET_PASSWORD=dst)

    def target(stmt):
        return sql(wb, dst, stmt)

    def run(op, *args, error=None):
        port = wb if op in ("load", "verify") else mysql
        flags = ["-P", str(port)]
        if op in ("copy", "dump", "diff", "repair"):
            flags.extend(["-D", db])
        if op in ("copy", "diff", "repair"):
            flags.extend(["--target-port", str(wb)])
        else:
            flags.extend(["--dir", root / "dump"])
        result = subprocess.run([WR, op, *flags, *args], text=True, capture_output=True,
                                env=dict(env, WB_REPLICATION_PASSWORD=src if port == mysql else dst),
                                timeout=60)
        assert result.returncode == (1 if error else 0), (op, args, result.stderr)
        if error:
            assert error in result.stderr, result.stderr
        return result.stderr

    def check_restored():
        assert target(f"SELECT * FROM {db}.child ORDER BY id") == "1\t1\t1\n2\t1\t2"
        assert "fk_pair" in target(f"SHOW CREATE TABLE {db}.child")
        assert target("SELECT @@global.foreign_key_checks,@@session.foreign_key_checks") == "1\t1"
        bad = subprocess.run(
            [os.getenv("MYSQL", "mysql"), "--no-defaults", "-h127.0.0.1", "-P", str(wb),
             "-uroot", "-e", f"INSERT INTO {db}.child VALUES (3,1,3)"],
            env=dict(os.environ, MYSQL_PWD=dst), text=True, capture_output=True, timeout=15)
        assert bad.returncode and "1452" in bad.stderr, bad.stderr

    assert not sql(mysql, src, f"SHOW DATABASES LIKE '{db}'")
    assert not target(f"SHOW DATABASES LIKE '{db}'")
    try:
        sql(mysql, src, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE parent(a INT,b INT,PRIMARY KEY(a,b));
            CREATE TABLE child(id INT PRIMARY KEY,a INT,b INT,
                CONSTRAINT fk_pair FOREIGN KEY(a,b) REFERENCES parent(a,b));
            INSERT INTO parent VALUES(1,1);
            SET SESSION foreign_key_checks=0;
            INSERT INTO child VALUES(1,1,1),(2,1,2);
            SET SESSION foreign_key_checks=1;""")
        run("dump", "--users", "none")
        for op in ("copy", "load"):
            # Parallel LOCAL defers ADD CONSTRAINT to the coordinator.
            # INSERT creates the constraint before the worker writes the child.
            for path in (["--threads", "4"], ["--threads", "2", "--no-local-infile"]):
                mode = [] if "--no-local-infile" not in path else ["--foreign-key-checks", "off"]
                log = run(op, *path, *mode)
                assert "target foreign_key_checks=off" in log
                check_restored()
                run("verify" if op == "load" else "diff")
                target(f"DROP DATABASE {db}")
                log = run(op, *path, "--foreign-key-checks", "on", error="1452")
                assert "target foreign_key_checks=on" in log
                if "--no-local-infile" not in path:
                    assert "validating foreign key" in log, log
                else:
                    early = log.split("Error: ", 1)[0]
                    assert "starting rollback" in early and "1452" in early and "child" in early, log
                target(f"DROP DATABASE {db}")
                print(op, path, "off/on OK")
        for op in ("dump", "diff", "verify", "repair"):
            run(op, "--foreign-key-checks", "off", error="applies to copy and load only")
    finally:
        sql(mysql, src, f"DROP DATABASE IF EXISTS {db}")
        target(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        check(args.mysql, args.wb, Path(tmp))
