"""Restore and repair regressions. Use two disposable local servers."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import unittest

from benchmark import WR, sql


class TransferGuards(unittest.TestCase):
    def setUp(self):
        self.db = "wr_guard_" + secrets.token_hex(6)
        self.parent = self.db + "_parent"
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.dump = self.root / "dump"
        for port in passwords:
            for name in (self.parent, self.db):
                self.assertFalse(self.q(port, f"SHOW DATABASES LIKE '{name}'"))
                self.addCleanup(self.q, port, f"DROP DATABASE IF EXISTS {name}")

    def q(self, port, statement):
        return sql(port, passwords[port], statement)

    def cmd(self, port, op, *args, status=0):
        env = dict(os.environ, WB_REPLICATION_PASSWORD=passwords[port],
                   WB_REPLICATION_SOURCE_PASSWORD=passwords[mysql],
                   WB_REPLICATION_TARGET_PASSWORD=passwords[wb])
        p = subprocess.run([WR, op, "-P", str(port), *args], env=env,
                           capture_output=True, text=True, timeout=60)
        self.assertEqual(p.returncode, status, (p.stderr[-1200:], p.stdout[:500]))
        return p

    def export(self, port, fmt="csv"):
        self.cmd(port, "dump", "-D", self.db, "--dir", self.dump,
                 "--users", "none", "--format", fmt)

    def test_catalog_spelling(self):
        if self.q(mysql, "SELECT @@lower_case_table_names") != "2":
            self.skipTest("requires a case-preserving, case-insensitive MySQL catalog")
        db = self.db
        self.q(wb, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE a(id INT PRIMARY KEY); INSERT INTO a VALUES(1);
            CREATE TABLE item(id INT PRIMARY KEY); INSERT INTO item VALUES(2)""")
        self.export(wb)
        self.q(mysql, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE Item(id INT PRIMARY KEY); INSERT INTO Item VALUES(72)""")
        self.cmd(mysql, "load", "--dir", self.dump, status=1)
        self.assertEqual(self.q(mysql, f"SHOW TABLES FROM {db}"), "Item")
        self.q(mysql, f"CREATE TABLE {db}.a(id INT PRIMARY KEY); INSERT INTO {db}.a VALUES(71)")
        for policy in ("drop", "truncate", "append", "skip"):
            p = self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", policy, status=1)
            self.assertIn("Item", p.stderr)
            self.assertEqual(self.q(mysql, f"SELECT * FROM {db}.a; SELECT * FROM {db}.Item"), "71\n72")
        self.q(mysql, f"DROP TABLE {db}.Item; CREATE VIEW {db}.Item AS SELECT * FROM {db}.a")
        self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", "drop", status=1)
        self.assertEqual(self.q(mysql, f"SELECT * FROM {db}.Item"), "71")
        self.q(mysql, f"DROP VIEW {db}.Item")
        self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", "drop")
        self.cmd(mysql, "verify", "--dir", self.dump)
        self.q(mysql, f"DROP DATABASE {db}; CREATE DATABASE {db.upper()}")
        p = self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", "drop", status=1)
        self.assertIn(db.upper(), p.stderr)
        self.assertFalse(self.q(mysql, f"SHOW TABLES FROM {db}"))

    def test_external_collation(self):
        db, parent = self.db, self.parent
        self.q(mysql, f"""CREATE DATABASE {parent}; CREATE DATABASE {db};
            CREATE TABLE {parent}.p(n INT,k VARCHAR(16),PRIMARY KEY(n,k))
              DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
            CREATE TABLE {db}.c(n INT,k VARCHAR(8),CONSTRAINT fk FOREIGN KEY(n,k)
              REFERENCES {parent}.p(n,k)) DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
            INSERT INTO {parent}.p VALUES(1,'key'); INSERT INTO {db}.c VALUES(1,'key')""")
        self.export(mysql)
        self.q(mysql, f"""DROP TABLE {db}.c; CREATE TABLE {db}.c(id INT);
            INSERT INTO {db}.c VALUES(99)""")
        for collation in ("utf8mb4_0900_ai_ci", "latin1_bin"):
            self.q(mysql, f"ALTER TABLE {parent}.p MODIFY k VARCHAR(16) COLLATE {collation} NOT NULL")
            p = self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", "drop", status=1)
            self.assertEqual(self.q(mysql, f"SELECT id FROM {db}.c"), "99")
            self.assertIn("utf8mb4_bin", p.stderr)
            self.assertIn(collation, p.stderr)
        self.q(mysql, f"ALTER TABLE {parent}.p MODIFY k VARCHAR(16) COLLATE utf8mb4_bin NOT NULL")
        self.cmd(mysql, "load", "--dir", self.dump, "--on-existing", "drop")
        self.cmd(mysql, "verify", "--dir", self.dump)

    def test_retained_parent_in_group(self):
        db, parent = self.db, self.parent
        self.q(mysql, f"""CREATE DATABASE {parent}; CREATE DATABASE {db};
            CREATE TABLE {parent}.p(k CHAR(12) COLLATE utf8mb4_bin PRIMARY KEY);
            CREATE TABLE {db}.c(k CHAR(12) COLLATE utf8mb4_bin,
              FOREIGN KEY(k) REFERENCES {parent}.p(k));
            CREATE TABLE {db}.other_t(id INT)""")
        dirs = ["--dir", self.dump, "--dir", self.root / "p"]
        self.cmd(mysql, "dump", "-D", db, "-D", parent, *dirs, "--users", "none")
        self.q(mysql, f"""DROP DATABASE {db};
            ALTER TABLE {parent}.p MODIFY k CHAR(12) COLLATE utf8mb4_0900_ai_ci NOT NULL""")
        p = self.cmd(mysql, "load", *dirs, "--on-existing", "skip", status=1)
        self.assertIn("collation mismatch", p.stderr)
        self.assertFalse(self.q(mysql, f"SHOW DATABASES LIKE '{db}'"))
        self.cmd(mysql, "load", *dirs, "--on-existing", "drop")
        self.cmd(mysql, "verify", *dirs)

    def test_multiline_sql(self):
        db = self.db
        field = "`a``;\nb`"
        ddl = f"CREATE TABLE testnl(id INT PRIMARY KEY,{field} VARCHAR(40))"
        self.q(mysql, f"""CREATE DATABASE {db}; USE {db}; {ddl};
            INSERT INTO testnl VALUES(1,'a;\\nb'),(2,NULL)""")
        self.export(mysql, "sql")
        self.cmd(mysql, "verify", "--dir", self.dump)
        self.q(wb, f"CREATE DATABASE {db}; USE {db}; {ddl}; INSERT INTO testnl VALUES(99,'old')")
        self.cmd(wb, "load", "--dir", self.dump, "--on-existing", "truncate")
        self.cmd(wb, "verify", "--dir", self.dump)
        self.assertEqual(self.q(wb, f"SELECT id,HEX({field}) FROM {db}.testnl ORDER BY id"),
                         "1\t613B0A62\n2\tNULL")

    def test_wrong_sql_header_precedes_drop(self):
        db = self.db
        self.q(mysql, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE a(id INT); CREATE TABLE b(id INT);
            INSERT INTO a VALUES(1); INSERT INTO b VALUES(2)""")
        self.export(mysql, "sql")
        # Swap complete artifacts with their checksums. Only the generated
        # table headers distinguish this error from a valid pair of files.
        path = self.dump / "manifest.json"
        manifest = json.loads(path.read_text())
        a, b = manifest["parts"]
        a["file"], b["file"] = b["file"], a["file"]
        path.write_text(json.dumps(manifest))
        self.q(wb, f"CREATE DATABASE {db}; CREATE TABLE {db}.a(id INT); INSERT INTO {db}.a VALUES(99)")
        p = self.cmd(wb, "load", "--dir", self.dump, "--on-existing", "drop", status=1)
        self.assertIn("invalid SQL header", p.stderr)
        self.assertEqual(self.q(wb, f"SELECT id FROM {db}.a; SHOW TABLES FROM {db}"), "99\na")

    def test_text_json_preflight_precedes_drop(self):
        db = self.db
        self.q(mysql, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE docs(id INT PRIMARY KEY, j JSON);
            INSERT INTO docs VALUES(1,'[1,2]')""")
        self.export(mysql)
        path = self.dump / "manifest.json"
        manifest = json.loads(path.read_text())
        self.assertEqual(manifest["json_mode"], "text")
        manifest["parts"][0]["digest"] ^= 1
        path.write_text(json.dumps(manifest))
        self.q(wb, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE docs(id INT PRIMARY KEY, j JSON);
            INSERT INTO docs VALUES(99,'[9]')""")
        p = self.cmd(wb, "load", "--dir", self.dump, "--on-existing", "drop", status=1)
        self.assertEqual(self.q(wb, f"SELECT id FROM {db}.docs"), "99")
        self.assertIn("JSON preflight mismatch", p.stderr)

    def test_target_json(self):
        db = self.db
        for port in passwords:
            self.q(port, f"""CREATE DATABASE {db}; USE {db};
                CREATE TABLE bag(j JSON); CREATE TABLE keyed(id INT PRIMARY KEY,j JSON)""")
        self.q(mysql, f"INSERT INTO {db}.keyed VALUES(1,JSON_OBJECT('x',1))")
        text = "JSON_OBJECT('y',JSON_ARRAY('2021-09-15'))"
        date = "JSON_OBJECT('y',JSON_ARRAY(CAST('2021-09-15' AS DATE)))"
        self.q(wb, f"USE {db}; INSERT INTO bag VALUES({text}); INSERT INTO keyed VALUES(1,{text})")
        live = ["--target-port", str(wb), "-D", db, "--json-mode", "typed"]
        for table in ("keyed", "bag"):
            path = self.root / (table + ".json")
            self.cmd(mysql, "diff", *live, "-t", table, "--output", path, status=2)
            self.q(wb, f"UPDATE {db}.{table} SET j={date}")
            query = f"SELECT JSON_TYPE(JSON_EXTRACT(j,'$.y[0]')) FROM {db}.{table}"
            self.assertEqual(self.q(wb, query), "DATE")
            for opts in (["--dry-run"], []):
                p = self.cmd(mysql, "repair", *live, "--input", path, *opts, status=1)
                self.assertIn("stale", p.stderr)
                self.assertEqual(self.q(wb, query), "DATE")
        self.q(wb, f"INSERT INTO {db}.bag VALUES({text}),({date}),(NULL)")
        result = json.loads(self.cmd(mysql, "diff", *live, "-t", "bag", status=2).stdout)
        rows = {e["target"]["j"]: e["count"] for e in result["differences"]}
        self.assertEqual(len(rows), 3)
        self.assertEqual(rows[None], 1)
        self.assertEqual(rows['{"y":["2021-09-15"]}'], 1)
        self.assertEqual(next(n for j, n in rows.items() if j and '"date"' in j), 2)
        self.q(wb, f"""INSERT INTO {db}.bag VALUES
            (JSON_OBJECT('n',CAST(7 AS DECIMAL(3,0)))),
            (JSON_OBJECT('n',CAST(7 AS UNSIGNED))),('{{"n":7}}')""")
        fresh = self.root / "fresh.json"
        self.cmd(mysql, "diff", *live, "--output", fresh, status=2)
        report = json.loads(fresh.read_text())
        numeric = [e["target"]["j"] for e in report["differences"]
                   if e["table"] == "bag" and '"n":7' in (e["target"]["j"] or "")]
        self.assertEqual(len(set(numeric)), 3)
        self.assertTrue(any('"u"' in j for j in numeric))
        self.assertTrue(any('"d"' in j for j in numeric))
        self.cmd(mysql, "repair", *live, "--input", fresh)
        replay = json.loads(self.cmd(mysql, "repair", *live, "--input", fresh).stdout)
        self.assertEqual(replay["already_equal"], len(report["differences"]))
        self.cmd(mysql, "diff", *live)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    mysql, wb = args.mysql, args.wb
    if mysql == wb:
        parser.error("use distinct disposable servers")
    passwords = {mysql: os.getenv("WR_MYSQL_PASSWORD", ""), wb: os.getenv("WR_WB_PASSWORD", "")}
    unittest.main(argv=[__file__], verbosity=2)
