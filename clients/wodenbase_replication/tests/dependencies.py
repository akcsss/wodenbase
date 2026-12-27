"""Cross-schema dependencies and definition drift on two disposable servers."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql


def run(mysql, wb, root):
    if mysql == wb:
        raise ValueError("two distinct disposable endpoints required")
    endpoints = {"mysql": mysql, "wb": wb}
    passwords = {k: os.getenv(f"WR_{k.upper()}_PASSWORD", "") for k in endpoints}
    tag = secrets.token_hex(6)
    db = "wr_child_" + tag
    parent = "wr_parent_" + tag

    def query(engine, stmt):
        return sql(endpoints[engine], passwords[engine], stmt)

    def wr(engine, op, path, *options, error=None):
        command = [
            WR,
            op,
            "-P",
            str(endpoints[engine]),
            "--dir",
            root / path,
            "--threads",
            "4",
            *options,
        ]
        proc = subprocess.run(
            command,
            capture_output=True,
            encoding="utf8",
            timeout=120,
            check=False,
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
        )
        if error is None and proc.returncode:
            raise RuntimeError(proc.stderr)
        if error is not None and (not proc.returncode or error not in proc.stderr):
            raise AssertionError(f"expected {error!r} from {op}: {proc.stderr}")

    def drop(engine):
        query(engine, f"DROP DATABASE IF EXISTS {db}; DROP DATABASE IF EXISTS {parent}")

    def record(**data):
        print(json.dumps(data, sort_keys=True), flush=True)

    # Include a quoted schema qualifier, a compound parent key, and an
    # unrelated local table with the same unqualified name as the parent.
    seed = f"""CREATE DATABASE {parent}; CREATE TABLE {parent}.ref(a INT,b INT,PRIMARY KEY(a,b));
        INSERT INTO {parent}.ref VALUES (7,6),(2,4);"""
    create = f"""CREATE DATABASE {db}; USE {db};
        CREATE TABLE ref(id INT PRIMARY KEY);
        CREATE TABLE links(id INT PRIMARY KEY,a INT,b INT,note VARCHAR(80) DEFAULT 'FOREIGN KEY, (x)',
          CONSTRAINT cross_fk FOREIGN KEY(a,b) REFERENCES {parent}.ref(a,b)
          ON UPDATE CASCADE ON DELETE SET NULL);
        INSERT INTO links(id,a,b) VALUES(1,7,6),(2,2,4),(3,NULL,NULL);"""
    for target in endpoints:
        if query(
            target,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{db}','{parent}')",
        ):
            raise RuntimeError("existing fixture")
    try:
        for source in endpoints:
            query(source, seed + create)
            for fmt in ("csv", "parquet", "sql"):
                folder = f"{source}-{fmt}"
                wr(
                    source,
                    "dump",
                    folder,
                    "-D",
                    db,
                    "--format",
                    fmt,
                    "--users",
                    "none",
                    "--chunk-rows",
                    "2",
                )
                m = json.loads((root / folder / "manifest.json").read_text())
                if {t["name"] for t in m["tables"]} != {"ref", "links"} or any(
                    t["parents"] for t in m["tables"]
                ):
                    raise AssertionError("external reference became a local dependency")
            drop(source)
            for target in endpoints:
                for fmt in ("csv", "fallback", "sql", "parquet"):
                    folder = source + "-" + ("csv" if fmt == "fallback" else fmt)
                    wr(target, "load", folder, error="missing external parent")
                    if query(
                        target,
                        f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
                    ):
                        raise AssertionError(
                            "created child database before parent validation"
                        )
                    query(
                        target,
                        f"CREATE DATABASE {db};CREATE TABLE {db}.links(id INT PRIMARY KEY);INSERT INTO {db}.links VALUES(45);CREATE DATABASE {parent};",
                    )
                    for ddl, reason in [
                        (
                            "a INT, b INT, PRIMARY KEY (b,a)",
                            "missing external parent index",
                        ),
                        (
                            "a INT, b INT UNSIGNED, PRIMARY KEY (a,b)",
                            "incompatible key columns",
                        ),
                        ("a INT, q INT, PRIMARY KEY (a,q)", "missing external column"),
                    ]:
                        query(target, f"CREATE TABLE {parent}.ref({ddl})")
                        wr(
                            target,
                            "load",
                            folder,
                            "--on-existing",
                            "drop",
                            error=reason,
                        )
                        if query(target, f"SELECT id FROM {db}.links") != "45":
                            raise AssertionError("preflight changed a target table")
                        query(target, f"DROP TABLE {parent}.ref")
                    drop(target)
                    query(target, seed)
                    wr(
                        target,
                        "load",
                        folder,
                        *(["--no-local-infile"] if fmt == "fallback" else []),
                    )
                    wr(target, "verify", folder)
                    query(
                        target,
                        f"UPDATE {parent}.ref SET b=5 WHERE a=7; DELETE FROM {parent}.ref WHERE a=2;",
                    )
                    rows = query(target, f"SELECT id,a,b FROM {db}.links ORDER BY id")
                    if rows != "1\t7\t5\n2\tNULL\tNULL\n3\tNULL\tNULL":
                        raise AssertionError(f"wrong referential actions: {rows}")
                    query(
                        target,
                        f"UPDATE {parent}.ref SET b=6 WHERE a=7;INSERT INTO {parent}.ref VALUES(2,4); UPDATE {db}.links SET a=2,b=4 WHERE id=2;",
                    )
                    wr(target, "verify", folder)
                    query(
                        target,
                        f"ALTER TABLE {db}.links DROP FOREIGN KEY cross_fk; ALTER TABLE {db}.links ADD CONSTRAINT cross_fk FOREIGN KEY(a,b) REFERENCES {parent}.ref(a,b) ON DELETE CASCADE ON UPDATE CASCADE",
                    )
                    wr(
                        target,
                        "verify",
                        folder,
                        error="foreign key dependency mismatch",
                    )
                    wr(
                        target,
                        "load",
                        folder,
                        "--on-existing",
                        "truncate",
                        error="foreign key dependency mismatch",
                    )
                    if query(target, f"SELECT COUNT(*) FROM {db}.links") != "3":
                        raise AssertionError("incompatible target was truncated")
                    drop(target)
                    record(
                        case="cross_schema",
                        source=source,
                        target=target,
                        format=fmt,
                        status="ok",
                    )

        for engine in endpoints:
            query(
                engine,
                f"""CREATE DATABASE {db}; USE {db};
              CREATE TABLE t(id INT PRIMARY KEY, txt VARCHAR(40), calc INT GENERATED ALWAYS AS(id*2) STORED,
              CONSTRAINT positive CHECK(id>0), INDEX idx(txt(3)));
              CREATE VIEW v AS SELECT id FROM t;
              CREATE FUNCTION f(x INT) RETURNS INT DETERMINISTIC RETURN x*2;
              CREATE PROCEDURE p() SELECT 'CaseSensitive';
              CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.txt=UPPER(NEW.txt);
              CREATE EVENT e ON SCHEDULE EVERY 1 DAY DISABLE DO SELECT 1;""",
            )
            folder = f"drift-{engine}"
            wr(engine, "dump", folder, "-D", db, "--users", "none")
            wr(engine, "verify", folder)
            for name, change in [
                ("VIEW", "ALTER VIEW v AS SELECT id+1 AS id FROM t"),
                (
                    "FUNCTION",
                    "DROP FUNCTION f; CREATE FUNCTION f(x INT) RETURNS INT DETERMINISTIC RETURN x*3",
                ),
                (
                    "PROCEDURE",
                    "DROP PROCEDURE p; CREATE PROCEDURE p() SELECT 'casesensitive'",
                ),
                (
                    "TRIGGER",
                    "DROP TRIGGER tr; CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.txt=LOWER(NEW.txt)",
                ),
                ("EVENT", "ALTER EVENT e DO SELECT 2"),
                ("INDEX", "DROP INDEX idx ON t; CREATE INDEX idx ON t(txt(4))"),
                ("NULLABILITY", "ALTER TABLE t MODIFY txt VARCHAR(40) NOT NULL"),
                ("DEFAULT", "ALTER TABLE t MODIFY txt VARCHAR(40) DEFAULT 'other'"),
                ("COMMENT", "ALTER TABLE t MODIFY txt VARCHAR(40) COMMENT 'changed'"),
                ("TABLE_COMMENT", "ALTER TABLE t COMMENT='changed table'"),
                (
                    "CHECK",
                    "ALTER TABLE t DROP CHECK positive; ALTER TABLE t ADD CONSTRAINT positive CHECK(id>1)",
                ),
                (
                    "GENERATED",
                    "ALTER TABLE t MODIFY calc INT GENERATED ALWAYS AS (id*3) STORED",
                ),
            ]:
                query(engine, f"USE {db}; {change}")
                wr(engine, "verify", folder, error="definition mismatch")
                drop(engine)
                wr(engine, "load", folder)
                wr(engine, "verify", folder)
                record(case="drift", engine=engine, changed=name, status="ok")
            drop(engine)

        for engine in endpoints:
            folder = f"boundaries-{engine}"
            query(
                engine,
                f"""CREATE DATABASE {db};USE {db};
                CREATE TABLE boundary_t(id INT PRIMARY KEY, v INT)
                PARTITION BY RANGE(id) (PARTITION low VALUES LESS THAN(10), PARTITION high VALUES LESS THAN MAXVALUE);
                INSERT INTO boundary_t VALUES(1,1),(12,2);""",
            )
            wr(engine, "dump", folder, "-D", db, "--users", "none")
            for name, clause in [
                (
                    "PARTITION_BOUNDARY",
                    "PARTITION low VALUES LESS THAN(20), PARTITION high VALUES LESS THAN MAXVALUE",
                ),
                (
                    "PARTITION_NAME",
                    "PARTITION renamed VALUES LESS THAN(10), PARTITION high VALUES LESS THAN MAXVALUE",
                ),
            ]:
                query(
                    engine,
                    f"ALTER TABLE {db}.boundary_t REORGANIZE PARTITION low,high INTO ({clause})",
                )
                wr(engine, "verify", folder, error="partition definition mismatch")
                wr(
                    engine,
                    "load",
                    folder,
                    "--on-existing",
                    "truncate",
                    error="partition definition mismatch",
                )
                if query(engine, f"SELECT COUNT(*) FROM {db}.boundary_t") != "2":
                    raise AssertionError("partition preflight lost rows")
                wr(engine, "load", folder, "--on-existing", "drop")
                wr(engine, "verify", folder)
                record(case="drift", engine=engine, changed=name, status="ok")
            drop(engine)

        # MySQL groups memberships with the same admin option. Other
        # servers can report these as independent GRANT statements.
        one, two, user = ("ra_" + tag, "rb_" + tag, "u_" + tag)
        for engine in endpoints:
            if query(
                engine,
                f"SELECT User FROM mysql.user WHERE User IN ('{one}','{two}','{user}')",
            ):
                raise RuntimeError("existing role fixture")

        def clear_roles(engine):
            query(
                engine,
                f"DROP USER IF EXISTS '{user}'@'%'; DROP ROLE IF EXISTS '{one}','{two}'",
            )
            drop(engine)

        try:
            for source in endpoints:
                folder = f"roles-{source}"
                query(
                    source,
                    f"""CREATE DATABASE {db};CREATE TABLE {db}.t(id int primary key);
                  CREATE ROLE '{one}';CREATE ROLE '{two}';
                  CREATE USER '{user}'@'%' ACCOUNT LOCK;
                  GRANT SELECT ON {db}.* TO '{one}';
                  GRANT INSERT ON {db}.* TO '{two}';
                  GRANT '{one}' TO '{user}'@'%' WITH ADMIN OPTION;
                  GRANT '{two}' TO '{user}'@'%' WITH ADMIN OPTION;
                  SET DEFAULT ROLE '{one}','{two}' TO '{user}'@'%';""",
                )
                wr(source, "dump", folder, "-D", db)
                clear_roles(source)
                for target in endpoints:
                    wr(target, "load", folder)
                    wr(target, "verify", folder)
                    wr(target, "load", folder, "--on-existing", "skip")
                    rows = query(
                        target,
                        f"SELECT FROM_USER,WITH_ADMIN_OPTION FROM mysql.role_edges WHERE TO_USER='{user}' ORDER BY FROM_USER",
                    )
                    if rows != f"{one}\tY\n{two}\tY":
                        raise AssertionError(rows)
                    query(target, f"SET DEFAULT ROLE '{two}','{one}' TO '{user}'@'%'")
                    wr(target, "verify", folder)
                    query(target, f"SET DEFAULT ROLE '{one}' TO '{user}'@'%'")
                    wr(target, "verify", folder, error="authorization mismatch")
                    query(
                        target,
                        f"SET DEFAULT ROLE '{one}','{two}' TO '{user}'@'%'; REVOKE '{two}' FROM '{user}'@'%'",
                    )
                    wr(target, "verify", folder, error="authorization mismatch")
                    query(
                        target,
                        f"GRANT '{two}' TO '{user}'@'%' WITH ADMIN OPTION; SET DEFAULT ROLE '{one}','{two}' TO '{user}'@'%'; GRANT DELETE ON {db}.* TO '{one}'",
                    )
                    wr(
                        target,
                        "load",
                        folder,
                        "--on-existing",
                        "drop",
                        error="additional grants",
                    )
                    clear_roles(target)
                    record(
                        case="multiple_roles", source=source, target=target, status="ok"
                    )
            for source in endpoints:
                folder = f"column_grants-{source}"
                query(
                    source,
                    f"""CREATE DATABASE {db}; CREATE DATABASE {parent};
                      CREATE TABLE {db}.ledger(id INT PRIMARY KEY, `tag ON x` INT, quota DECIMAL(12,4));
                      CREATE FUNCTION {db}.calc(i INT) RETURNS INT DETERMINISTIC RETURN i+1;
                      CREATE PROCEDURE {db}.lookup() SELECT 1;
                      CREATE USER '{user}'@'%' ACCOUNT LOCK;
                      GRANT SELECT(id,`tag ON x`),UPDATE(quota) ON {db}.ledger TO '{user}'@'%';
                      GRANT EXECUTE ON FUNCTION {db}.calc TO '{user}'@'%';
                      GRANT EXECUTE ON PROCEDURE {db}.lookup TO '{user}'@'%';
                      GRANT SELECT ON {parent}.* TO '{user}'@'%';""",
                )
                wr(source, "dump", folder, "-D", db)
                clear_roles(source)
                for target in endpoints:
                    wr(target, "load", folder)
                    wr(target, "verify", folder)
                    grants = query(target, f"SHOW GRANTS FOR '{user}'@'%'").lower()
                    if parent in grants or not all(
                        x in grants
                        for x in ("tag on x", "quota", "calc", "lookup", "execute")
                    ):
                        raise AssertionError(f"unexpected grants {grants}")
                    cols = query(
                        target,
                        f"SELECT LOWER(Column_name),LOWER(Column_priv) FROM mysql.columns_priv WHERE Db='{db}' AND User='{user}' ORDER BY Column_name",
                    )
                    if cols.splitlines() != [
                        "id\tselect",
                        "quota\tupdate",
                        "tag on x\tselect",
                    ]:
                        raise AssertionError(f"unexpected column privileges {cols!r}")
                    query(
                        target, f"REVOKE UPDATE(quota) ON {db}.ledger FROM '{user}'@'%'"
                    )
                    wr(target, "verify", folder, error="authorization mismatch")
                    clear_roles(target)
                    record(
                        case="column_grants", source=source, target=target, status="ok"
                    )
        finally:
            for engine in endpoints:
                clear_roles(engine)
    finally:
        for engine in endpoints:
            drop(engine)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", required=True, type=int)
    parser.add_argument("--wb", required=True, type=int)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
