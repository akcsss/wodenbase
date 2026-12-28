"""Case-sensitive and folding target catalogs. Use two disposable instances."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql


def run(mysql, wb, root):
    assert mysql != wb
    ports = {"mysql": mysql, "wb": wb}
    secrets_by_engine = {
        e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports
    }
    suffix = secrets.token_hex(6)
    app = "wr_App_" + suffix
    ref = "wr_Data_" + suffix
    clash = "wr_name_guard_" + suffix

    def q(e, text):
        return sql(ports[e], secrets_by_engine[e], text)

    def cmd(e, op, *args, error=None):
        p = subprocess.run(
            [WR, op, "--threads", "4", "-P", str(ports[e]), *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=secrets_by_engine[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error:
            assert p.returncode and error in p.stderr, (error, p.stderr[-1300:])
        elif p.returncode:
            raise RuntimeError(p.stderr[-1400:])

    def drop(e):
        for name in (app, app.lower(), ref, ref.lower(), clash):
            q(e, f"DROP DATABASE IF EXISTS {name}")

    def pair(fmt):
        return ["--dir", root / (fmt + "-a"), "--dir", root / (fmt + "-b")]

    def guard():
        assert (
            q("wb", f"SELECT * FROM {clash}.keep; SELECT * FROM {clash}.item")
            == "71\n72"
        )
        assert not q(
            "wb",
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{ref.lower()}'",
        )

    def check(e, a, b, item, master, child, view):
        result = q(
            e,
            f"""USE {a};
            SELECT Id,Label,Gen FROM {item} ORDER BY Id;
            SELECT * FROM {view};
            CALL ReadIt();
            SELECT {b}.AddNum(4);
            INSERT INTO {item}(Id,Label) VALUES(20,'Case');
            SELECT Id,Label FROM {item} WHERE Id>10;
            DELETE FROM {item} WHERE Id>10;
            SELECT STATUS FROM information_schema.events WHERE EVENT_SCHEMA=DATABASE();
            DELETE FROM {b}.{master} WHERE ItemId=1;
            SELECT COUNT(*) FROM {child};
            INSERT INTO {b}.{master} VALUES(1,'AbC');
            INSERT INTO {child} VALUES(2,1);""",
        )
        assert result == "5\tItem\t10\n1\tAbC\n1\n11\n21\tCase\nDISABLED\n0", result

    # Tests need a MySQL source that can store both case variants.
    assert q("mysql", "SELECT @@lower_case_table_names") == "0"
    assert q("wb", "SELECT @@lower_case_table_names") == "1"
    for e in ports:
        for name in (app, app.lower(), ref, ref.lower(), clash):
            assert not q(
                e,
                f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{name}'",
            )
    try:
        q(
            "wb",
            f"CREATE DATABASE {clash};USE {clash};CREATE TABLE keep(id INT PRIMARY KEY);CREATE TABLE item(id INT PRIMARY KEY);INSERT INTO keep VALUES(71);INSERT INTO item VALUES(72)",
        )
        for kind in ("table", "view"):
            second = (
                "CREATE TABLE item(id INT PRIMARY KEY);INSERT INTO item VALUES(42)"
                if kind == "table"
                else "CREATE VIEW item AS SELECT id+1 AS id FROM Item"
            )
            q(
                "mysql",
                f"CREATE DATABASE {ref};CREATE TABLE {ref}.peer(id INT); CREATE DATABASE {clash};USE {clash};CREATE TABLE keep(id INT PRIMARY KEY);INSERT INTO keep VALUES(1);CREATE TABLE Item(id INT PRIMARY KEY); INSERT INTO Item VALUES(41);{second}",
            )
            paths = pair(kind)
            cmd("mysql", "dump", "-D", ref, "-D", clash, *paths, "--users", "none")
            drop("mysql")
            cmd("mysql", "load", *paths)
            cmd("mysql", "verify", *paths)
            assert (
                q("mysql", f"USE {clash}; SELECT * FROM Item;SELECT * FROM item")
                == "41\n42"
            )
            drop("mysql")
            for policy in ("error", "skip", "drop", "truncate", "append"):
                cmd(
                    "wb",
                    "load",
                    *paths,
                    "--on-existing",
                    policy,
                    error="names collide on target",
                )
                guard()
            cmd("wb", "verify", *paths, error="names collide on target")
            guard()
        drop("wb")

        # A group member must not replace an external parent or view input
        # whose schema differs from the selected schema only by case.
        for kind in ("foreign", "view_ref", "routine_ref"):
            other = ref.lower()
            obj = {
                "foreign": f"CREATE TABLE child(pid INT, FOREIGN KEY(pid) REFERENCES {other}.items(id)); INSERT INTO child VALUES(71)",
                "view_ref": f"CREATE VIEW v AS SELECT id FROM {other}.items",
                "routine_ref": f"CREATE PROCEDURE p() SELECT id FROM {other}.items",
            }[kind]
            q(
                "mysql",
                f"""CREATE DATABASE {ref}; CREATE DATABASE {other}; CREATE DATABASE {app};
              CREATE TABLE {ref}.items(id INT PRIMARY KEY); INSERT INTO {ref}.items VALUES(1);
              CREATE TABLE {other}.items(id INT PRIMARY KEY); INSERT INTO {other}.items VALUES(71);
              USE {app};{obj}""",
            )
            paths = pair(kind)
            cmd("mysql", "dump", "-D", app, "-D", ref, *paths, "--users", "none")
            cmd("mysql", "verify", *paths)
            drop("mysql")
            q(
                "wb",
                f"CREATE DATABASE {other};CREATE TABLE {other}.items(id INT PRIMARY KEY);INSERT INTO {other}.items VALUES(71)",
            )
            cmd(
                "wb",
                "load",
                *paths,
                "--on-existing",
                "drop",
                error="database names collide on target",
            )
            assert q("wb", f"SELECT id FROM {other}.items") == "71"
            assert not q(
                "wb",
                f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{app.lower()}'",
            )
            drop("wb")

        for src in ports:
            source_name = str.lower if src == "wb" else str
            db, dep = source_name(app), source_name(ref)
            tbl, parent, child = map(source_name, ["Item", "Master", "Child"])
            q(
                src,
                f"""CREATE DATABASE {ref};USE {ref};
                CREATE TABLE Master(ItemId INT PRIMARY KEY,Note VARCHAR(32),INDEX IdX(Note));
                INSERT INTO Master VALUES(1,'AbC');
                CREATE VIEW Shown AS SELECT ItemId,Note FROM Master;
                CREATE FUNCTION AddNum(x INT) RETURNS INT DETERMINISTIC RETURN x+7;
                CREATE DATABASE {app};USE {app};
                CREATE TABLE Child(Id INT PRIMARY KEY,Pid INT,CONSTRAINT MyFK FOREIGN KEY (Pid) REFERENCES {ref}.Master(ItemId) ON DELETE CASCADE);
                INSERT INTO Child VALUES(2,1);
                CREATE TABLE Item(Id INT PRIMARY KEY,Label VARCHAR(20),Gen INT GENERATED ALWAYS AS (Id*2) STORED);
                INSERT INTO Item(Id,Label) VALUES(5,'Item');
                CREATE VIEW SummaryView AS SELECT ItemId,Note FROM {ref}.Shown;
                CREATE PROCEDURE ReadIt() SELECT ItemId FROM {dep}.{parent};
                CREATE TRIGGER Tr BEFORE INSERT ON Item FOR EACH ROW SET NEW.Id=NEW.Id+1;
                CREATE EVENT SendIt ON SCHEDULE EVERY 1 DAY STARTS '2098-01-01 00:00:00' DISABLE DO CALL ReadIt();""",
            )
            check(src, db, dep, tbl, parent, child, source_name("SummaryView"))
            for fmt in ("csv", "sql", "parquet"):
                paths = pair(src + fmt)
                cmd(
                    src,
                    "dump",
                    "-D",
                    app,
                    "-D",
                    ref,
                    *paths,
                    "--users",
                    "none",
                    "--format",
                    fmt,
                )
                manifest = json.loads((paths[1] / "manifest.json").read_text())
                assert manifest["database"] == db
                assert {t["name"] for t in manifest["tables"]} == {child, tbl}
                assert ("PROCEDURE", "ReadIt") in {
                    (o["kind"], o["name"]) for o in manifest["objects"]
                }
                cmd(src, "verify", *paths)
            if src == "wb":
                # A different catalog spelling must still resolve to the same
                # routine. A changed body must fail both readback and preflight.
                paths = pair(src + "csv")
                q(src, f"""USE {db}; DROP PROCEDURE readit;
                    CREATE PROCEDURE rEaDiT() SELECT ItemId FROM {dep}.{parent}""")
                cmd(src, "verify", *paths)
                q(src, f"""USE {db}; DROP PROCEDURE READIT;
                    CREATE PROCEDURE rEaDiT() SELECT ItemId+1 FROM {dep}.{parent}""")
                cmd(src, "verify", *paths, error="definition mismatch: PROCEDURE")
                cmd(src, "load", *paths, "--on-existing", "skip",
                    error="definition mismatch: PROCEDURE")
                assert q(src, f"CALL {db}.readit()") == "2"
            drop(src)
            for dst in ports:
                canonical = str.lower if dst == "wb" else str
                a, b, t, m, k = map(canonical, [db, dep, tbl, parent, child])
                for fmt in ("csv", "sql", "parquet", "fallback"):
                    paths = pair(src + ("csv" if fmt == "fallback" else fmt))
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", *paths, *opts)
                    cmd(dst, "verify", *paths)
                    check(dst, a, b, t, m, k, canonical(source_name("SummaryView")))
                    cmd(dst, "verify", *paths)
                    cmd(dst, "load", *paths, "--on-existing", "skip", *opts)
                    q(dst, f"UPDATE {a}.{t} SET Label='item'")
                    cmd(dst, "verify", *paths, error="content mismatch")
                    cmd(
                        dst,
                        "load",
                        *paths[2:],
                        *paths[:2],
                        "--on-existing",
                        "drop",
                        *opts,
                    )
                    check(dst, a, b, t, m, k, canonical(source_name("SummaryView")))
                    cmd(dst, "verify", *paths)
                    drop(dst)
                    print(
                        json.dumps(
                            {
                                "source": src,
                                "target": dst,
                                "format": fmt,
                                "status": "ok",
                            }
                        ),
                        flush=True,
                    )
    finally:
        for e in ports:
            drop(e)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
