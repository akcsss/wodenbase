"""Live comparison and automatic failure diagnosis on two disposable servers."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import tempfile

from benchmark import WR, sql


def check(mysql, wb):
    db = "wr_diff_" + secrets.token_hex(5)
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
        assert p.returncode == status, (p.returncode, p.stderr[-1800:])
        return p

    assert not src(f"SHOW DATABASES LIKE '{db}'") and not dst(f"SHOW DATABASES LIKE '{db}'")
    try:
        src(f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE Mixed (id BIGINT UNSIGNED PRIMARY KEY, v TEXT, b VARBINARY(40),
                j JSON, gen INT AS (LENGTH(b)) STORED);
            INSERT INTO Mixed(id,v,b,j) VALUES(18446744073709551615,'a,字',X'00FF','{{"b":5,"a":1}}'),
                (1,NULL,X'00FF','[1,2]'),(2,'',NULL,NULL);
            CREATE TABLE pair (a INT,b VARCHAR(40),v VARCHAR(50),PRIMARY KEY(b,a));
            INSERT INTO pair VALUES (1,'2','a'),(12,'1','b');
            CREATE TABLE uniq (tag VARCHAR(30) NOT NULL UNIQUE, v INT);
            INSERT INTO uniq VALUES ('key',1);
            CREATE TABLE bag(v TEXT, n INT UNIQUE);
            INSERT INTO bag VALUES ('same',NULL),('same',NULL),(NULL,NULL);
            CREATE TABLE z(id INT PRIMARY KEY);
            CREATE TABLE bulk (id INT PRIMARY KEY, v VARCHAR(25));
            SET SESSION cte_max_recursion_depth=80001;
            INSERT INTO bulk WITH RECURSIVE s AS
              (SELECT 1 i UNION ALL SELECT i+1 FROM s WHERE i<80000)
              SELECT 2*i-60000,CONCAT('t',i) FROM s;
            ANALYZE TABLE bulk;""")
        run("copy", "--threads", "3")
        clean = json.loads(run("diff").stdout)
        assert clean["summary"]["source_rows"] == 80009 and not clean["differences"], clean
        dst(f"""USE {db}; UPDATE mixed SET v='',b=X'00FE10',j='[1,3]' WHERE id=1;
            UPDATE pair SET v='other' WHERE b='1' AND a=12;
            UPDATE uniq SET v=9 WHERE tag='key';
            DELETE FROM bag WHERE v='same'; INSERT INTO bag VALUES ('new',NULL),('new',NULL);
            INSERT INTO z VALUES(0);
            DELETE FROM bulk WHERE id=2;
            INSERT INTO bulk VALUES (-100000,'left'),(300000,'right');
            UPDATE bulk SET v='changed' WHERE id=100;""")
        result = json.loads(run("diff", "--threads", "4", status=2).stdout)
        summary = result["summary"]
        assert (summary["missing"], summary["extra"], summary["modified"], summary["fields"]) == (3,5,4,7), result
        events = result["differences"]
        modified = {e["table"].lower(): e for e in events if e["kind"] == "MODIFIED"}
        assert modified["pair"]["key"] == {"a": "12", "b": "1"}
        assert modified["uniq"]["key"] == {"tag": "key"}
        fields = {c["column"]: c for c in modified["mixed"]["changes"]}
        assert fields["v"]["source"] is None and fields["v"]["target"] == ""
        assert fields["b"]["source"] == {"hex": "00FF"}
        assert fields["gen"]["target"] == "3"
        assert fields["j"]["target"] == dst(f"SELECT j FROM {db}.mixed WHERE id=1")
        assert json.loads(fields["j"]["target"]) == [1, 3]
        typed = json.loads(run("diff", "--json-mode", "typed", "-t", "mixed", status=2).stdout)
        changes = typed["differences"][0]["changes"]
        assert next(c["target"] for c in changes if c["column"] == "j") == "[1,3]"
        assert {e["key"]["id"] for e in events if e["table"] == "bulk"} == {"-100000","300000","2","100"}
        assert all(e["count"] == 2 and e["key"] is None for e in events if e["table"] == "bag")
        limited = json.loads(run("diff", "-t", "bulk", "--max-diffs", "1", status=2).stdout)
        assert len(limited["differences"]) == 1 and limited["summary"]["truncated"]
        assert limited["summary"]["extra"] == 2
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)/"changes.json"
            run("diff", "--client-verify", "--output", path, status=2)
            assert json.loads(path.read_text()) == result
            run("diff", "--output", path, status=1)
            assert json.loads(path.read_text()) == result
        dst(f"USE {db}; DROP TABLE z; CREATE TABLE other_t(i INT)")
        schema = json.loads(run("diff", "-t", "z", "-t", "other_t", status=2).stdout)
        assert {e["kind"] for e in schema["differences"]} == {"MISSING_TABLE","EXTRA_TABLE"}
        print("live diff, typed fields, mixed keys, duplicate counts and open ends OK")
        # Deliberately violate the offline requirement after a table has
        # committed. The old transfer digest still matches the target.
        dst(f"DROP DATABASE {db}")
        src(f"USE {db}; CREATE TABLE wait_t LIKE bulk; INSERT INTO wait_t SELECT * FROM bulk; ANALYZE TABLE wait_t")
        with sp.Popen([WR,"copy",*args,"--threads","1"], env=env, stdout=sp.PIPE,
                      stderr=sp.PIPE, text=True) as process:
            for line in process.stderr:
                if line.startswith(f"committed {db}."):
                    name = line.split()[1].split('.')[1]
                    assert name in ("bulk", "wait_t"), name
                    src(f"UPDATE {db}.{name} SET v='new_source' WHERE id=2")
                    break
            out,err = process.communicate(timeout=90)
            assert process.returncode == 2, (out,err)
            deltas = json.loads(out)["differences"]
            assert len(deltas)==1 and deltas[0]["key"]=={"id":"2"}, deltas
            assert deltas[0]["changes"]==[{"column":"v","source":"new_source","target":"t30001"}]
        print("copy re-reads MySQL and reports live differences automatically OK")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "copy-report.json"
            path.write_text(out)
            applied = json.loads(run("repair", "--input", path).stdout)["applied"]
            assert applied == dict(insert=0, update=1, delete=0)
            run("diff")
        print("repair accepts a complete copy difference report OK")
    finally:
        dst(f"DROP DATABASE IF EXISTS {db}")
        src(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql",type=int,required=True)
    parser.add_argument("--wb",type=int,required=True)
    args = parser.parse_args()
    if args.mysql == args.wb:
        parser.error("use distinct disposable servers")
    check(args.mysql,args.wb)
