"""Run on disposable MySQL and Wodenbase instances supporting WB_DIGEST_V1."""
import argparse
import os
import re
import secrets
import subprocess
import tempfile

from benchmark import WR, sql


def check(mysql, wb):
    src = os.getenv("WR_MYSQL_PASSWORD", "")
    dst = os.getenv("WR_WB_PASSWORD", "")
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src, WB_REPLICATION_TARGET_PASSWORD=dst)
    db = "wr_digest_" + secrets.token_hex(6)

    def target(query):
        return sql(wb, dst, query)

    def run(*flags, threads=4):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run(
                [WR, "copy", "-P", str(mysql), "--target-port", str(wb), "-D", db,
                 "--threads", str(threads), *flags],
                cwd=tmp, capture_output=True, text=True, timeout=120, env=env,
            )
            if result.returncode:
                raise RuntimeError(result.stderr)
            return result.stderr

    def digest(table, degree):
        result = target(f"SET SESSION wb_parallel_degree={degree}; "
                        f"CHECKSUM TABLE {db}.{table} WB_DIGEST_V1")
        name, count, text, workers = result.split("\t")
        assert name == db + "." + table and re.fullmatch("[0-9a-f]{32}", text), result
        return int(count), text, int(workers)

    for port, pwd in [(mysql, src), (wb, dst)]:
        if sql(port, pwd, f"SHOW DATABASES LIKE '{db}'"):
            raise RuntimeError("existing test database")
    try:
        sql(mysql, src, f"""CREATE DATABASE {db}; USE {db};
            SET time_zone='+00:00';
            CREATE TABLE large_t (id BIGINT PRIMARY KEY, v VARCHAR(200), n DECIMAL(14,4),
                                  dt DATETIME(3), ts TIMESTAMP(6) NULL);
            SET SESSION cte_max_recursion_depth=300001;
            INSERT INTO large_t WITH RECURSIVE s AS
              (SELECT 1 i UNION ALL SELECT i+1 FROM s WHERE i<300000)
              SELECT i, IF(i%7=0,NULL,RPAD('中文',120,'x')), -7.3200,
                     '2026-01-01 01:02:03.120','2025-03-01 10:20:30.001200' FROM s;
            CREATE TABLE empty_t (x INT);
            CREATE TABLE misc(id BIGINT UNSIGNED, x TEXT, y INT INVISIBLE);
            INSERT INTO misc(id,x,y) VALUES(18446744073709551615,'a,字\\n',1),
               (1,NULL,2),(1,'',2),(1,'',2),(0,REPEAT('x',65535),3);
            CREATE TABLE special(j JSON,b VARBINARY(5),f FLOAT,g INT AS (LENGTH(b)) STORED);
            INSERT INTO special(j,b,f) VALUES ('[true,null]',X'FF00',1.25);
            ANALYZE TABLE large_t;""")
        log = run()
        assert "WB_DIGEST_V1=3 tables" in log and "client readback=1 tables" in log, log
        assert "Copy: 300006 rows" in log, log
        assert digest("empty_t", 4) == (0, "0" * 32, 1)
        seq = digest("large_t", 1)
        parallel = digest("large_t", 4)
        assert seq[0] == 300000 and seq[2] == 1, seq
        assert seq[:2] == parallel[:2] and 1 < parallel[2] <= 4, parallel
        target(f"UPDATE {db}.large_t SET v='changed' WHERE id=1")
        changed = digest("large_t", 4)
        assert seq[0] == changed[0] and seq[1] != changed[1]
        target(f"DROP DATABASE {db}")
        log = run("--client-verify")
        assert "WB_DIGEST_V1=0 tables" in log and "client readback=4 tables" in log, log
        assert digest("large_t", 4)[:2] == seq[:2]
        print("serial and parallel digests, full readback, fallback and same-count change OK")

        # Compete with a larger table and a tail of small tables. Both
        # native scans must run in parallel without expanding the budget.
        target(f"DROP DATABASE {db}")
        sql(mysql, src, f"""USE {db};
            CREATE TABLE larger_t(id INT PRIMARY KEY);
            INSERT INTO larger_t SELECT id FROM large_t UNION ALL
              SELECT id+300000 FROM large_t UNION ALL SELECT id+600000 FROM large_t;
            ANALYZE TABLE larger_t;""")
        log = run(threads=8)
        assert "Copy: 1200006 rows" in log, log
        assert "WB_DIGEST_V1=4 tables" in log and "client readback=1 tables" in log, log
        workers = {name: int(n) for name, n in re.findall(
            rf"digest {db}\.(\w+): \d+ rows, (\d+) workers", log)}
        assert workers["larger_t"] > workers["large_t"] >= 2, log
        assert workers["larger_t"] + workers["large_t"] <= 7, log
        assert digest("large_t", 1)[:2] == seq[:2]
        print("mixed-table digest budget OK", workers)
    finally:
        for port, pwd in [(wb, dst), (mysql, src)]:
            sql(port, pwd, f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    if args.mysql == args.wb:
        parser.error("use distinct ports")
    check(args.mysql, args.wb)
