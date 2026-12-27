"""Run against two disposable, distinct local instances (MySQL 8 and Wodenbase)."""
import argparse
import json
import os
import secrets
import subprocess as sp
import tempfile
from pathlib import Path

from benchmark import WR, sql


def check(mysql, wb, root):
    db = "wr_test_" + secrets.token_hex(5)
    role, user = db + "_role", db + "_user"
    password = {mysql: os.environ.get("WR_MYSQL_PASSWORD", ""),
                wb: os.environ.get("WR_WB_PASSWORD", "")}

    def query(port, statement):
        return sql(port, password[port], statement)

    def run(port, cmd, folder, *flags, error=None):
        result = sp.run([WR, cmd, "-P", str(port), "--dir", root / folder, "--threads", "4", *flags],
                        env=dict(os.environ, WB_REPLICATION_PASSWORD=password[port]),
                        capture_output=True, text=True, check=False)
        if error is None and result.returncode:
            raise RuntimeError(result.stderr)
        if error is not None and (result.returncode == 0 or error not in result.stderr):
            raise RuntimeError(f"expected {error}: {result.stderr}")

    for port in password:
        if query(port, f"SHOW DATABASES LIKE '{db}'") or query(
                port, f"SELECT User FROM mysql.user WHERE User IN ('{role}','{user}')"):
            raise RuntimeError("existing test fixture")
    try:
        query(mysql, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE parent(id BIGINT UNSIGNED PRIMARY KEY, v VARCHAR(128), b VARBINARY(128),
                d DECIMAL(30,10), j JSON, dt DATETIME(6), g BIGINT UNSIGNED AS (id) STORED, KEY(v));
            INSERT INTO parent (id,v,b,d,j,dt) VALUES
            (0,'abc,"字\\n\\r\\0\\\\x',X'00FF10',123456789123456789.654321,'{{"k":1,"b":true}}','2022-02-01 10:20:30.123456'),
            (7,'\\\\N',X'',-1.2,NULL,NULL),(8,'',NULL,1.1,'[1,2,3]',NULL),
            (10,'NULL',X'1234',NULL,NULL,NULL),(100,NULL,NULL,NULL,'{{}}',NULL);
            CREATE TABLE child(id INT PRIMARY KEY, pid BIGINT UNSIGNED, FOREIGN KEY(pid) REFERENCES parent(id));
            INSERT INTO child VALUES(3,0),(4,7);
            CREATE TABLE unkeyed(v TEXT);
            INSERT INTO unkeyed VALUES('a'),('a'),(NULL),('test');
            CREATE TABLE empty_t(i INT);
            CREATE FUNCTION fn(i int) RETURNS int DETERMINISTIC RETURN i+2;
            CREATE VIEW parent_v AS SELECT id,v FROM parent;
            CREATE VIEW parent_v2 AS SELECT id FROM parent_v;""")
        read = f"SELECT id,HEX(v),HEX(b),d,j,dt,g FROM {db}.parent ORDER BY id"
        reference = query(mysql, read)
        for source in (mysql, wb):
            for fmt in ("csv", "sql", "parquet"):
                folder = f"{source}-{fmt}"
                run(source, "dump", folder, "-D", db, "--format", fmt, "--chunk-rows", "3")
                for target in (mysql, wb):
                    run(target, "load", folder, "--on-existing", "drop")
                    run(target, "verify", folder)
                    assert query(target, read) == reference
                    assert query(target, f"SELECT COUNT(*) FROM {db}.child") == "2"
                    assert query(target, f"SELECT COUNT(*) FROM {db}.parent_v2") == "5"
                    assert query(target, f"SELECT COUNT(*) FROM {db}.unkeyed") == "4"
                    print(source, fmt, target, "OK")
        folder = f"{mysql}-csv"
        run(wb, "load", folder, error="conflicts")
        run(wb, "load", folder, "--on-existing", "skip")
        run(wb, "load", folder, "--on-existing", "drop", "--no-local-infile")
        manifest = json.loads((root / folder / "manifest.json").read_text())
        (root / folder / manifest["parts"][0]["file"]["path"]).write_bytes(b"broken")
        run(wb, "load", folder, "--on-existing", "drop", error="checksum mismatch")
        assert query(wb, read) == reference

        for port in password:
            query(port, f"DROP DATABASE {db}; CREATE DATABASE {db}; CREATE TABLE {db}.t(id INT PRIMARY KEY)")
        query(mysql, f"INSERT INTO {db}.t VALUES(1),(2)")
        query(wb, f"INSERT INTO {db}.t VALUES(3)")
        run(mysql, "dump", "plain", "-D", db, "--users", "none")
        run(wb, "load", "plain", "--on-existing", "append")
        assert query(wb, f"SELECT COUNT(*) FROM {db}.t") == "3"
        run(wb, "verify", "plain", error="content mismatch")
        run(wb, "load", "plain", "--on-existing", "append", error="loading")
        run(wb, "load", "plain", "--on-existing", "truncate")
        assert query(wb, f"SELECT COUNT(*) FROM {db}.t") == "2"
        query(mysql, f"""USE {db};
            CREATE ROLE '{role}'; CREATE USER '{user}'@'%' ACCOUNT LOCK;
            GRANT SELECT ON {db}.* TO '{role}';
            GRANT '{role}' TO '{user}'@'%';
            SET DEFAULT ROLE '{role}' TO '{user}'@'%';
            CREATE DEFINER='{user}'@'%' VIEW v AS SELECT id FROM t;
            CREATE PROCEDURE pr() SELECT 1;
            CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.id=NEW.id;
            CREATE EVENT ev ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1;""")
        run(mysql, "dump", "listed", "-D", db, "--users", user + "@%")
        assert len(list((root / "listed/auth").glob("*.sql"))) >= 5
        run(mysql, "dump", "grants", "-D", db)
        run(wb, "load", "grants", "--on-existing", "drop")
        assert query(wb, f"SELECT ACCOUNT_LOCKED FROM mysql.user WHERE User='{user}'") == "Y"
        assert query(wb, f"SELECT DEFAULT_ROLE_USER FROM mysql.default_roles WHERE USER='{user}'") == role
        literal_db = db.replace("_", r"\_")
        assert query(wb, f"SELECT HEX(Db) FROM mysql.db WHERE User='{role}'") == literal_db.encode().hex().upper()
        assert "GRANT SELECT ON" in query(wb, f"SHOW GRANTS FOR '{role}'@'%'")
        run(wb, "dump", "all-accounts", "-D", db, "--users", "all")
        run(wb, "dump", "reverse", "-D", db)
        # A broader original role cannot be reused as a scoped role.
        run(mysql, "load", "reverse", "--on-existing", "drop", error="additional grants")
        query(mysql, f"REVOKE SELECT ON {db}.* FROM '{role}'; GRANT SELECT ON `{literal_db}`.* TO '{role}'")
        run(mysql, "load", "reverse", "--on-existing", "drop")
        query(wb, f"DROP DATABASE {db}; DROP USER '{user}'@'%'; DROP ROLE '{role}'")
        run(mysql, "dump", "no-grants", "-D", db, "--users", "none")
        assert not (root / "no-grants/auth").exists()
        run(wb, "load", "no-grants")
        assert query(wb, f"SELECT ACCOUNT_LOCKED FROM mysql.user WHERE User='{user}'") == "Y"
        print("conflicts, corruption, fallback, grants, objects and locked definer OK")
        # PK order differs from the physical column order. Every leading
        # value occurs many times and both signs occur in the test set.
        for port in password:
            query(port, f"DROP DATABASE {db}; DROP USER IF EXISTS '{user}'@'%'; "
                        f"DROP ROLE IF EXISTS '{role}'; CREATE DATABASE {db}")
        query(mysql, f"""USE {db}; SET SESSION cte_max_recursion_depth=15000;
            CREATE TABLE ranges_t (seq INT, tag VARCHAR(500), bucket INT,
                PRIMARY KEY(bucket,seq));
            INSERT INTO ranges_t WITH RECURSIVE seqs AS
                (SELECT 1 n UNION ALL SELECT n+1 FROM seqs WHERE n<14000)
                SELECT n, CASE MOD(n,9)
                    WHEN 0 THEN NULL WHEN 1 THEN '' WHEN 2 THEN 'NULL'
                    WHEN 3 THEN CONCAT('a,b',CHAR(34),'x',CHAR(92),'n')
                    WHEN 4 THEN CONCAT('x',CHAR(10),CHAR(13),CHAR(0),'y')
                    WHEN 5 THEN CONCAT(CHAR(92),'N')
                    WHEN 6 THEN CONCAT('测,试',CHAR(9),'a')
                    WHEN 7 THEN CONCAT(REPEAT('x',330),',long')
                    ELSE CONCAT(CHAR(92),',',CHAR(92)) END,
                    MOD(n,97)-48 FROM seqs;
            ANALYZE TABLE ranges_t;""")
        read=f"SELECT bucket,seq,HEX(tag) FROM {db}.ranges_t ORDER BY bucket,seq"
        reference=query(mysql,read)
        run(mysql,"dump","compound","-D",db,"--chunk-rows","1000")
        meta=json.loads((root/"compound/manifest.json").read_text())
        assert meta["tables"][0]["split_key"]=="bucket"
        assert len({Path(p["file"]["path"]).stem.split("-")[1] for p in meta["parts"]})>1
        assert sum(p["rows"] for p in meta["parts"])==14000
        assert all(p["quoted"] for p in meta["parts"])
        for target in (wb,mysql):
            run(target,"load","compound","--on-existing","drop")
            assert query(target,read)==reference
        print("composite ranges and quoted stream OK")
    finally:
        for port in password:
            query(port, f"DROP DATABASE IF EXISTS {db}; DROP USER IF EXISTS '{user}'@'%'; DROP ROLE IF EXISTS '{role}'")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    ports = parser.parse_args()
    if ports.mysql == ports.wb:
        parser.error("use separate disposable instances")
    with tempfile.TemporaryDirectory() as tmp:
        check(ports.mysql, ports.wb, Path(tmp))
