"""Exercise fileless copy against isolated MySQL and Wodenbase instances."""
import argparse
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from benchmark import WR, sql


def check(mysql, wb):
    src = os.getenv("WR_MYSQL_PASSWORD", "")
    dst = os.getenv("WR_WB_PASSWORD", "")
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src,
               WB_REPLICATION_TARGET_PASSWORD=dst, WB_REPLICATION_PASSWORD="unused")
    a = "wr_copy_" + secrets.token_hex(5)
    b = a + "_child"

    def run(*args, error=None):
        with tempfile.TemporaryDirectory() as tmp:
            result = subprocess.run([WR, "copy", *args], cwd=tmp, capture_output=True,
                                    text=True, timeout=90, env=dict(env, TMPDIR=tmp))
            assert not list(Path(tmp).iterdir()), "copy left transfer files"
        if error:
            assert result.returncode and error in result.stderr, result.stderr
        elif result.returncode:
            raise RuntimeError(result.stderr)
        return result.stderr

    cli = ["-P", str(mysql), "--target-port", str(wb), "-D", a, "-D", b, "--threads", "3"]
    for port, password in [(mysql, src), (wb, dst)]:
        if sql(port, password, f"SELECT SCHEMA_NAME FROM information_schema.schemata "
                               f"WHERE SCHEMA_NAME IN ('{a}','{b}')"):
            raise RuntimeError("existing test fixture")
    try:
        sql(mysql, src, f"""CREATE DATABASE {a}; USE {a};
            CREATE TABLE MixedCase (id INT PRIMARY KEY, s MEDIUMTEXT, n DECIMAL(12,3),
                gen INT AS (id + 1) STORED, KEY idx_n(n));
            INSERT INTO MixedCase(id,s,n) VALUES (0,NULL,NULL),(1,'',1),(2,'NULL',-1),
                (3,'a,"字\\n\\r\\0\\\\x',9.125),(4,'\\\\N',0),(5,REPEAT('x',300000),1);
            CREATE TABLE raw_text (v TEXT);
            INSERT INTO raw_text VALUES ('a'),('a'),(NULL),(''),('NULL'),('a,b');
            CREATE TABLE empty_t (id INT COMMENT 'first\\nsecond') AVG_ROW_LENGTH=1475 ROW_FORMAT=DYNAMIC;
            CREATE TABLE typed (id INT PRIMARY KEY, j JSON, b VARBINARY(20), e ENUM('a','b'));
            INSERT INTO typed VALUES (1,'{{"v":true}}',X'FF00','a'),(2,NULL,NULL,'b');
            CREATE VIEW v AS SELECT id FROM MixedCase;
            CREATE VIEW catalog_v AS SELECT TABLE_NAME AS item
                FROM information_schema.TABLES
                WHERE TABLE_SCHEMA = '{a}' AND TABLE_NAME = 'empty_t';
            CREATE DATABASE {b}; USE {b};
            CREATE TABLE child(pid INT, FOREIGN KEY(pid) REFERENCES {a}.MixedCase(id));
            INSERT INTO child VALUES (1),(2);""")
        query = f"SELECT id,HEX(s),n,gen FROM {a}.MixedCase ORDER BY id"
        expected = sql(mysql, src, query, digest=True)
        sql(wb, dst, f"CREATE DATABASE {b}; CREATE TABLE {b}.child(s INT)")
        run(*cli, error="conflicts")
        assert not sql(wb, dst, f"SHOW DATABASES LIKE '{a}'")
        sql(wb, dst, f"DROP DATABASE {b}")
        if sql(mysql, src, "SELECT @@lower_case_table_names") == "0":
            sql(mysql, src, f"CREATE TABLE {a}.mixedcase(i INT)")
            run(*cli, error="names collide on target")
            assert not sql(wb, dst, f"SHOW DATABASES LIKE '{a}'")
            sql(mysql, src, f"DROP TABLE {a}.mixedcase")
        for use_config in [False, True]:
            if use_config:
                with tempfile.TemporaryDirectory() as tmp:
                    config = Path(tmp) / "copy.toml"
                    config.write_text(f"""threads=1
[source]
database=["{a}", "{b}"]
port={mysql}
[target]
port={wb}
no-local-infile=true
""")
                    log = run("--config", str(config))
            else:
                log = run(*cli)
            assert "Copy: 16 rows" in log, log
            assert "DDL warning 1287: table option AVG_ROW_LENGTH=1475 is retained as metadata only" in log, log
            assert sql(wb, dst, query, digest=True) == expected
            assert sql(wb, dst, f"SELECT COUNT(*) FROM {a}.v") == "6"
            assert sql(wb, dst, f"SELECT item FROM {a}.catalog_v") == "empty_t"
            assert sql(wb, dst, f"SELECT COUNT(*) FROM {a}.empty_t") == "0"
            assert sql(wb, dst, f"SELECT COUNT(*) FROM {b}.child") == "2"
            run(*cli, error="conflicts")
            assert sql(wb, dst, query, digest=True) == expected
            sql(wb, dst, f"DROP DATABASE {b}; DROP DATABASE {a}")
            print("copy", "INSERT" if use_config else "LOCAL", "OK")
        # Force a skewed distribution with gaps in a signed integer key.
        sql(mysql, src, f"""CREATE TABLE {a}.ranges_t(id BIGINT PRIMARY KEY, v VARCHAR(32));
            SET SESSION cte_max_recursion_depth=300001;
            INSERT INTO {a}.ranges_t WITH RECURSIVE n AS
              (SELECT 1 i UNION ALL SELECT i+1 FROM n WHERE i<300000)
              SELECT i*5-800000,CONCAT('v,',i) FROM n;
            ANALYZE TABLE {a}.ranges_t""")
        log = run("-P", str(mysql), "--target-port", str(wb), "-D", a, "--threads", "4")
        assert "ranges, up to 2 readers" in log and "Copy: 300014 rows" in log, log
        query = f"SELECT id,v FROM {a}.ranges_t ORDER BY id"
        assert sql(mysql, src, query, digest=True) == sql(wb, dst, query, digest=True)
        print("parallel ranges OK")

        # A calendar column requires a temporary SQL mode. On an interrupted
        # LOCAL upload the worker must close without sending a reset query.
        sql(wb, dst, f"DROP DATABASE {a}")
        # Keep the SELECT larger than the socket buffers so the kill can
        # reach a live reader even on fast loopback connections.
        sql(mysql, src, f"ALTER TABLE {a}.ranges_t ADD d DATE DEFAULT '2020-01-01', "
                        f"ADD pad VARCHAR(256) DEFAULT '{'x' * 256}'")
        stmt = f"SELECT `id`,`v`,`d`,`pad` FROM `{a}`.`ranges_t`"
        with subprocess.Popen([WR, "copy", "-P", str(mysql), "--target-port", str(wb),
                               "-D", a, "--threads", "1"], env=env,
                              stderr=subprocess.PIPE, text=True) as proc:
            try:
                deadline = time.monotonic() + 10
                while proc.poll() is None and time.monotonic() < deadline:
                    active = sql(mysql, src, "SHOW FULL PROCESSLIST").splitlines()
                    reader = next((line.split()[0] for line in active if line.endswith(stmt)), None)
                    if reader:
                        sql(mysql, src, f"KILL QUERY {int(reader)}")
                        break
                    time.sleep(0.01)
                log = proc.communicate(timeout=10)[1]
                assert proc.returncode and "interrupted" in log.lower(), log
                early, summary = log.split("Error: ", 1)
                assert "worker " in early and "interrupted" in early.lower(), log
                assert "interrupted" in summary.lower(), log
            finally:
                if proc.poll() is None:
                    proc.kill()
        assert sql(wb, dst, f"SELECT COUNT(*) FROM {a}.ranges_t") == "0"
        print("interrupted source rolled back OK")
    finally:
        for port, password in [(wb, dst), (mysql, src)]:
            sql(port, password, f"DROP DATABASE IF EXISTS {b}; DROP DATABASE IF EXISTS {a}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    if args.mysql == args.wb:
        parser.error("use distinct disposable servers")
    check(args.mysql, args.wb)
