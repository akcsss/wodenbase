"""Compare JSON internal scalar types and values, including nested data."""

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
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    db = "wr_json_" + secrets.token_hex(6)

    def q(e, stmt):
        return sql(ports[e], passwords[e], stmt)

    def cmd(e, op, path, *args, error=None):
        r = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "4", "--dir", path, *args],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=150,
            check=False,
        )
        if error:
            assert r.returncode and error in r.stderr, (error, r.stderr[-1600:])
        elif r.returncode:
            raise RuntimeError(r.stderr[-1600:])

    def drop(e):
        q(e, f"DROP DATABASE IF EXISTS {db}")

    precise = "12345678901234567890123456789012345.123456789012345678901234567890"
    seed = f"""CREATE DATABASE {db}; USE {db};
        SET SESSION time_zone='+00:00';
        CREATE TABLE docs(id INT PRIMARY KEY, j JSON, k JSON);
        CREATE TABLE source_t(ts TIMESTAMP(6) NULL,raw_data VARBINARY(30),fixed_data BINARY(3),mask BIT(13),payload BLOB,tb TINYBLOB,mb MEDIUMBLOB,lb LONGBLOB);
        INSERT INTO source_t VALUES('2021-03-04 12:30:00.123456',X'61FF00',X'0041FF',b'1101101101101',X'FA00FF',X'31',X'32',X'33');
        INSERT INTO docs VALUES
          (1,CAST(DATE '2020-02-29' AS JSON),CAST(CAST(7 AS UNSIGNED) AS JSON)),
          (2,JSON_QUOTE('2020-02-29'),'7'),
          (3,CAST(CAST('{precise}' AS DECIMAL(65,30)) AS JSON),CAST(CAST(-42 AS DECIMAL(5,0)) AS JSON)),
          (4,JSON_OBJECT('day',DATE '2020-02-29','a.b',JSON_ARRAY(CAST('2.7500' AS DECIMAL(6,4)),CAST('-12:30:45.100001' AS TIME(6)))),CAST(TIMESTAMP '2012-12-12 00:00:00.123456' AS JSON)),
          (5,'null',NULL),(6,NULL,'null'),
          (7,'[-0.0,1e21,5e-324,1.0000000000000002,18446744073709551615,-9223372036854775808]','1.7976931348623157e308'),
          (8,JSON_ARRAY(CAST(2.75 AS DECIMAL(6,2)),1,'x',NULL,true),JSON_QUOTE('base64:type15:Yf8A')),
          (9,JSON_OBJECT('中文',JSON_ARRAY(DATE '2020-02-29','2020-02-29','😀')),JSON_QUOTE('12:30:45.100001')),
          (10,JSON_OBJECT('day','2020-02-29','a.b',JSON_ARRAY(2.75e0,'-12:30:45.100001')),JSON_QUOTE('2012-12-12 00:00:00.123456'));
        INSERT INTO docs SELECT 11, JSON_OBJECT('ts',ts,'raw',raw_data,'mask',mask,'payload',payload,'fixed',fixed_data), JSON_ARRAY(ts,mask) FROM source_t;
        INSERT INTO docs SELECT 12,JSON_ARRAY(tb,mb,lb),JSON_OBJECT('plain','base64:type249:MQ==') FROM source_t;
        DROP TABLE source_t;
        CREATE TABLE generated_t(id INT PRIMARY KEY,d DATE,j JSON AS (JSON_OBJECT('when',d)) STORED);
        INSERT INTO generated_t(id,d) VALUES(1,'2020-02-29');
        CREATE TABLE bags(j JSON);
        INSERT INTO bags VALUES (CAST(CAST(7 AS UNSIGNED) AS JSON)),('7'),('7'),(NULL),('null');
    """
    select = f"""USE {db}; SET SESSION time_zone='+00:00';
      SELECT id,j,JSON_TYPE(j),k,JSON_TYPE(k) FROM docs ORDER BY id;
      SELECT id,JSON_TYPE(JSON_EXTRACT(j,'$.day')),JSON_TYPE(JSON_EXTRACT(j,'$."a.b"[0]')),JSON_TYPE(JSON_EXTRACT(j,'$."a.b"[1]')) FROM docs WHERE id IN (4,10) ORDER BY id;
      SELECT JSON_TYPE(JSON_EXTRACT(j,'$.ts')),JSON_TYPE(JSON_EXTRACT(j,'$.raw')),JSON_TYPE(JSON_EXTRACT(j,'$.mask')),JSON_TYPE(JSON_EXTRACT(j,'$.payload')),JSON_TYPE(JSON_EXTRACT(j,'$.fixed')) FROM docs WHERE id=11;
      SELECT JSON_TYPE(JSON_EXTRACT(j,'$."中文"[0]')),JSON_TYPE(JSON_EXTRACT(j,'$."中文"[1]')) FROM docs WHERE id=9;
      SELECT JSON_EXTRACT(j,'$.when'),JSON_TYPE(JSON_EXTRACT(j,'$.when')) FROM generated_t;
      SELECT JSON_TYPE(j),COUNT(*) FROM bags GROUP BY JSON_TYPE(j) ORDER BY JSON_TYPE(j);
    """

    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
        )
    try:
        for src in ports:
            q(src, seed)
            expected = q(src, select)
            assert '"2020-02-29"\tDATE' in expected
            assert precise + "\tDECIMAL" in expected, expected
            assert (
                "4\tDATE\tDECIMAL\tTIME" in expected
                and "10\tSTRING\tDOUBLE\tSTRING" in expected
            ), expected
            assert "TIMESTAMP\tBLOB\tBIT\tBLOB\tBLOB" in expected, expected
            for token in [
                "base64:type249:MQ==",
                "base64:type250:Mg==",
                "base64:type251:Mw==",
            ]:
                assert token in expected, expected
            dumps = {}
            for fmt in ("csv", "parquet", "sql"):
                path = root / (src + "-" + fmt)
                cmd(src, "dump", path, "--json-mode", "typed", "-D", db, "--format", fmt, "--users", "none")
                manifest = json.loads((path / "manifest.json").read_text())
                t = next(t for t in manifest["tables"] if t["name"] == "docs")
                assert set(t["json_paths"]) == {"j", "k"} and t["json_checksum"]
                cmd(src, "verify", path)
                dumps[fmt] = path
            dumps["fallback"] = dumps["csv"]
            drop(src)
            for dst in ports:
                for fmt, path in dumps.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", path, *opts)
                    actual = q(dst, select)
                    assert actual == expected, (expected, actual)
                    cmd(dst, "verify", path)
                    # Keep the displayed text identical but change the native type.
                    q(
                        dst,
                        f"USE {db};UPDATE docs SET j=JSON_QUOTE('2020-02-29') WHERE id=1",
                    )
                    cmd(dst, "verify", path, error="content mismatch")
                    # MySQL can skip an update from unsigned 7 to signed 7
                    # because the numbers compare equal. Force a real change.
                    q(
                        dst,
                        f"USE {db};UPDATE docs SET j=CAST(DATE '2020-02-29' AS JSON), k=NULL WHERE id=1;"
                        "UPDATE docs SET k='7' WHERE id=1",
                    )
                    assert q(dst, f"SELECT JSON_TYPE(k) FROM {db}.docs WHERE id=1") == "INTEGER"
                    cmd(dst, "verify", path, error="content mismatch")
                    # Changing a nested DATE to the same text must also be detected.
                    q(
                        dst,
                        f"USE {db};UPDATE docs SET k=NULL WHERE id=1;"
                        "UPDATE docs SET k=CAST(CAST(7 AS UNSIGNED) AS JSON) WHERE id=1;"
                        "UPDATE docs SET j=JSON_REPLACE(j,'$.day','2020-02-29') WHERE id=4",
                    )
                    assert q(dst, f"SELECT JSON_TYPE(k) FROM {db}.docs WHERE id=1") == "UNSIGNED INTEGER"
                    cmd(dst, "verify", path, error="content mismatch")
                    manifest_path = path / "manifest.json"
                    original = manifest_path.read_bytes()
                    try:
                        altered = json.loads(original)
                        next(t for t in altered["tables"] if t["name"] == "docs")[
                            "json_paths"
                        ]["j"].clear()
                        manifest_path.write_text(json.dumps(altered))
                        cmd(
                            dst,
                            "load",
                            path,
                            "--on-existing",
                            "drop",
                            error="JSON path checksum mismatch",
                        )
                        assert (
                            q(
                                dst,
                                f"SELECT JSON_TYPE(JSON_EXTRACT(j,'$.day')) FROM {db}.docs WHERE id=4",
                            )
                            == "STRING"
                        )
                    finally:
                        manifest_path.write_bytes(original)
                    cmd(dst, "load", path, "--on-existing", "drop", *opts)
                    assert q(dst, select) == expected
                    cmd(dst, "verify", path)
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
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--mysql", type=int, required=True)
    p.add_argument("--wb", type=int, required=True)
    args = p.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
