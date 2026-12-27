"""One measured stage of the large CSV benchmark on disposable local servers.

Use a frozen source with N equal-sized tables, a fresh output folder for
each pair of dumps and an empty target for each load. Never drops schemas.
Each result is emitted as JSON. Time includes startup and built-in checks.
"""
import argparse
import hashlib
import json
import os
import re
import subprocess as sp
import sys
import tempfile
import time
from pathlib import Path

from benchmark import WR, prepare, sql


def measure(command, password, log):
    with log.open("xb") as stream:
        start = time.monotonic()
        child = sp.Popen(command, stdout=stream, stderr=sp.STDOUT,
                         env=dict(os.environ, WB_REPLICATION_PASSWORD=password))
        _, status, usage = os.wait4(child.pid, 0)
        seconds = time.monotonic() - start
        child.returncode = os.waitstatus_to_exitcode(status)
    report = log.read_text(errors="replace")
    if child.returncode or "CRITICAL" in report or "ERROR" in report:
        raise RuntimeError(report[-2500:])
    stats = {"seconds": seconds, "cpu_seconds": usage.ru_utime + usage.ru_stime,
             "max_rss_bytes": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)}
    stages = re.search(r"data committed in ([0-9.]+)s; indexes ready in ([0-9.]+)s", report)
    if stages:
        stats.update(committed_seconds=float(stages[1]), indexed_seconds=float(stages[2]))
    phases = re.search(
        r"phase seconds: files=([0-9.]+) setup_and_write=([0-9.]+) indexes=([0-9.]+) readback=([0-9.]+)",
        report)
    if phases:
        stats["phases"] = dict(zip(
            ("files", "setup_and_write", "indexes", "readback"), map(float, phases.groups())))
    early = re.search(r"verified (\d+) tables during load", report)
    if early:
        stats["tables_verified_during_load"] = int(early[1])
    return stats


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("stage", choices=["prepare", "dump", "load", "verify", "mydumper", "myloader"])
    p.add_argument("--db", default="wr_100m")
    p.add_argument("--tables", type=int, default=10)
    p.add_argument("--rows-per-table", type=int, default=10_000_000)
    p.add_argument("--threads", type=int, default=8)
    p.add_argument("--chunk-rows", type=int, default=250_000)
    p.add_argument("--mysql", type=int, required=True)
    p.add_argument("--target", "--wb", dest="target", type=int, required=True,
                   help="port of the disposable Wodenbase or MySQL destination")
    p.add_argument("--dir", type=Path, required=True)
    args = p.parse_args()
    if not re.fullmatch("wr_[a-z0-9_]+", args.db) or args.mysql == args.target:
        p.error("use a wr_ test schema and two separate ports")
    if min(args.tables, args.rows_per_table, args.chunk_rows) < 1 or args.threads < 2:
        p.error("invalid size or thread count")
    args.dir.mkdir(exist_ok=True, parents=True)
    name = args.stage
    source = name in ("prepare", "dump", "mydumper")
    port = args.mysql if source else args.target
    password = (os.getenv("WR_MYSQL_PASSWORD", "") if source else
                os.getenv("WR_TARGET_PASSWORD", os.getenv("WR_WB_PASSWORD", "")))
    version = sql(port, password, "SELECT VERSION()")
    if name == "prepare":
        # CREATE without IF NOT EXISTS prevents using somebody else's fixture.
        def execute(statement):
            return sql(port, password, statement)
        execute(f"CREATE DATABASE {args.db}")
        prepare(execute, args.db, args.tables, args.rows_per_table)
        print(json.dumps({"stage": name, "version": version, "rows": args.tables*args.rows_per_table}))
        return
    if name in ("load", "myloader") and sql(port, password,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{args.db}'"):
        p.error("refusing to load into an existing database")
    binary = Path(os.environ.get("WR", WR))
    binary_hash = hashlib.sha256(binary.read_bytes()).hexdigest()
    ours = name in ("dump", "load", "verify")
    folder = args.dir / ("wr" if ours else "md")
    if source and folder.exists():
        p.error("use a new dump directory")
    if name in ("load", "verify"):
        manifest = json.loads((folder / "manifest.json").read_text())
        if manifest["database"] != args.db:
            p.error("wrong database in manifest")
    log = args.dir / (name + ".log")
    shared = ["-h", "127.0.0.1", "-P", str(port), "-u", "root", "--threads", str(args.threads)]
    with tempfile.TemporaryDirectory() as tmp:
        if ours:
            command = [binary, name, "--dir", folder, *shared]
            if source:
                command += ["-D", args.db, "--chunk-rows", str(args.chunk_rows), "--format", "csv"]
        else:
            config = Path(tmp) / "client.cnf"
            if any(c in password for c in "\n\r\\\""):
                p.error("use a simple disposable account password")
            config.touch(mode=0o600)
            config.write_text(f'[{name}]\npassword="{password}"\n')
            command = [name, *shared, "--defaults-file", config, "--ssl-mode=REQUIRED",
                       "--max-threads-per-table", str(args.threads)]
            if source:
                command += ["-B", args.db, "-o", folder, "--format=CSV", "--rows",
                            str(args.chunk_rows), "--sync-thread-lock-mode=NO_LOCK"]
            else:
                command += ["-d", folder, "--local-infile", "--checksum=fail"]
        stats = measure(command, password, log)
    if ours:
        manifest = json.loads((folder / "manifest.json").read_text())
        counts = [t["rows"] for t in manifest["tables"]]
    else:
        meta = (folder / "metadata").read_text()
        counts = [int(n) for n in re.findall(r"^rows\s*=\s*(\d+)", meta, re.MULTILINE)]
    if counts != [args.rows_per_table] * args.tables:
        raise RuntimeError(f"wrong table sizes: {counts}")
    stats.update(stage=name, version=version, rows=sum(counts), tables=len(counts),
                 threads=args.threads, chunk_rows=args.chunk_rows,
                 rows_per_second=sum(counts)/stats["seconds"],
                 dump_bytes=sum(f.stat().st_size for f in folder.rglob("*") if f.is_file()))
    if ours:
        stats["binary_sha256"] = binary_hash
    if name == "myloader":
        print("Run verify against this server before counting the result.", file=sys.stderr)
    print(json.dumps(stats), flush=True)


if __name__ == "__main__":
    main()
