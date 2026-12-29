"""JSON transfer modes on disposable MySQL and Wodenbase instances."""
import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile

from benchmark import WR, sql


def check(mysql, wb, root):
    assert mysql != wb
    db = "wr_modes_" + secrets.token_hex(6)
    src = os.getenv("WR_MYSQL_PASSWORD", "")
    dst = os.getenv("WR_WB_PASSWORD", "")
    env = dict(os.environ, WB_REPLICATION_SOURCE_PASSWORD=src,
               WB_REPLICATION_TARGET_PASSWORD=dst)

    def run(op, *args, status=0):
        live = op in ("copy", "diff", "repair")
        source = live or op == "dump"
        flags = ["-P", str(mysql if source else wb)]
        if live:
            flags.extend(["--target-port", str(wb)])
        if source:
            flags.extend(["-D", db])
        result = subprocess.run([WR, op, *flags, *args], capture_output=True, text=True,
                                timeout=90, env=dict(env, WB_REPLICATION_PASSWORD=src if source else dst))
        assert result.returncode == status, (op, result.stderr, result.stdout[:500])
        return result

    def target(stmt):
        return sql(wb, dst, stmt)

    assert not sql(mysql, src, f"SHOW DATABASES LIKE '{db}'")
    assert not target(f"SHOW DATABASES LIKE '{db}'")
    try:
        sql(mysql, src, f"""CREATE DATABASE {db}; USE {db};
            CREATE TABLE docs(id INT PRIMARY KEY, j JSON, n DECIMAL(26,6));
            INSERT INTO docs VALUES
              (1,JSON_OBJECT('d',DATE '2020-02-29'),12345678901234567890.123456),
              (2,NULL,NULL),(3,'null',NULL),(4,'[1,2,true,"中文"]',NULL),
              (5,JSON_ARRAY(CONCAT('a,b',CHAR(34,92,10 USING utf8mb4))),NULL);""")
        values = f"SELECT id,j IS NULL,j,n FROM {db}.docs ORDER BY id"
        scalar = f"SELECT JSON_TYPE(JSON_EXTRACT(j,'$.d')) FROM {db}.docs WHERE id=1"
        expected = sql(mysql, src, values)
        for options in [[], ["--json-mode", "text", "--no-local-infile"], ["--json-mode", "typed"]]:
            run("copy", *options)
            assert target(values) == expected
            assert target(scalar) == ("DATE" if "typed" in options else "STRING")
            run("diff")
            if not options:
                result = run("diff", "--json-mode", "typed", status=2)
                assert json.loads(result.stdout)["summary"]["modified"] == 1
                run("repair", "--json-mode", "typed")
                assert target(scalar) == "DATE"
                target(f"UPDATE {db}.docs SET j='[]' WHERE id=1")
                run("repair")
                assert target(scalar) == "STRING"
                assert target(values) == expected
            target(f"DROP DATABASE {db}")
        for fmt in ("csv", "parquet", "sql"):
            path = root / fmt
            run("dump", "--dir", path, "--format", fmt, "--users", "none")
            manifest = json.loads((path / "manifest.json").read_text())
            assert manifest["json_mode"] == "text"
            assert "json_paths" not in manifest["tables"][0]
            assert "json_checksum" not in manifest["tables"][0]
            err = run("load", "--dir", path, "--json-mode", "typed", status=1)
            assert "conflicts with the dump manifest" in err.stderr
            assert not target(f"SHOW DATABASES LIKE '{db}'")
            run("load", "--dir", path)
            run("verify", "--dir", path, "--json-mode", "text")
            assert target(values) == expected and target(scalar) == "STRING"
            target(f"DROP DATABASE {db}")

        path = root / "legacy"
        run("dump", "--dir", path, "--users", "none", "--json-mode", "typed")
        file = path / "manifest.json"
        manifest = json.loads(file.read_text())
        file.write_text(json.dumps(dict(manifest, json_mode="text")))
        err = run("load", "--dir", path, status=1)
        assert "unexpected typed JSON metadata" in err.stderr
        assert not target(f"SHOW DATABASES LIKE '{db}'")
        assert manifest.pop("json_mode") == "typed"
        file.write_text(json.dumps(manifest))
        run("load", "--dir", path)
        run("verify", "--dir", path)
        assert target(scalar) == "DATE"
        print("JSON text, typed, live repair, three file formats and legacy v3 OK")
    finally:
        sql(mysql, src, f"DROP DATABASE IF EXISTS {db}")
        target(f"DROP DATABASE IF EXISTS {db}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        check(args.mysql, args.wb, Path(tmp))
