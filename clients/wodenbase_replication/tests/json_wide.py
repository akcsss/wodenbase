"""Wide JSON paths, dense typed values, and duplicate rows without keys."""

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
        raise ValueError("use two different disposable databases")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    db = "wr_wide_" + secrets.token_hex(6)

    def q(e, statement):
        return sql(ports[e], passwords[e], statement)

    def cmd(e, op, path, *args, error=None):
        p = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--dir", path, "--threads", "4", *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )
        if error:
            assert p.returncode and error in p.stderr, (error, p.stderr[-1600:])
        elif p.returncode:
            raise RuntimeError(p.stderr[-1600:])

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {db}")

    large = json.dumps(list(range(4097)), separators=(",", ":"))
    medium = json.dumps(list(range(129)), separators=(",", ":"))
    records = ",".join(f"({i},'2024-04-03 11:12:13.{i:06}')" for i in range(137))
    seed = f"""CREATE DATABASE {db};
        USE {db};
        SET SESSION time_zone='+00:00';
        CREATE TABLE wide(id INT PRIMARY KEY, j JSON, k JSON, ordinary JSON);
        INSERT INTO wide VALUES
          (1,JSON_REPLACE('{large}','$[4096]',CAST(4096.00 AS DECIMAL(20,2))),
            JSON_OBJECT('key.with.dot',JSON_ARRAY(CAST(7 AS UNSIGNED),DATE '2020-02-29',true,NULL,'中文')),'7'),
          (2,NULL,'null','null'),(3,'null',NULL,NULL),(4,'true','{{}}','false'),
          (5,JSON_OBJECT('d',JSON_ARRAY('2020-02-29',DATE '2020-02-29')), '{medium}', '7'),
          (6,'[]',JSON_OBJECT('a',JSON_ARRAY('x',JSON_OBJECT('b',CAST(-9 AS DECIMAL(3,0))))),CAST(CAST(7 AS UNSIGNED) AS JSON));
        CREATE TABLE helper(mask BIT(16),ts TIMESTAMP(6));
        INSERT INTO helper VALUES {records};
        INSERT INTO wide SELECT 7, JSON_ARRAYAGG(JSON_ARRAY(mask,ts)), JSON_ARRAYAGG(JSON_ARRAY(ts,mask)), '7' FROM helper;
        DROP TABLE helper;
        CREATE TABLE dup(j JSON);
        INSERT INTO dup VALUES ('{medium}'), (JSON_ARRAY(CAST(7 AS UNSIGNED))), ('[7]'), ('[7]'), ('null'), (NULL);
    """
    check = f"""USE {db};
        SELECT id,JSON_TYPE(j),JSON_TYPE(k),JSON_TYPE(ordinary) FROM wide ORDER BY id;
        SELECT JSON_LENGTH(j),JSON_TYPE(JSON_EXTRACT(j,'$[4096]')),JSON_EXTRACT(j,'$[4096]'),JSON_TYPE(JSON_EXTRACT(k,'$."key.with.dot"[0]')),JSON_TYPE(JSON_EXTRACT(k,'$."key.with.dot"[1]')) FROM wide WHERE id=1;
        SELECT JSON_TYPE(JSON_EXTRACT(j,'$.d[0]')),JSON_TYPE(JSON_EXTRACT(j,'$.d[1]')) FROM wide WHERE id=5;
        SELECT JSON_TYPE(JSON_EXTRACT(k,'$.a[1].b')) FROM wide WHERE id=6;
        SELECT JSON_LENGTH(j),JSON_TYPE(JSON_EXTRACT(j,'$[136][0]')),JSON_TYPE(JSON_EXTRACT(j,'$[136][1]')),JSON_TYPE(JSON_EXTRACT(k,'$[136][0]')),JSON_TYPE(JSON_EXTRACT(k,'$[136][1]')) FROM wide WHERE id=7;
        SELECT JSON_TYPE(JSON_EXTRACT(j,'$[0]')) AS ty,COUNT(*) FROM dup WHERE JSON_TYPE(j)='ARRAY' AND JSON_LENGTH(j)=1 GROUP BY ty ORDER BY ty;
    """
    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
        )
    try:
        for src in ports:
            q(src, seed)
            expected = q(src, check)
            assert "4097\tDECIMAL\t4096.00\tUNSIGNED INTEGER\tDATE" in expected, (
                expected
            )
            assert (
                "STRING\tDATE\nDECIMAL\n137\tBIT\tTIMESTAMP\tTIMESTAMP\tBIT" in expected
            ), expected
            assert "INTEGER\t2\nUNSIGNED INTEGER\t1" in expected, expected
            dumps = {}
            for fmt in ("csv", "parquet", "sql"):
                path = root / f"{src}-{fmt}"
                cmd(src, "dump", path, "--json-mode", "typed", "-D", db, "--format", fmt, "--users", "none")
                manifest = json.loads((path / "manifest.json").read_text())
                plans = {t["name"]: t["json_paths"] for t in manifest["tables"]}
                assert plans["wide"] == {
                    "j": "per_row",
                    "k": "per_row",
                    "ordinary": ["$"],
                }, plans
                assert plans["dup"] == {"j": "per_row"}
                cmd(src, "verify", path)
                dumps[fmt] = path
            dumps["fallback"] = dumps["csv"]
            drop(src)
            for dst in ports:
                for fmt, path in dumps.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", path, *opts)
                    assert q(dst, check) == expected
                    cmd(dst, "verify", path)
                    # All three rows still display [7], but lose one native unsigned tag.
                    q(
                        dst,
                        f"DELETE FROM {db}.dup WHERE JSON_LENGTH(j)=1 AND JSON_TYPE(j)='ARRAY' AND JSON_TYPE(JSON_EXTRACT(j,'$[0]'))='UNSIGNED INTEGER'; INSERT INTO {db}.dup VALUES('[7]')",
                    )
                    assert (
                        q(
                            dst,
                            f"SELECT COUNT(*) FROM {db}.dup;SELECT COUNT(*) FROM {db}.dup WHERE JSON_LENGTH(j)=1 AND JSON_TYPE(j)='ARRAY' AND JSON_TYPE(JSON_EXTRACT(j,'$[0]'))='INTEGER'",
                        )
                        == "6\n3"
                    )
                    cmd(dst, "verify", path, error="content mismatch")
                    mpath = path / "manifest.json"
                    original = mpath.read_bytes()
                    try:
                        modified = json.loads(original)
                        next(x for x in modified["tables"] if x["name"] == "wide")[
                            "json_paths"
                        ]["j"] = []
                        mpath.write_text(json.dumps(modified))
                        cmd(
                            dst,
                            "load",
                            path,
                            "--on-existing",
                            "drop",
                            error="JSON path checksum mismatch",
                        )
                        assert q(dst, f"SELECT COUNT(*) FROM {db}.wide") == "7"
                    finally:
                        mpath.write_bytes(original)
                    cmd(dst, "load", path, "--on-existing", "drop", *opts)
                    cmd(dst, "verify", path)
                    assert q(dst, check) == expected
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
