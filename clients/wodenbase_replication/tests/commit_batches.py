"""Commit thresholds, partial failure and whole-table rollback on disposable servers."""
import argparse
import os
import re
import secrets
import subprocess

from benchmark import WR, sql


def check(mysql, wb):
    assert mysql != wb
    src, dst = (os.getenv(f"WR_{name}_PASSWORD", "") for name in ("MYSQL", "WB"))
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src,
               WB_REPLICATION_TARGET_PASSWORD=dst)
    db = "wr_commits_" + secrets.token_hex(6)

    def target(stmt):
        return sql(wb, dst, stmt)

    def copy(flags, rows, size, error=False):
        p = subprocess.run([WR, "copy", "-P", str(mysql), "--target-port", str(wb),
                            "-D", db, "--threads", "1", "--foreign-key-checks", "on",
                            "--commit-rows", str(rows), "--commit-bytes", str(size), *flags],
                           env=env, capture_output=True, text=True, timeout=60)
        assert p.returncode == int(error), p.stderr
        if error:
            assert "1452" in p.stderr, p.stderr
        return p.stderr

    def batches(log, name):
        return [int(n) for n in re.findall(
            rf"batch committed {db}\.{name} batch=\d+ rows=(\d+)", log)]

    assert not sql(mysql, src, f"SHOW DATABASES LIKE '{db}'")
    assert not target(f"SHOW DATABASES LIKE '{db}'")
    try:
        # Text protocol rows in t have four bytes each, including field lengths.
        sql(mysql, src, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE t(id INT PRIMARY KEY, v VARCHAR(16));
            INSERT INTO t VALUES(1,'a'),(2,'b'),(3,'c'),(4,'d'),(5,'e'),(6,'f');
            CREATE TABLE empty_t(id INT PRIMARY KEY);
            CREATE TABLE wide(id INT PRIMARY KEY, v MEDIUMTEXT);
            INSERT INTO wide VALUES (1,'a'),(2,REPEAT('a,b',100000)),(3,NULL);
            CREATE TABLE parent(id INT PRIMARY KEY);
            CREATE TABLE child(id INT PRIMARY KEY, pid INT, FOREIGN KEY(pid) REFERENCES parent(id));
            INSERT INTO parent VALUES (1);""")
        for flags in ([], ["--no-local-infile"]):
            for rows, size, expected in [(0, 0, [6]), (3, 0, [3, 3]), (0, 9, [2, 2, 2]),
                                         (0, 1, [1] * 6), (4, 8, [2, 2, 2]), (4, 100, [4, 2])]:
                log = copy(flags, rows, size)
                assert batches(log, "t") == expected, log
                assert not batches(log, "empty_t"), log
                if size:
                    assert batches(log, "wide") == [1, 1, 1], log
                assert "Copy: 10 rows" in log and "0 dirty" in log, log
                target(f"DROP DATABASE {db}")
        sql(mysql, src, f"""SET SESSION foreign_key_checks=0;
            INSERT INTO {db}.child VALUES(1,1),(2,1),(3,1),(4,2)""")
        for flags in ([], ["--no-local-infile"]):
            for rows, retained in [(2, 2), (0, 0)]:
                log = copy(flags, rows, 0, error=True)
                assert f"{db}.child confirmed batches={retained // 2}, rows={retained}" in log, log
                assert target(f"SELECT COUNT(*) FROM {db}.child") == str(retained), log
                target(f"DROP DATABASE {db}")
        print("LOAD and INSERT commit limits, oversized rows, empty tables and rollback OK")
    finally:
        sql(mysql, src, f"DROP DATABASE IF EXISTS {db}")
        target(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    check(args.mysql, args.wb)
