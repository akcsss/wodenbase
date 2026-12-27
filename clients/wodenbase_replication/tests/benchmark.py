"""CSV benchmark on two disposable local servers. Creates unique schemas only."""
import argparse
import hashlib
import json
import os
import secrets
import subprocess as sp
import tempfile
import time
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[1]
WR = ROOT / "target/release/wodenbase_replication"


def sql(port, password, statement, digest=False):
    command = [os.environ.get("MYSQL", "mysql"), "--no-defaults", "-h", "127.0.0.1",
               "-P", str(port), "-u", "root", "--quick", "-BN", "-e", statement]
    env = dict(os.environ, MYSQL_PWD=password)
    if not digest:
        return sp.check_output(command, env=env).decode().strip()
    checksum = hashlib.sha256()
    with sp.Popen(command, env=env, stdout=sp.PIPE) as process:
        for block in iter(lambda: process.stdout.read(1024 ** 2), b""):
            checksum.update(block)
        if process.wait():
            raise RuntimeError("verification query failed")
    return checksum.hexdigest()


def timed(args, password):
    start = time.perf_counter()
    result = sp.run(args, env=dict(os.environ, WB_REPLICATION_PASSWORD=password),
                    capture_output=True, text=True, check=False)
    elapsed = time.perf_counter() - start
    if result.returncode or "CRITICAL" in result.stderr or "ERROR" in result.stderr:
        raise RuntimeError(result.stderr)
    return elapsed


def prepare(source, db, tables, rows):
    # A bounded CTE, repeated in blocks to avoid a huge temporary table.
    for i in range(tables):
        source(f"CREATE TABLE {db}.sb{i}(id INT PRIMARY KEY,k INT NOT NULL,"
               "c CHAR(120),pad CHAR(60),KEY(k))")
        for offset in range(0, rows, 100_000):
            limit = min(rows - offset, 100_000)
            source(f"SET SESSION cte_max_recursion_depth=100001; INSERT INTO {db}.sb{i} "
                   f"WITH RECURSIVE seq AS (SELECT 1 n UNION ALL SELECT n+1 FROM seq WHERE n<{limit}) "
                   f"SELECT n+{offset},n%1000,RPAD(n,120,'c'),RPAD(n,60,'x') FROM seq")


def fingerprint(run, db, i):
    table = f"{db}.sb{i}"
    indexes = run(f"SELECT INDEX_NAME,COLUMN_NAME,NON_UNIQUE FROM information_schema.statistics "
                  f"WHERE TABLE_SCHEMA='{db}' AND TABLE_NAME='sb{i}' ORDER BY INDEX_NAME")
    return indexes, run(f"SELECT * FROM {table} ORDER BY id", digest=True)


def bench(opts, tables):
    db = "wr_perf_" + secrets.token_hex(5)
    source_pwd = os.getenv("WR_MYSQL_PASSWORD", "")
    target_pwd = os.getenv("WR_WB_PASSWORD", "")

    def source(stmt, **kwargs):
        return sql(opts.mysql, source_pwd, stmt, **kwargs)

    def target(stmt, **kwargs):
        return sql(opts.wb, target_pwd, stmt, **kwargs)

    print(source("SELECT VERSION()"), target("SELECT VERSION()"), db, flush=True)
    if target(f"SHOW DATABASES LIKE '{db}'"):
        raise RuntimeError("target must be empty")
    source(f"CREATE DATABASE {db}")
    try:
        prepare(source, db, tables, opts.rows // tables)
        reference = [fingerprint(source, db, i) for i in range(tables)]
        runs = []
        for i in range(opts.repeats):
            trial = {}
            for wr in ([True, False] if i % 2 == 0 else [False, True]):
                with tempfile.TemporaryDirectory() as tmp:
                    folder = str(Path(tmp) / "files")
                    threads = str(opts.threads)
                    chunk = str(max(1, opts.rows // max(tables, opts.threads)))
                    if wr:
                        common = ["--threads", threads, "--dir", folder]
                        dump = [WR, "dump", "-P", str(opts.mysql), "-D", db, "--chunk-rows", chunk, *common]
                        load = [WR, "load", "-P", str(opts.wb), *common]
                        name = "wr"
                    else:
                        conf = Path(tmp) / "my.cnf"
                        conf.touch(mode=0o600)
                        for pw in (source_pwd, target_pwd):
                            if any(c in pw for c in "\n\r\\\""):
                                raise ValueError("use simple local fixture passwords")
                        conf.write_text(f'[mydumper]\npassword="{source_pwd}"\n'
                                        f'[myloader]\npassword="{target_pwd}"\n')
                        common = ["-h", "127.0.0.1", "-u", "root", "--ssl-mode=REQUIRED",
                                  "--threads", threads, "--max-threads-per-table", threads,
                                  "--defaults-file", str(conf)]
                        dump = ["mydumper", "-P", str(opts.mysql), "-B", db, "-o", folder, "--format=CSV",
                                "--rows", chunk, "--sync-thread-lock-mode=NO_LOCK", *common]
                        load = ["myloader", "-P", str(opts.wb), "-d", folder, "--local-infile",
                                "--checksum=fail", *common]
                        name = "baseline"
                    trial[name+"_dump"] = timed(dump, source_pwd)
                    trial[name+"_load"] = timed(load, target_pwd)
                    if reference != [fingerprint(target, db, j) for j in range(tables)]:
                        raise RuntimeError("data or index mismatch")
                    target(f"DROP DATABASE {db}")
            runs.append(trial)
            print(json.dumps(trial), flush=True)
        med = {k: median(r[k] for r in runs) for k in runs[0]}
        ratios = {op: med["baseline_"+op] / med["wr_"+op] for op in ("dump", "load")}
        print(json.dumps({"tables": tables, "rows": opts.rows, "median_seconds": med,
                              "speedup": ratios, "passed": min(ratios.values()) > 2.0}), flush=True)
    finally:
        source(f"DROP DATABASE {db}")
        target(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--mysql", type=int, required=True)
    p.add_argument("--wb", type=int, required=True)
    p.add_argument("--rows", type=int, default=1_000_000)
    p.add_argument("--threads", type=int, default=8)
    p.add_argument("--repeats", type=int, default=3)
    args = p.parse_args()
    if args.mysql == args.wb or min(args.repeats, args.rows) < 1 or args.rows % 10 or args.threads < 2:
        p.error("use distinct ports, positive rounds, rows divisible by 10 and threads >= 2")
    for count in (1, 10):
        bench(args, count)
