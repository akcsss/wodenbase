"""Report replay and transactional live repair on two disposable servers."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile

from benchmark import WR, sql


def check(mysql, wb):
    db = "wr_repair_" + secrets.token_hex(5)
    source = os.getenv("WR_MYSQL_PASSWORD", "")
    target = os.getenv("WR_WB_PASSWORD", "")
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=source,
               WB_REPLICATION_TARGET_PASSWORD=target)
    args = ["-P", str(mysql), "--target-port", str(wb), "-D", db]

    def src(stmt):
        return sql(mysql, source, stmt)

    def dst(stmt):
        return sql(wb, target, stmt)

    def run(*cmd, status=0):
        p = sp.run([WR, *cmd, *args], env=env, capture_output=True, text=True, timeout=120)
        assert p.returncode == status, (cmd, p.returncode, p.stderr[-1500:])
        return p

    def summary(*args):
        return json.loads(run("repair", *args).stdout)

    assert not src(f"SHOW DATABASES LIKE '{db}'") and not dst(f"SHOW DATABASES LIKE '{db}'")
    zero = dict(insert=0, update=0, delete=0)
    try:
        src(f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE Mixed (id BIGINT UNSIGNED PRIMARY KEY, v TEXT, b VARBINARY(40),
                j JSON, gen INT AS (LENGTH(b)) STORED,
                ts TIMESTAMP DEFAULT '2021-01-02 03:04:05' ON UPDATE CURRENT_TIMESTAMP);
            INSERT INTO Mixed(id,v,b,j) VALUES(18446744073709551615,'a,字',X'00FF','{{"b":5,"a":1}}'),
                (1,NULL,X'00FF','[1,2]'),(2,'',NULL,NULL);
            CREATE TABLE pair (a INT,b VARCHAR(40),v DECIMAL(8,2),PRIMARY KEY(b,a));
            INSERT INTO pair VALUES (1,'a''b',12.34);
            CREATE TABLE uniq (tag VARCHAR(30) NOT NULL UNIQUE, v INT);
            INSERT INTO uniq VALUES ('key',1);
            CREATE TABLE bag(v TEXT, n INT UNIQUE);
            INSERT INTO bag VALUES ('same',NULL),('same',NULL),(NULL,NULL);
            CREATE TABLE parent(id INT PRIMARY KEY);
            CREATE TABLE child(id INT PRIMARY KEY,p INT,FOREIGN KEY(p) REFERENCES parent(id));
            INSERT INTO parent VALUES (1);
            INSERT INTO child VALUES (1,1);
            CREATE TABLE z(id INT PRIMARY KEY,v INT UNIQUE);
            INSERT INTO z VALUES (1,1),(2,2);""")
        run("copy", "--threads", "3")
        assert summary()["applied"] == zero
        dst(f"""USE {db}; UPDATE mixed SET v='',b=X'00FE10',j='[1,3]' WHERE id=1;
            DELETE FROM mixed WHERE id=18446744073709551615;
            UPDATE pair SET v=NULL; UPDATE uniq SET v=9;
            DELETE FROM bag WHERE v='same';
            INSERT INTO bag VALUES (NULL,NULL),(NULL,NULL);
            DELETE FROM child; DELETE FROM parent;
            INSERT INTO parent VALUES (3); INSERT INTO child VALUES (3,3);""")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "changes.json"
            limited = Path(tmp) / "partial.json"
            run("diff", "--max-diffs", "1", "--output", limited, status=2)
            assert "complete" in run("repair", "--input", limited, status=1).stderr
            run("diff", "--output", path, status=2)
            report = json.loads(path.read_text())
            assert len(report["differences"]) == 10, report
            forged = json.loads(path.read_text())
            extra = next(e for e in forged["differences"] if e["kind"] == "EXTRA" and e["table"] == "child")
            extra["target"]["p"] = "4"
            bad = Path(tmp) / "invalid.json"
            bad.write_text(json.dumps(forged))
            assert "stale" in run("repair", "--input", bad, status=1).stderr
            planned = dict(insert=5, update=3, delete=4)
            preview = summary("--input", path, "--dry-run", "--parallel")
            assert preview["workers"] == 1, preview
            assert preview["planned"] == planned and preview["applied"] == zero, preview
            assert json.loads(run("diff", status=2).stdout) == report
            assert "scope" in run("repair", "-t", "uniq", "--input", path, status=1).stderr
            src(f"UPDATE {db}.uniq SET v=2")
            assert "stale" in run("repair", "--input", path, status=1).stderr
            src(f"UPDATE {db}.uniq SET v=1")
            dst(f"UPDATE {db}.uniq SET v=8")
            assert "stale" in run("repair", "--input", path, status=1).stderr
            dst(f"UPDATE {db}.uniq SET v=9")
            assert json.loads(run("diff", status=2).stdout) == report
            dst(f"UPDATE {db}.z SET v=3 WHERE id=1")
            result = Path(tmp) / "result.json"
            run("repair", "--input", path, "--output", result)
            assert json.loads(result.read_text())["applied"] == planned
            replay = summary("--input", path)
            assert replay["applied"] == zero and replay["already_equal"] == 10, replay
            remaining = json.loads(run("diff", status=2).stdout)["differences"]
            assert len(remaining) == 1 and remaining[0]["table"] == "z"
            assert summary("-t", "z")["applied"] == dict(zero, update=1)
            run("diff")
        print("repair typed rows, duplicate counts, scope, replay, stale reports and FK ordering OK")
        src(f"""USE {db};
            CREATE TABLE extra_types (id VARBINARY(10) PRIMARY KEY, tag ENUM('blue','green'),
                bits SET('one','two'), nick VARCHAR(50) CHARACTER SET latin1);
            INSERT INTO extra_types VALUES (X'00FF','green','one,two','café'),(X'12','blue',NULL,NULL)""")
        dst(f"""USE {db};
            CREATE TABLE extra_types (id VARBINARY(10) PRIMARY KEY, tag ENUM('blue','green'),
                bits SET('one','two'), nick VARCHAR(50) CHARACTER SET latin1);
            INSERT INTO extra_types VALUES (X'00FF','blue','two',NULL)""")
        assert summary("--client-verify")["applied"] == dict(zero, insert=1, update=1)
        run("diff")
        dst(f"""USE {db};
            CREATE TRIGGER block_update BEFORE UPDATE ON uniq FOR EACH ROW SET NEW.v=99;
            UPDATE uniq SET v=10""")
        assert "trigger" in run("repair", status=1).stderr
        dst(f"DROP TRIGGER {db}.block_update")
        assert summary()["applied"] == dict(zero, update=1)
        dst(f"""USE {db}; CREATE TABLE other_child(id INT PRIMARY KEY,
            FOREIGN KEY(id) REFERENCES parent(id) ON DELETE CASCADE);
            INSERT INTO parent VALUES (4); INSERT INTO other_child VALUES (4)""")
        assert "referential actions" in run("repair", "-t", "parent", status=1).stderr
        assert dst(f"SELECT id FROM {db}.other_child") == "4"
        dst(f"USE {db}; DROP TABLE other_child; DELETE FROM parent WHERE id=4")
        print("repair binary keys, non-UTF-8, domains, triggers and cascades OK")
        # A unique-value swap cannot be completed with immediate constraints.
        # Ensure a preceding delete on another table rolls back too.
        dst(f"""USE {db}; INSERT INTO parent VALUES (7);
            UPDATE z SET v=3 WHERE id=1; UPDATE z SET v=1 WHERE id=2;
            UPDATE z SET v=2 WHERE id=1""")
        before = json.loads(run("diff", status=2).stdout)
        error = run("repair", status=1).stderr
        assert "rolled back" in error and "duplicate" in error.lower(), error
        assert json.loads(run("diff", status=2).stdout) == before
        dst(f"DROP TABLE {db}.z")
        assert "schema" in run("repair", status=1).stderr
        print("repair rollback after write failure and schema rejection OK")
    finally:
        dst(f"DROP DATABASE IF EXISTS {db}")
        src(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    if args.mysql == args.wb:
        parser.error("use distinct disposable servers")
    check(args.mysql, args.wb)
