"""Text code points, original octets and incompatible encoding preflight."""

import argparse
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from benchmark import WR, sql

SAMPLES = {
    "armscii8": "ԱԲ",
    "ascii": "Aa",
    "big5": "中文",
    "binary": "Az",
    "cp1250": "Łč",
    "cp1251": "Яя",
    "cp1256": "عرب",
    "cp1257": "ĀŽ",
    "cp850": "Äé",
    "cp852": "Łč",
    "cp866": "Жя",
    "cp932": "日本語",
    "dec8": "ÆÅ",
    "eucjpms": "日本語",
    "euckr": "한글",
    "gb18030": "中😀",
    "gb2312": "中文",
    "gbk": "中文",
    "geostd8": "აბ",
    "greek": "Ωα",
    "hebrew": "אב",
    "hp8": "Äö",
    "keybcs2": "Čž",
    "koi8r": "Жя",
    "koi8u": "Жя",
    "latin1": "é€",
    "latin2": "Łč",
    "latin5": "şğ",
    "latin7": "ĀŽ",
    "macce": "Łč",
    "macroman": "Äé",
    "sjis": "日本語",
    "swe7": "Åä",
    "tis620": "ไทย",
    "ucs2": "中文",
    "ujis": "日本語",
    "utf16": "文😀",
    "utf16le": "文😀",
    "utf32": "文😀",
    "utf8mb3": "中文",
    "utf8mb4": "中😀",
}


def run(mysql, wb, root):
    assert mysql != wb
    ports = {"mysql": mysql, "wb": wb}
    passwords = {e: os.getenv("WR_" + e.upper() + "_PASSWORD", "") for e in ports}
    db = "wr_enc_" + secrets.token_hex(6)

    def q(e, s):
        return sql(ports[e], passwords[e], s)

    def clean(e):
        q(e, f"DROP DATABASE IF EXISTS {db}")

    def cmd(e, op, path, *opts, error=None):
        r = subprocess.run(
            [WR, op, "-P", str(ports[e]), "--threads", "4", "--dir", path, *opts],
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[e]),
            capture_output=True,
            text=True,
            timeout=90,
            check=False,
        )
        if error:
            assert r.returncode and error in r.stderr, (error, r.stderr[-1500:])
        elif r.returncode:
            raise RuntimeError(r.stderr[-1800:])

    private = [
        f"{lead:02X}{trail:02X}"
        for lead in range(0xF0, 0xFA)
        for trail in range(0x40, 0xFD)
        if trail != 0x7F
    ]
    assert len(private) == 1880
    private_rows = ",".join(f"({i},X'{code}')" for i, code in enumerate(private))
    private_result = "\n".join(
        f"{i}\t{code}\t{chr(0xE000 + i).encode().hex().upper()}"
        for i, code in enumerate(private)
    )
    cols = ",".join(f"c_{s} VARCHAR(32) CHARACTER SET {s}" for s in SAMPLES)
    values = ",".join(f"'{value}'" for value in SAMPLES.values())
    blanks = ",".join("''" for _ in SAMPLES)
    seed = f"""CREATE DATABASE {db}; USE {db}; SET NAMES utf8mb4;
      SET SESSION sql_mode='STRICT_ALL_TABLES';
      CREATE TABLE chars(id INT PRIMARY KEY,{cols});
      CREATE TABLE private_block(id INT PRIMARY KEY, v VARCHAR(4) CHARACTER SET cp932);
      INSERT INTO private_block VALUES {private_rows};
      INSERT INTO chars VALUES(1,{values}),(2,{blanks});
      INSERT INTO chars(id) VALUES(3);
      CREATE TABLE notes(id INT PRIMARY KEY, a CHAR(15) CHARACTER SET cp932,
          b TINYTEXT CHARACTER SET gbk, c TEXT CHARACTER SET latin1,
          d MEDIUMTEXT CHARACTER SET utf16le,e LONGTEXT CHARACTER SET utf32,
          payload VARBINARY(32), t JSON);
      INSERT INTO notes VALUES
        (1,'日本語','中文',CONCAT('café',CHAR(0),CHAR(10),'€'),'中文😀','列😀',X'00FA225C0D',JSON_OBJECT('d',DATE '2024-02-29')),
        (2,'', '', '', '', '',X'','null'),
        (3,NULL,NULL,NULL,NULL,NULL,NULL,NULL),
        (4,'A,B','a,b','x,y',REPEAT('💧,',1000),'quote"',X'0102','[true,1]');
      CREATE TABLE derived(id INT PRIMARY KEY,src VARCHAR(30) CHARACTER SET gbk,
          stored_x VARCHAR(30) CHARACTER SET gbk GENERATED ALWAYS AS (src) STORED,
          v VARCHAR(40) CHARACTER SET gbk GENERATED ALWAYS AS (src) VIRTUAL);
      INSERT INTO derived(id,src) VALUES(1,'测试'),(2,''),(3,NULL);
    """
    fields = ",".join(f"HEX(c_{s})" for s in SAMPLES)
    check = f"""USE {db};SET NAMES utf8mb4;
        SELECT {fields} FROM chars ORDER BY id;
        SELECT id,HEX(a),HEX(b),HEX(c),HEX(d),HEX(e),HEX(payload),JSON_TYPE(JSON_EXTRACT(t,'$.d')) FROM notes ORDER BY id;
        SELECT id,HEX(src),HEX(stored_x),HEX(v) FROM derived ORDER BY id;
        SELECT id,HEX(v),HEX(CONVERT(v USING utf8mb4)) FROM private_block ORDER BY id;"""
    for e in ports:
        assert not q(
            e,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
        )
        available = set(
            q(
                e, "SELECT CHARACTER_SET_NAME FROM information_schema.character_sets"
            ).splitlines()
        )
        assert available == set(SAMPLES), available.symmetric_difference(SAMPLES)
    try:
        for src in ports:
            q(src, seed)
            expected = q(src, check)
            assert expected.endswith(private_result), src
            assert len(expected.splitlines()[0].split("\t")) == 41
            assert q(src, f"SELECT * FROM {db}.chars WHERE id=1").split("\t")[
                1:
            ] == list(SAMPLES.values())
            dirs = {}
            for fmt in ("csv", "parquet", "sql"):
                path = root / (src + "-" + fmt)
                cmd(src, "dump", path, "--json-mode", "typed", "-D", db, "--format", fmt, "--users", "none")
                meta = json.loads((path / "manifest.json").read_text())
                assert meta["text_checksum"]
                columns = next(t for t in meta["tables"] if t["name"] == "chars")[
                    "columns"
                ]
                assert {
                    col.get("charset") for col in columns[1:] if not col["binary"]
                } == set(SAMPLES) - {"binary"}
                cmd(src, "verify", path)
                dirs[fmt] = path
            dirs["fallback"] = dirs["csv"]
            clean(src)
            for dst in ports:
                for fmt, path in dirs.items():
                    opts = ["--no-local-infile"] if fmt == "fallback" else []
                    cmd(dst, "load", path, *opts)
                    assert q(dst, check) == expected, (src, dst, fmt)
                    assert q(dst, f"SELECT * FROM {db}.chars WHERE id=1").split("\t")[
                        1:
                    ] == list(SAMPLES.values())
                    cmd(dst, "verify", path)
                    q(dst, f"UPDATE {db}.chars SET id=71 WHERE id=1")
                    mpath = path / "manifest.json"
                    original = mpath.read_bytes()
                    try:
                        changed = json.loads(original)
                        fields = next(
                            x for x in changed["tables"] if x["name"] == "chars"
                        )["columns"]
                        next(x for x in fields if x["name"] == "c_cp932")["charset"] = (
                            "utf8mb4"
                        )
                        mpath.write_text(json.dumps(changed))
                        cmd(
                            dst,
                            "load",
                            path,
                            "--on-existing",
                            "drop",
                            error="text encoding metadata checksum mismatch",
                        )
                        assert q(dst, f"SELECT id FROM {db}.chars WHERE id=71") == "71"
                    finally:
                        mpath.write_bytes(original)
                    cmd(dst, "load", path, "--on-existing", "drop", *opts)
                    assert q(dst, check) == expected
                    cmd(dst, "verify", path)
                    clean(dst)
                    print(
                        json.dumps(
                            {
                                "source": src,
                                "target": dst,
                                "format": fmt,
                                "charsets": len(SAMPLES),
                                "private_codes": len(private),
                                "status": "ok",
                            }
                        ),
                        flush=True,
                    )
    finally:
        for e in ports:
            clean(e)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(args.mysql, args.wb, Path(tmp))
