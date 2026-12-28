"""Exercise table-only query selection, pair timing, and validation on disposable servers."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile
from contextlib import contextmanager

from benchmark import WR, sql


class Fixture:
    def __init__(self, directory):
        parser = argparse.ArgumentParser()
        parser.add_argument("--mysql", type=int, required=True)
        parser.add_argument("--wb", type=int, required=True)
        self.args = parser.parse_args()
        self.db = "wr_query_" + secrets.token_hex(6)
        self.root = Path(directory)
        self.file = self.root / "queries.sql"
        self.env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=os.getenv("WR_MYSQL_PASSWORD", ""),
                        WB_REPLICATION_TARGET_PASSWORD=os.getenv("WR_WB_PASSWORD", ""))
        self.command = [WR, "compare-sql", "-P", str(self.args.mysql), "--target-port",
                        str(self.args.wb), "-D", self.db, "--max-qps", "500",
                        "--regression-ms", "60000"]

    def query(self, side, statement):
        return sql(getattr(self.args, side), self.env["WB_REPLICATION_SOURCE_PASSWORD" if side == "mysql"
                                                     else "WB_REPLICATION_TARGET_PASSWORD"], statement)

    def run(self, *args, status=0, output=None):
        cmd = self.command + list(args)
        if output:
            cmd += ["--output", output]
        result = sp.run(cmd, env=self.env, text=True, capture_output=True, timeout=60)
        assert result.returncode == status, (result.returncode, result.stderr[-1200:], result.stdout[:1300])
        assert "PRIVATE_VALUE" not in result.stdout + result.stderr
        if output:
            assert not result.stdout
            if os.name == "posix":
                assert output.stat().st_mode & 0o077 == 0
        report = json.loads(output.read_text() if output else result.stdout)
        assert report["kind"] == "wodenbase_replication.compare_sql"
        assert report["version"] == 1 and report["exit_code"] == status
        return report


@contextmanager
def fixture():
    with tempfile.TemporaryDirectory() as directory:
        f = Fixture(directory)
        created = []
        try:
            for side in ("mysql", "wb"):
                f.query(side, f"CREATE DATABASE {f.db}")
                created.append(side)
                f.query(side, f"""USE {f.db};
                    CREATE TABLE t(id INT PRIMARY KEY, v VARCHAR(40), b VARBINARY(5));
                    INSERT INTO t VALUES (1,'PRIVATE_VALUE',X'00FF'),(2,NULL,NULL),(3,'',X''),
                        (4,'中文',X'0102'),(5,'中文',X'0102');
                    CREATE VIEW v AS SELECT * FROM t""")
            yield f
        finally:
            for side in created:
                f.query(side, f"DROP DATABASE {f.db}")


def main():
    with fixture() as f:
        args = ["--from", "file", "--sql-file", f.file]
        f.file.write_text("""\ufeff-- ignored control statements
            CREATE TABLE extra(id int); UPDATE t SET v='oops'; DROP TABLE t;
            INSERT INTO t VALUES (8,NULL,NULL); DELETE FROM t; SET @a=1;
            SHOW TABLES; DESC t; EXPLAIN SELECT * FROM t; HELP SELECT;
            SELECT 1; SELECT 1 FROM dual; SELECT 'FROM t'; SELECT * FROM (SELECT 2) x;
            WITH x AS (SELECT 1) SELECT * FROM x; SELECT @a FROM t;
            SELECT * FROM t FOR UPDATE; SELECT SLEEP(1) FROM t;
            SELECT * FROM other.t; SELECT * FROM t WHERE id=?;
            /* ; */ SELECT id FROM t WHERE v='PRIVATE_VALUE' ORDER BY id;
            SELECT id FROM t WHERE id<0; SELECT id FROM t ORDER BY id LIMIT 2;
            SELECT id FROM t WHERE v<>'a;?';
            SELECT id FROM t WHERE v<>'a;?'
        """, encoding="utf-8")
        preview = f.run(*args)
        assert preview["mode"] == "preview" and preview["summary"]["selected"] == 5, preview
        assert preview["collection"]["records"] == 25, preview
        assert preview["collection"]["skipped"]["NOT_QUERY"] >= 10
        path = f.root / "report.json"
        report = f.run(*args, "--execute", output=path)
        assert report["summary"]["comparable"] == 5
        for s in report["samples"]:
            assert s["validation"] == "match" and s["pairs"] == 20
            assert s["source"]["p99_ms"] is None
            assert s["source"]["p95_ms"] >= s["source"]["p50_ms"]
            assert sum(p["source_first"] for p in s["raw_pairs"]) == 10
        assert report["samples"][1]["source"]["first_row_p50_ms"] is None
        for side in ("mysql", "wb"):
            assert f.query(side, f"SELECT COUNT(*) FROM {f.db}.t") == "5"
            assert not f.query(side, f"SHOW TABLES FROM {f.db} LIKE 'extra'")
        f.file.write_text("""SELECT v,b FROM t;
            SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE v IS NOT NULL);
            WITH rows_cte AS (SELECT id FROM t) SELECT id FROM rows_cte;
            SELECT id FROM t WHERE id<2 UNION ALL SELECT id FROM t WHERE id>3;""")
        verified = f.run(*args, "--execute")
        assert verified["summary"]["executed"] == verified["summary"]["comparable"] == 4
        assert verified["environment"]["attempts"] == [96, 96]
        # Preserve input multiplicity even for an unordered projection.
        f.query("wb", f"UPDATE {f.db}.t SET v='',b=X'' WHERE id=5")
        f.file.write_text("SELECT v,b FROM t")
        delta = f.run(*args, "--execute", status=2)
        assert delta["samples"][0]["verdict"] == "result_mismatch"
        f.query("wb", f"UPDATE {f.db}.t SET v='中文',b=X'0102' WHERE id=5")
        f.file.write_text("SELECT id FROM t;")
        f.run(*args, "--execute", "--runs", "2", status=1)
        f.query("wb", f"UPDATE {f.db}.t SET id=7 WHERE id=5")
        diff = f.run(*args, "--execute", status=2)["samples"][0]
        assert diff["verdict"] == "result_mismatch" and "paired_ratio" not in diff
        f.file.write_text("SELECT id FROM t ORDER BY v LIMIT 2")
        assert f.run(*args, "--execute", status=1)["samples"][0]["errors"]["source"] == "unstable_limit"
        f.file.write_text("SELECT missing_col FROM t")
        error = f.run(*args, "--execute", status=1)["samples"][0]
        assert error["verdict"] == "execution_error" and error["errors"]["source"]["code"] == 1054
        f.file.write_text("SELECT * FROM v;")
        assert f.run(*args, "--execute", status=1)["samples"][0]["verdict"] == "catalog_error"
        f.query("mysql", f"CREATE TABLE {f.db}.source_only(id INT PRIMARY KEY)")
        f.file.write_text("SELECT id FROM source_only; SELECT id FROM t WHERE id=1")
        partial = f.run(*args, "--execute", status=2)
        assert partial["samples"][0]["errors"] == {"target": "missing_or_ambiguous_table"}
        assert partial["samples"][1]["validation"] == "match"
        assert partial["summary"]["comparable"] == 1
        assert partial["environment"]["attempts"] == [24, 24]
        f.file.write_text("SELECT id FROM t; SELECT 'broken")
        assert not f.run(*args, "--execute", status=1)["complete"]
        f.file.write_text("SHOW TABLES; SELECT 1; DELETE FROM t;")
        assert not f.run(*args, "--execute", status=1)["samples"]
        print("compare-sql selection and measurement passed")


if __name__ == "__main__":
    main()
