"""Restore independent manifests containing cross-schema dependency cycles."""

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
        raise ValueError("Use two disposable servers")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {k: os.getenv(f"WR_{k.upper()}_PASSWORD", "") for k in ports}
    tag = secrets.token_hex(5)
    a, b, outside = ("wr_" + s + tag for s in ["a", "b", "external"])
    role, user = "wr_role_" + tag, "wr_user_" + tag

    def q(engine, stmt):
        return sql(ports[engine], passwords[engine], stmt)

    def invoke(engine, op, *options, error=None):
        p = subprocess.run(
            [WR, op, "-P", str(ports[engine]), "--threads", "8", *options],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
            check=False,
            capture_output=True,
            text=True,
            timeout=180,
        )
        if error is None and p.returncode:
            raise RuntimeError(p.stderr)
        if error and (not p.returncode or error not in p.stderr):
            raise AssertionError(f"expected {error}: {p.stderr}")

    fixtures = f"""
        CREATE DATABASE {a};
        CREATE DATABASE {b};
        CREATE TABLE {a}.heads(id INT PRIMARY KEY,tail INT,note VARCHAR(80) DEFAULT 'FOREIGN KEY, (x)');
        CREATE TABLE {b}.tails(id INT PRIMARY KEY,head INT,
          CONSTRAINT tail_link FOREIGN KEY(head) REFERENCES {a}.heads(id) ON UPDATE CASCADE);
        ALTER TABLE {a}.heads ADD CONSTRAINT head_link FOREIGN KEY(tail) REFERENCES {b}.tails(id) ON DELETE SET NULL;
        INSERT INTO {a}.heads(id,tail) VALUES(1,NULL),(3,NULL);
        INSERT INTO {b}.tails VALUES (2,1),(4,3);
        UPDATE {a}.heads SET tail=id+1;
        CREATE VIEW {b}.base_v AS SELECT id,head FROM {b}.tails;
        CREATE VIEW {a}.cross_v AS SELECT id,head FROM {b}.base_v;
        CREATE ROLE '{role}';
        CREATE USER '{user}'@'%' ACCOUNT LOCK;
        GRANT SELECT ON {a}.* TO '{role}';
        GRANT INSERT ON {b}.* TO '{role}';
        GRANT '{role}' TO '{user}'@'%';
        SET DEFAULT ROLE '{role}' TO '{user}'@'%';
    """

    def cleanup(engine):
        q(engine, f"DROP DATABASE IF EXISTS {outside}")
        # Remove both edges first, even after an intentionally incomplete load.
        for db, key in [(a, "head_link"), (b, "tail_link")]:
            table = q(
                engine,
                f"SELECT TABLE_NAME FROM information_schema.referential_constraints WHERE constraint_schema='{db}' AND constraint_name='{key}'",
            )
            if table:
                if table not in ("heads", "tails", "child_t"):
                    raise RuntimeError("unexpected fixture table")
                q(engine, f"ALTER TABLE {db}.{table} DROP FOREIGN KEY {key}")
        q(
            engine,
            f"DROP DATABASE IF EXISTS {a}; DROP DATABASE IF EXISTS {b}; DROP USER IF EXISTS '{user}'@'%'; DROP ROLE IF EXISTS '{role}'",
        )

    def check_data(engine):
        if q(engine, f"SELECT id,tail FROM {a}.heads ORDER BY id") != "1\t2\n3\t4":
            raise AssertionError("heads data mismatch")
        if q(engine, f"SELECT id,head FROM {a}.cross_v ORDER BY id") != "2\t1\n4\t3":
            raise AssertionError("cross-schema view mismatch")
        grants = q(engine, f"SHOW GRANTS FOR '{role}'@'%'")
        actual = q(
            engine, f"SELECT HEX(Db) FROM mysql.db WHERE User='{role}'"
        ).splitlines()
        expected = {db.replace("_", r"\_").encode().hex().upper() for db in (a, b)}
        if (
            set(actual) != expected
            or "SELECT ON" not in grants
            or "INSERT ON" not in grants
        ):
            raise AssertionError(f"lost or widened shared grants: {grants}")
        if (
            q(
                engine,
                f"SELECT DEFAULT_ROLE_USER FROM mysql.default_roles WHERE USER='{user}'",
            )
            != role
        ):
            raise AssertionError("lost default role")

    for engine in ports:
        if q(
            engine,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME IN ('{a}','{b}','{outside}')",
        ) or q(
            engine, f"SELECT User FROM mysql.user WHERE User IN ('{user}','{role}')"
        ):
            raise RuntimeError("fixture exists")
    try:
        for src in ports:
            q(src, fixtures)
            pairs = {}
            for fmt in ("csv", "sql", "parquet"):
                da, db = root / f"{src}-{fmt}-a", root / f"{src}-{fmt}-b"
                if fmt == "sql":
                    config = root / f"{src}.toml"
                    config.write_text(
                        f'dir={json.dumps([str(da), str(db)])}\n[dump]\ndatabase=["{a}","{b}"]\nformat="sql"\nchunk-rows=1\n'
                    )
                    invoke(src, "dump", "--config", config)
                else:
                    invoke(
                        src,
                        "dump",
                        "-D",
                        a,
                        "-D",
                        b,
                        "--dir",
                        da,
                        "--dir",
                        db,
                        "--format",
                        fmt,
                        "--chunk-rows",
                        "1",
                    )
                for path, name in ((da, a), (db, b)):
                    meta = json.loads((path / "manifest.json").read_text())
                    if (
                        meta["version"] != 3
                        or meta["database"] != name
                        or meta["format"] != fmt
                    ):
                        raise AssertionError("incorrect database-directory pairing")
                pairs[fmt] = (da, db)
            cleanup(src)
            for target in ports:
                for fmt in ("csv", "sql", "parquet", "fallback", "mixed"):
                    da, db = pairs.get(fmt, pairs["csv"])
                    if fmt == "mixed":
                        db = pairs["parquet"][1]
                    dirs = ["--dir", da, "--dir", db]
                    reverse = ["--dir", db, "--dir", da]
                    flags = ["--no-local-infile"] if fmt == "fallback" else []
                    invoke(target, "load", "--dir", da, error="missing external parent")
                    invoke(
                        target,
                        "load",
                        "--dir",
                        da,
                        "--dir",
                        da,
                        error="duplicate database",
                    )
                    if q(target, f"SHOW DATABASES LIKE '{a}'"):
                        raise AssertionError("missing dependency mutated the target")
                    invoke(target, "load", *dirs, *flags)
                    invoke(target, "verify", *reverse)
                    check_data(target)
                    invoke(target, "load", *reverse, error="target conflicts")
                    invoke(target, "load", *dirs, "--on-existing", "skip")
                    invoke(
                        target,
                        "load",
                        *dirs,
                        "--on-existing",
                        "append",
                        error="cycle between retained tables",
                    )
                    # A reference outside the supplied group must block
                    # replacement before either member is touched.
                    q(
                        target,
                        f"CREATE DATABASE {outside};CREATE TABLE {outside}.guard_t(v INT, FOREIGN KEY(v) REFERENCES {b}.tails(id))",
                    )
                    invoke(
                        target,
                        "load",
                        *dirs,
                        "--on-existing",
                        "drop",
                        error="referenced by",
                    )
                    check_data(target)
                    q(target, f"DROP DATABASE {outside}")
                    # If the last directory is bad the first table, its
                    # data and its existing foreign keys must all survive.
                    m = json.loads((db / "manifest.json").read_text())
                    part = db / m["parts"][0]["file"]["path"]
                    original = part.read_bytes()
                    try:
                        part.write_bytes(b"damaged")
                        invoke(
                            target,
                            "load",
                            *dirs,
                            "--on-existing",
                            "drop",
                            error="checksum mismatch",
                        )
                    finally:
                        part.write_bytes(original)
                    check_data(target)
                    invoke(target, "verify", *dirs)
                    invoke(target, "load", *reverse, "--on-existing", "drop", *flags)
                    check_data(target)
                    q(
                        target,
                        f"UPDATE {a}.heads SET id=5 WHERE id=1;DELETE FROM {b}.tails WHERE id=4;",
                    )
                    if (
                        q(target, f"SELECT head FROM {b}.tails WHERE id=2") != "5"
                        or q(target, f"SELECT tail IS NULL FROM {a}.heads WHERE id=3")
                        != "1"
                    ):
                        raise AssertionError("missing referential actions")
                    invoke(target, "verify", *dirs, error="content mismatch")
                    cleanup(target)
                    print(
                        json.dumps(
                            {
                                "source": src,
                                "target": target,
                                "format": fmt,
                                "status": "ok",
                            }
                        ),
                        flush=True,
                    )
        for src in ports:
            q(
                src,
                f"""CREATE DATABASE {a} CHARACTER SET latin1 COLLATE latin1_bin;
                CREATE TABLE {a}.labels(id INT PRIMARY KEY,v VARCHAR(30), mixed TEXT CHARACTER SET utf8mb4);
                INSERT INTO {a}.labels VALUES (1,'café','中文');
                CREATE DATABASE {b} CHARACTER SET utf8mb4;
                CREATE TABLE {b}.keep(id INT PRIMARY KEY);
                INSERT INTO {b}.keep VALUES(10);""",
            )
            da, db = root / f"{src}-labels", root / f"{src}-guard"
            invoke(
                src,
                "dump",
                "-D",
                a,
                "-D",
                b,
                "--dir",
                da,
                "--dir",
                db,
                "--users",
                "none",
            )
            cleanup(src)
            for target in ports:
                dirs = ["--dir", db, "--dir", da]
                invoke(target, "load", *dirs)
                invoke(target, "verify", *dirs)
                if (
                    q(target, f"SELECT HEX(v),HEX(mixed) FROM {a}.labels")
                    != "636166E9\tE4B8ADE69687"
                ):
                    raise AssertionError("string bytes differ")
                q(
                    target,
                    f"ALTER DATABASE {a} CHARACTER SET latin1 COLLATE latin1_swedish_ci",
                )
                invoke(target, "verify", *dirs, error="database collation mismatch")
                q(target, f"INSERT INTO {b}.keep VALUES(88)")
                invoke(
                    target,
                    "load",
                    *dirs,
                    "--on-existing",
                    "drop",
                    error="database collation mismatch",
                )
                if q(target, f"SELECT COUNT(*) FROM {b}.keep") != "2":
                    raise AssertionError(
                        "other database changed during failed preflight"
                    )
                q(
                    target,
                    f"DELETE FROM {b}.keep WHERE id=88; ALTER DATABASE {a} CHARACTER SET latin1 COLLATE latin1_bin; ALTER TABLE {a}.labels MODIFY v VARCHAR(30) CHARACTER SET latin1 COLLATE latin1_swedish_ci",
                )
                invoke(target, "verify", *dirs, error="column collation mismatch")
                invoke(
                    target,
                    "load",
                    *dirs,
                    "--on-existing",
                    "truncate",
                    error="column collation mismatch",
                )
                if q(target, f"SELECT COUNT(*) FROM {b}.keep") != "1":
                    raise AssertionError("truncated before group preflight finished")
                q(
                    target,
                    f"ALTER TABLE {a}.labels DEFAULT CHARACTER SET latin1 COLLATE latin1_swedish_ci",
                )
                invoke(target, "verify", *dirs, error="table collation mismatch")
                invoke(target, "load", *dirs, "--on-existing", "drop")
                invoke(target, "verify", *dirs)
                invoke(target, "load", *dirs, "--on-existing", "truncate")
                invoke(target, "verify", *dirs)
                cleanup(target)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "target": target,
                            "format": "collation",
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
        for engine in ports:
            q(
                engine,
                f"CREATE DATABASE {a}; USE {a}; CREATE TABLE keep(id int PRIMARY KEY); CREATE TABLE tree(id int PRIMARY KEY,p int,FOREIGN KEY(p) REFERENCES tree(id)); INSERT INTO tree VALUES(1,NULL),(2,1)",
            )
            folder = root / f"partial-{engine}"
            invoke(engine, "dump", "-D", a, "--dir", folder, "--users", "none")
            q(engine, f"DROP TABLE {a}.tree; INSERT INTO {a}.keep VALUES(88)")
            invoke(engine, "load", "--dir", folder, "--on-existing", "skip")
            if (
                q(engine, f"SELECT id FROM {a}.keep") != "88"
                or q(engine, f"SELECT p FROM {a}.tree WHERE id=2") != "1"
            ):
                raise AssertionError(
                    "partial skip changed retained rows or omitted a self-reference"
                )
            cleanup(engine)
            print(
                json.dumps(
                    {
                        "source": engine,
                        "target": engine,
                        "format": "partial-skip",
                        "status": "ok",
                    }
                ),
                flush=True,
            )
        # With retained tables, execute parent schemas first even if the
        # child manifest is the first argument and no rows have been loaded.
        for src in ports:
            q(
                src,
                f"""CREATE DATABASE {a}; CREATE DATABASE {b};
                    CREATE TABLE {b}.master_t(id INT PRIMARY KEY);
                    CREATE TABLE {a}.child_t(id INT PRIMARY KEY,v INT,CONSTRAINT head_link FOREIGN KEY(v) REFERENCES {b}.master_t(id));
                    INSERT INTO {b}.master_t VALUES(1); INSERT INTO {a}.child_t VALUES(2,1);""",
            )
            da, db = root / f"append-a-{src}", root / f"append-b-{src}"
            invoke(
                src,
                "dump",
                "-D",
                a,
                "-D",
                b,
                "--dir",
                da,
                "--dir",
                db,
                "--users",
                "none",
            )
            for target in ports:
                if target != src:
                    q(
                        target,
                        f"""CREATE DATABASE {a};CREATE DATABASE {b};
                        CREATE TABLE {b}.master_t(id INT PRIMARY KEY);
                        CREATE TABLE {a}.child_t(id INT PRIMARY KEY,v INT,CONSTRAINT head_link FOREIGN KEY(v) REFERENCES {b}.master_t(id));""",
                    )
                q(
                    target,
                    f"""DELETE FROM {a}.child_t;DELETE FROM {b}.master_t;
                    INSERT INTO {b}.master_t VALUES(3);INSERT INTO {a}.child_t VALUES(4,3)""",
                )
                invoke(
                    target, "load", "--dir", da, "--dir", db, "--on-existing", "append"
                )
                if (
                    q(target, f"SELECT id,v FROM {a}.child_t ORDER BY id")
                    != "2\t1\n4\t3"
                ):
                    raise AssertionError("append did not retain parent dependencies")
                q(target, f"DROP TABLE {a}.child_t")
                cleanup(target)
                print(
                    json.dumps(
                        {
                            "source": src,
                            "target": target,
                            "format": "append",
                            "status": "ok",
                        }
                    ),
                    flush=True,
                )
    finally:
        for engine in ports:
            cleanup(engine)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
