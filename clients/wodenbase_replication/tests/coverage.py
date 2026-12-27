"""Offline replication acceptance cases. Use disposable, distinct local servers only."""

import argparse
import hashlib
import json
import os
import secrets
import subprocess as sp
import tempfile
from pathlib import Path

from benchmark import WR

# Each case supplies its own independent SELECT projections. Binary and character
# data use HEX so delimiters, embedded NUL and client output escaping cannot mask
# a difference. Queries have deterministic order even when file loads overlap.
CASES = {
    "partition_detail": (
        """
        CREATE TABLE composite_p(id INT, tenant INT, note VARCHAR(40),PRIMARY KEY(id,tenant))
          PARTITION BY RANGE COLUMNS(id) SUBPARTITION BY HASH(tenant) SUBPARTITIONS 2
          (PARTITION p0 VALUES LESS THAN(10),PARTITION p1 VALUES LESS THAN(MAXVALUE));
        INSERT INTO composite_p VALUES(9,2,'alpha'),(10,3,'beta'),(11,1,'next');
        CREATE TABLE named(id INT,v VARCHAR(12),KEY k(id))
          PARTITION BY RANGE(id) SUBPARTITION BY KEY(v)
          (PARTITION p0 VALUES LESS THAN(10) (SUBPARTITION low,SUBPARTITION high),
           PARTITION p1 VALUES LESS THAN MAXVALUE (SUBPARTITION l2,SUBPARTITION h2));
        INSERT INTO named VALUES(1,'before'),(10,'after');
        CREATE TABLE by_list(g INT,k VARCHAR(20),id INT,PRIMARY KEY(id,g,k))
          PARTITION BY LIST COLUMNS(g,k)
          (PARTITION grp VALUES IN ((1,'apple'),(3,'pear')),
           PARTITION end_p VALUES IN ((2,'a,b')));
        INSERT INTO by_list VALUES(1,'apple',1),(2,'a,b',2),(3,'pear',3);
        CREATE TABLE by_date(d DATE NOT NULL,id INT NOT NULL,PRIMARY KEY(id,d))
          PARTITION BY RANGE(YEAR(d))
          (PARTITION before_2020 VALUES LESS THAN (2020),PARTITION after_2020 VALUES LESS THAN MAXVALUE);
        INSERT INTO by_date VALUES('2019-12-31',1),('2020-01-01',2);
        CREATE TABLE by_hash(id INT PRIMARY KEY,v VARCHAR(20)) PARTITION BY LINEAR HASH(id+1) PARTITIONS 4;
        INSERT INTO by_hash VALUES(1,'one'),(3,'three');
        CREATE TABLE by_key(id INT PRIMARY KEY) PARTITION BY KEY ALGORITHM=1 (id) PARTITIONS 3;
        INSERT INTO by_key VALUES(1),(10),(3);
        CREATE TABLE p_comment(id INT PRIMARY KEY) PARTITION BY RANGE(id)
          (PARTITION pLow VALUES LESS THAN(10) COMMENT 'x,hi',
           PARTITION pHi VALUES LESS THAN MAXVALUE COMMENT 'a''b');
        INSERT INTO p_comment VALUES(1),(2),(10);
        """,
        [
            "SELECT * FROM composite_p PARTITION(p0) ORDER BY id",
            "SELECT * FROM composite_p PARTITION(p1) ORDER BY id",
            "SELECT * FROM named ORDER BY id",
            "SELECT * FROM by_list PARTITION(grp) ORDER BY id",
            "SELECT * FROM by_list PARTITION(end_p) ORDER BY id",
            "SELECT * FROM by_date PARTITION(before_2020) ORDER BY id",
            "SELECT * FROM by_date PARTITION(after_2020) ORDER BY id",
            "SELECT * FROM by_hash ORDER BY id",
            "SELECT * FROM by_key ORDER BY id",
            "SELECT * FROM p_comment ORDER BY id",
            "SELECT TABLE_NAME,PARTITION_NAME,SUBPARTITION_NAME,PARTITION_METHOD,SUBPARTITION_METHOD FROM information_schema.partitions WHERE TABLE_SCHEMA=DATABASE() ORDER BY TABLE_NAME,PARTITION_ORDINAL_POSITION,SUBPARTITION_ORDINAL_POSITION",
        ],
    ),
    "advanced_programs": (
        """
        CREATE TABLE aa(id INT PRIMARY KEY,v VARCHAR(40));
        CREATE TABLE bb(id INT PRIMARY KEY,aid INT);
        INSERT INTO aa VALUES (1,'test'),(2,'Example'),(3,NULL);
        INSERT INTO bb VALUES (9,1),(11,2),(12,2);
        CREATE ALGORITHM=MERGE SQL SECURITY INVOKER VIEW joined_v AS
          SELECT a.id,b.id AS bid,UPPER(a.v) AS val FROM aa a JOIN bb b ON a.id=b.aid WHERE a.id>0;
        CREATE ALGORITHM=MERGE SQL SECURITY INVOKER VIEW filtered_v AS
          SELECT id,v FROM aa WHERE id>0 WITH CASCADED CHECK OPTION;
        CREATE VIEW all_v AS SELECT id FROM aa UNION ALL SELECT aid FROM bb;
        CREATE VIEW counts_v AS SELECT a.id,COUNT(b.id) n FROM aa a LEFT JOIN bb b ON a.id=b.aid GROUP BY a.id;
        CREATE VIEW matching_v AS SELECT id FROM aa WHERE EXISTS (SELECT 1 FROM bb WHERE bb.aid=aa.id);
DELIMITER //
CREATE PROCEDURE body_p(IN i INT,OUT o INT) SQL SECURITY INVOKER
BEGIN SET o=i+2; SELECT CONCAT('x;',o); END//
CREATE FUNCTION body_f(x INT) RETURNS INT DETERMINISTIC
BEGIN IF x IS NULL THEN RETURN -1; END IF; RETURN x+42; END//
CREATE TRIGGER guarded BEFORE INSERT ON aa FOR EACH ROW
BEGIN IF NEW.id=999 THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='blocked'; END IF; SET NEW.v=UPPER(NEW.v); END//
DELIMITER ;
        """,
        [
            "SELECT * FROM joined_v ORDER BY id,bid",
            "SELECT * FROM filtered_v ORDER BY id",
            "SELECT * FROM all_v ORDER BY id",
            "SELECT * FROM counts_v ORDER BY id",
            "SELECT * FROM matching_v ORDER BY id",
            "CALL body_p(3,@answer); SELECT @answer",
            "SELECT body_f(9),body_f(NULL)",
            "SELECT TABLE_NAME,SECURITY_TYPE,CHECK_OPTION FROM information_schema.views WHERE TABLE_SCHEMA=DATABASE() ORDER BY TABLE_NAME",
        ],
    ),
    "counter": (
        """
        CREATE TABLE counter_t(id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY, note VARCHAR(20))
          AUTO_INCREMENT=750 COMMENT='Test, ''a'' (partition by)';
        INSERT INTO counter_t VALUES (4,'first');
        CREATE TABLE empty_counter(id BIGINT NOT NULL AUTO_INCREMENT PRIMARY KEY) AUTO_INCREMENT=1201;
        """,
        [
            "SELECT * FROM counter_t ORDER BY id",
            "SELECT TABLE_NAME,TABLE_COMMENT FROM information_schema.tables WHERE TABLE_SCHEMA=DATABASE() ORDER BY TABLE_NAME",
        ],
    ),
    "float_precision": (
        """
        CREATE TABLE precision_t(id INT PRIMARY KEY,f FLOAT,u FLOAT UNSIGNED,price FLOAT(10,2),d DOUBLE);
        INSERT INTO precision_t VALUES
          (1,3.14159265358979,1.23456789e-6,9.99,1.2345678901234567),
          (2,16777217,16777216,3.05,9007199254740993),
          (3,-1.23456789e-33,1.17549435e-38,12.34,2.2250738585072014e-308),
          (4,-1e-44,1e-42,-1.23,1.234567891113e211),
          (5,3.4028234e38,0.1,-0.25,0.1),
          (6,NULL,NULL,NULL,NULL);
        """,
        [
            "SELECT id,CAST(f AS DOUBLE),CAST(u AS DOUBLE),CAST(price AS DOUBLE),d FROM precision_t ORDER BY id",
            "SELECT id,f+0e0,u+0e0,price+0e0 FROM precision_t ORDER BY id",
        ],
    ),
    "numbers": (
        """
        CREATE TABLE numbers(id INT PRIMARY KEY, a TINYINT, b TINYINT UNSIGNED,
          c SMALLINT, d SMALLINT UNSIGNED, e MEDIUMINT, f MEDIUMINT UNSIGNED,
          g INT, h INT UNSIGNED, i BIGINT, j BIGINT UNSIGNED, k BOOLEAN,
          n DECIMAL(65,30), x FLOAT, y DOUBLE, bit1 BIT, bit9 BIT(9), bit64 BIT(64));
        INSERT INTO numbers VALUES
        (0,-128,0,-32768,0,-8388608,0,-2147483648,0,-9223372036854775808,0,0,
          -99999999999999999999999999999999999.999999999999999999999999999999,
          -3.125e-9,-2.25e100,0,1,0),
        (1,127,255,32767,65535,8388607,16777215,2147483647,4294967295,
          9223372036854775807,18446744073709551615,1,0.000000000000000000000000000001,
          3.4e38,1.2e-120,1,511,18446744073709551615);
        INSERT INTO numbers(id) VALUES (2);
    """,
        [
            "SELECT id,a,b,c,d,e,f,g,h,i,j,k,n,x,y,HEX(bit1),HEX(bit9),HEX(bit64) FROM numbers ORDER BY id"
        ],
    ),
    "legacy_numeric": (
        """
        CREATE TABLE widths(id INT PRIMARY KEY,v INT(9) ZEROFILL,d DECIMAL(12,4) UNSIGNED,
            a FLOAT UNSIGNED,b DOUBLE UNSIGNED);
        INSERT INTO widths VALUES (1,17,901.1100,42.125,31.25),(2,0,0,0,0),(3,NULL,NULL,NULL,NULL);
        """,
        [
            "SELECT id,v,d,a,b FROM widths ORDER BY id",
            "SELECT COLUMN_TYPE FROM information_schema.columns WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='widths' ORDER BY ORDINAL_POSITION",
        ],
    ),
    "temporal": (
        """
        CREATE TABLE times_t(id INT PRIMARY KEY,d DATE,dt DATETIME(6),ts TIMESTAMP(6) NULL,
           t TIME(6),y YEAR);
        INSERT INTO times_t VALUES
        (1,'1000-01-01','1000-01-01 00:00:00','1970-01-01 00:00:01','-838:59:59',1901),
        (2,'9999-12-31','9999-12-31 23:59:59.999999','2038-01-19 03:14:07','838:59:59',2155),
        (3,'2024-02-29','2000-02-29 23:59:59.000001','2024-01-01 00:00:00.123456','-00:00:01.000001',0),
        (4,NULL,NULL,NULL,NULL,NULL),
        (5,'0000-00-00','0000-00-00 00:00:00','0000-00-00 00:00:00','00:00:00',0);
    """,
        ["SELECT * FROM times_t ORDER BY id"],
    ),
    "strings": (
        """
        CREATE TABLE string_t(id INT PRIMARY KEY,c CHAR(20),v VARCHAR(150) COLLATE utf8mb4_bin,
          a TINYTEXT,b TEXT,e MEDIUMTEXT,f LONGTEXT,t ENUM('one','two','x,y'),
          s SET('red','green','blue'),latin VARCHAR(30) CHARACTER SET latin1);
        INSERT INTO string_t VALUES
        (0,'','', '', '', '', '', 'one','',''),
        (1,'中文😀','a,b','NULL','\\\\N',CONCAT('测试',CHAR(0),CHAR(10),CHAR(13)),
          CONCAT(CHAR(34),CHAR(92),CHAR(9),CHAR(26),'𐍈'), 'x,y','red,blue','café'),
        (2,'字','trailing  ', '𝄞','a,b',REPEAT('01234',52000),REPEAT('中文,x',160000),'two','green','Ñ');
        INSERT INTO string_t(id) VALUES(3);
    """,
        [
            "SELECT id,HEX(c),HEX(v),HEX(a),HEX(b),HEX(e),HEX(f),IF(t IS NULL,NULL,HEX(t)),IF(s IS NULL,NULL,HEX(s)),HEX(latin) FROM string_t ORDER BY id"
        ],
    ),
    "binary": (
        """
        CREATE TABLE binary_t(id INT PRIMARY KEY,a BINARY(8),b VARBINARY(100),c TINYBLOB,
          d BLOB,e MEDIUMBLOB,f LONGBLOB);
        INSERT INTO binary_t VALUES(0,X'',X'',X'',X'',X'',X''),
          (1,X'000DFF',X'005C4E802200',X'00FF',X'22FF',REPEAT(X'FA00',50000),REPEAT(X'00FF3080',270000));
        INSERT INTO binary_t(id) VALUES(2);
    """,
        [
            "SELECT id,HEX(a),HEX(b),HEX(c),HEX(d),HEX(e),HEX(f) FROM binary_t ORDER BY id"
        ],
    ),
    "json": (
        """
        CREATE TABLE js(id INT PRIMARY KEY,j JSON);
        INSERT INTO js VALUES(1,'{"z":[true,false,null],"a":{"b":"中文","i":18446744073709551615}}'),
        (2,'null'),(3,NULL),(4,'[1,2.5,"",{},[]]'),(5,'"\\"quoted\\""');
    """.replace(r"\"", r'\\"'),
        ["SELECT id,j FROM js ORDER BY id"],
    ),
    "gis": (
        """
        CREATE TABLE shapes(id INT PRIMARY KEY,p POINT NOT NULL SRID 4326, g GEOMETRY,
          l LINESTRING, a POLYGON, mp MULTIPOINT, ml MULTILINESTRING, ma MULTIPOLYGON,
          gc GEOMETRYCOLLECTION, SPATIAL INDEX sp(p));
        INSERT INTO shapes VALUES(1,ST_GeomFromText('POINT(30 110)',4326),
          ST_GeomFromText('POINT(120 10)'),ST_GeomFromText('LINESTRING(0 0,2 3)'),
          ST_GeomFromText('POLYGON((0 0,2 0,0 2,0 0))'),
          ST_GeomFromText('MULTIPOINT((1 2),(3 4))'),
          ST_GeomFromText('MULTILINESTRING((0 0,1 1),(2 1,2 3))'),
          ST_GeomFromText('MULTIPOLYGON(((0 0,2 0,0 2,0 0)))'),
          ST_GeomFromText('GEOMETRYCOLLECTION(POINT(1 2),LINESTRING(0 0,2 2))'));
        INSERT INTO shapes(id,p,g) VALUES(2,ST_GeomFromText('POINT(-45 80)',4326),
          ST_GeomFromText('POINT(10 20)',4326)),(3,ST_GeomFromText('POINT(0 0)',4326),NULL);
    """,
        [
            "SELECT id,"
            + ",".join(
                f"HEX({x})" for x in ["p", "g", "l", "a", "mp", "ml", "ma", "gc"]
            )
            + " FROM shapes ORDER BY id",
            "SELECT ST_SRID(p),ST_AsText(p) FROM shapes ORDER BY id",
        ],
    ),
    "vector": (
        """
        CREATE TABLE vectors(id INT PRIMARY KEY, a VECTOR(3) NOT NULL, b VECTOR(3,FLOAT16),
          c VECTOR(3,BFLOAT16), d VECTOR(3,INT8), e VECTOR(9,BINARY), f VECTOR);
        INSERT INTO vectors VALUES(1,TO_VECTOR('[1,-2,0.25]'),
          TO_VECTOR('[0.5,-1,2]','FLOAT16'),TO_VECTOR('[1,-0.25,0.125]','BFLOAT16'),
          TO_VECTOR('[-128,0,127]','INT8'),TO_VECTOR('[1,0,0,0,0,1,0,0,1]','BINARY'),TO_VECTOR('[1,0]'));
        INSERT INTO vectors(id,a) VALUES(2,TO_VECTOR('[0,1,0]'));
        CREATE INDEX knn ON vectors(a) USING HNSW;
        CREATE TABLE v_ivf(id INT PRIMARY KEY, v VECTOR(3) NOT NULL);
        INSERT INTO v_ivf SELECT id,a FROM vectors;
        CREATE INDEX ivf ON v_ivf(v) USING IVF WITH(nlist=2,nprobe=1);
    """,
        [
            "SELECT id,"
            + ",".join(f"HEX(VECTOR_TO_BINARY({x}))" for x in "abcdef")
            + " FROM vectors ORDER BY id",
            "SELECT id,HEX(VECTOR_TO_BINARY(v)) FROM v_ivf ORDER BY id",
            "SELECT TABLE_NAME, INDEX_NAME,INDEX_TYPE FROM information_schema.statistics WHERE TABLE_SCHEMA=DATABASE() ORDER BY TABLE_NAME,INDEX_NAME",
        ],
    ),
    "sequence": (
        """
        CREATE SEQUENCE seq START WITH 11 INCREMENT BY 3 CACHE 1;
        CREATE SEQUENCE down_seq INCREMENT BY -2 START WITH -7 CACHE 3;
        CREATE SEQUENCE unused START WITH 83;
        CREATE TABLE own(id BIGINT DEFAULT(nextval('seq')),v INT);
        ALTER SEQUENCE seq OWNED BY own.id;
        INSERT INTO own(v) VALUES(1),(2);
        SELECT NEXTVAL('down_seq');
    """,
        [
            "SELECT * FROM own ORDER BY v",
            "SHOW CREATE SEQUENCE seq",
            "SELECT SEQUENCE_NAME,ALLOCATED_VALUE,IS_CALLED FROM information_schema.WB_SEQUENCES WHERE SEQUENCE_SCHEMA=DATABASE() ORDER BY SEQUENCE_NAME",
        ],
    ),
    "relations": (
        """
        CREATE TABLE tree(id INT PRIMARY KEY, parent INT, CONSTRAINT fk_tree FOREIGN KEY(parent) REFERENCES tree(id));
        CREATE TABLE left_t(id INT PRIMARY KEY,r INT);
        CREATE TABLE right_t(id INT PRIMARY KEY,l INT, CONSTRAINT fk_l FOREIGN KEY(l) REFERENCES left_t(id));
        ALTER TABLE left_t ADD CONSTRAINT fk_r FOREIGN KEY(r) REFERENCES right_t(id);
        INSERT INTO tree VALUES(2,NULL),(1,2);
        INSERT INTO left_t VALUES(1,NULL); INSERT INTO right_t VALUES(2,1); UPDATE left_t SET r=2;
    """,
        [
            "SELECT * FROM tree ORDER BY id",
            "SELECT * FROM left_t",
            "SELECT * FROM right_t",
            (
                "SELECT TABLE_NAME,CONSTRAINT_NAME,COLUMN_NAME,REFERENCED_TABLE_NAME,REFERENCED_COLUMN_NAME "
                "FROM information_schema.key_column_usage WHERE TABLE_SCHEMA=DATABASE() AND REFERENCED_TABLE_NAME IS NOT NULL ORDER BY TABLE_NAME"
            ),
        ],
    ),
    "text_encodings": (
        """
        CREATE TABLE encodings(id INT PRIMARY KEY, x VARCHAR(30) CHARACTER SET gbk,
          small_c VARCHAR(40) CHARACTER SET ascii, t TEXT CHARACTER SET utf8mb3,
          wide VARCHAR(90) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin);
        INSERT INTO encodings VALUES(1,'数据库','abc','中文','世界😀'),(2,'','','',''),(3,NULL,NULL,NULL,NULL);
        """,
        [
            "SELECT id,HEX(x),HEX(small_c),HEX(t),HEX(wide) FROM encodings ORDER BY id",
            "SELECT COLUMN_NAME,CHARACTER_SET_NAME,COLLATION_NAME FROM information_schema.columns WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='encodings' ORDER BY ORDINAL_POSITION",
        ],
    ),
    "options": (
        """
        CREATE TABLE opt(id INT PRIMARY KEY AUTO_INCREMENT, k VARCHAR(10), a INT DEFAULT (2+3),
          ts TIMESTAMP(3) DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3),
          KEY idx_k(k) INVISIBLE) AUTO_INCREMENT=123;
        INSERT INTO opt(id,k) VALUES(1,'a');
        """,
        [
            "SELECT id,k,a,ts FROM opt ORDER BY id",
            "SELECT INDEX_NAME,IS_VISIBLE FROM information_schema.statistics WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='opt' ORDER BY INDEX_NAME",
        ],
    ),
    "partitioning": (
        """
        CREATE TABLE h(id INT PRIMARY KEY,k INT) PARTITION BY HASH(id) PARTITIONS 3;
        CREATE TABLE l(id INT PRIMARY KEY,k INT) PARTITION BY LIST (id)
            (PARTITION l0 VALUES IN(1,3),PARTITION l1 VALUES IN(2,4));
        CREATE TABLE k(id INT PRIMARY KEY,k INT) PARTITION BY KEY(id) PARTITIONS 2;
        INSERT INTO h VALUES(1,42),(2,123),(4,NULL);
        INSERT INTO l SELECT * FROM h;
        INSERT INTO k SELECT * FROM h;
        """,
        [
            "SELECT * FROM h ORDER BY id",
            "SELECT * FROM l PARTITION(l0) ORDER BY id",
            "SELECT * FROM l PARTITION(l1) ORDER BY id",
            "SELECT * FROM k ORDER BY id",
            "SELECT TABLE_NAME,COUNT(*) FROM information_schema.partitions WHERE TABLE_SCHEMA=DATABASE() GROUP BY TABLE_NAME ORDER BY TABLE_NAME",
        ],
    ),
    "attributes": (
        """
        CREATE TABLE attrs(id INT AUTO_INCREMENT PRIMARY KEY,n INT NOT NULL DEFAULT 4,
          name VARCHAR(32) COMMENT 'name,x', hidden INT INVISIBLE,
          doubled INT GENERATED ALWAYS AS (n*2) STORED, plus_one INT AS(n+1) VIRTUAL,
          CONSTRAINT positive CHECK(n>0), UNIQUE KEY uk(name), KEY pref(name(4)),KEY dn(n DESC))
          AUTO_INCREMENT=42 COMMENT='quoted,table';
        INSERT INTO attrs(id,n,name,hidden) VALUES(0,1,'hello',3),(2,7,'世界',NULL);
        INSERT INTO attrs(name) VALUES('auto');
    """,
        [
            "SELECT id,n,HEX(name),hidden,doubled,plus_one FROM attrs ORDER BY id",
            "SELECT TABLE_COMMENT FROM information_schema.tables WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='attrs'",
        ],
    ),
    "indexes": (
        """
        CREATE TABLE docs(id INT PRIMARY KEY, title VARCHAR(120), body TEXT,
          FULLTEXT INDEX txt(body), INDEX lower_name ((LOWER(title))));
        INSERT INTO docs VALUES(1,'Title','storage replication'),(2,'Index','index test');
        CREATE TABLE pt(id INT PRIMARY KEY, a INT) PARTITION BY RANGE(id)(
           PARTITION p0 VALUES LESS THAN(10),PARTITION p1 VALUES LESS THAN MAXVALUE);
        INSERT INTO pt VALUES(1,2),(11,3);
    """,
        [
            "SELECT * FROM docs ORDER BY id",
            "SELECT id FROM docs WHERE MATCH(body) AGAINST('storage')",
            "SELECT * FROM pt PARTITION(p0)",
            "SELECT * FROM pt PARTITION(p1)",
        ],
    ),
    "programs": (
        """
        CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES(1,4);
        CREATE FUNCTION twice(x INT) RETURNS INT DETERMINISTIC RETURN x*2;
        CREATE PROCEDURE read_t() READS SQL DATA SELECT n FROM t ORDER BY id;
        CREATE VIEW z_view AS SELECT id,twice(n) AS n FROM t;
        CREATE VIEW a_view AS SELECT * FROM z_view;
        CREATE TRIGGER tr1 BEFORE INSERT ON t FOR EACH ROW SET NEW.n=NEW.n+1;
        CREATE TRIGGER tr2 BEFORE INSERT ON t FOR EACH ROW FOLLOWS tr1 SET NEW.n=NEW.n*2;
        CREATE EVENT tick ON SCHEDULE EVERY 1 DAY DISABLE DO INSERT INTO t VALUES(99,1);
    """,
        [
            "SELECT * FROM a_view ORDER BY id",
            "CALL read_t()",
            "SELECT TRIGGER_NAME,ACTION_ORDER FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA=DATABASE() ORDER BY ACTION_ORDER",
            "SELECT EVENT_NAME,STATUS FROM information_schema.EVENTS WHERE EVENT_SCHEMA=DATABASE()",
        ],
    ),
}


def run(mysql, wb, root, cases, tool):
    if mysql == wb:
        raise ValueError("two distinct local servers required")
    ports = {"mysql": mysql, "wb": wb}
    passwords = {x: os.environ.get("WR_" + x.upper() + "_PASSWORD", "") for x in ports}
    db = "wr_coverage_" + secrets.token_hex(6)

    def sql(engine, statement, use=True):
        prefix = f"USE {db}; " if use else ""
        cmd = [
            os.environ.get("MYSQL", "mysql"),
            "--no-defaults",
            "-h127.0.0.1",
            f"-P{ports[engine]}",
            "-uroot",
            "-BN",
            "--default-character-set=utf8mb4",
            "-e",
            "SET time_zone='+00:00'; SET sql_mode='STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO'; "
            + prefix
            + statement,
        ]
        p = sp.run(
            cmd,
            check=False,
            env=dict(os.environ, MYSQL_PWD=passwords[engine]),
            capture_output=True,
            timeout=90,
        )
        if p.returncode:
            raise RuntimeError(p.stderr.decode(errors="replace")[:600])
        return p.stdout

    def invoke(engine, op, path, *args):
        cmd = [
            tool,
            op,
            "-P",
            str(ports[engine]),
            "--dir",
            path,
            "--threads",
            "4",
            *args,
        ]
        p = sp.run(
            cmd,
            check=False,
            env=dict(os.environ, WB_REPLICATION_PASSWORD=passwords[engine]),
            capture_output=True,
            text=True,
            timeout=150,
        )
        if p.returncode:
            raise RuntimeError(op + " " + p.stderr[-850:])

    def expect_failure(engine, op, path, marker):
        try:
            invoke(engine, op, path)
        except RuntimeError as err:
            if marker not in str(err):
                raise
        else:
            raise AssertionError("expected " + marker)

    def signatures(engine, queries):
        values = []
        for statement in queries:
            raw = sql(engine, statement)
            if statement.startswith("SELECT id,j FROM js"):
                raw = sql(engine, statement.replace("id,j", "id,HEX(j)"))
                rows = [line.split(b"\t") for line in raw.splitlines()]
                raw = json.dumps(
                    [
                        (
                            k.decode(),
                            v == b"NULL",
                            None
                            if v == b"NULL"
                            else json.loads(bytes.fromhex(v.decode())),
                        )
                        for k, v in rows
                    ],
                    sort_keys=True,
                ).encode()
            values.append(hashlib.sha256(raw).hexdigest())
        return values

    def drop(engine):
        sql(engine, f"DROP DATABASE IF EXISTS {db}", False)

    for engine in ports:
        if sql(
            engine,
            f"SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME='{db}'",
            False,
        ):
            raise RuntimeError("fixture exists")
    failed = 0

    def record(fields, error=None):
        nonlocal failed
        if error:
            failed += 1
        print(
            json.dumps(
                dict(
                    zip(("case", "source", "target", "format"), fields),
                    status="fail" if error else "ok",
                    error=str(error) if error else None,
                )
            ),
            flush=True,
        )

    for case in cases:
        fixture, queries = CASES[case]
        for source in ["wb"] if case in ("sequence", "vector") else ports:
            files = {}
            try:
                sql(source, f"CREATE DATABASE {db} CHARACTER SET utf8mb4", False)
                sql(source, fixture)
                expected = signatures(source, queries)
                for fmt in ("csv", "sql", "parquet"):
                    path = root / f"{case}-{source}-{fmt}"
                    try:
                        invoke(
                            source,
                            "dump",
                            path,
                            "-D",
                            db,
                            "--users",
                            "none",
                            "--format",
                            fmt,
                            "--chunk-rows",
                            "2",
                        )
                        files[fmt] = path
                    except RuntimeError as e:
                        record([case, source, "dump", fmt], e)
            except RuntimeError as e:
                record([case, source, "fixture", "setup"], e)
            finally:
                drop(source)
            for target in ports:
                for fmt, path in [
                    *files.items(),
                    *([("fallback", files["csv"])] if "csv" in files else []),
                ]:
                    try:
                        if case in ("sequence", "vector") and target == "mysql":
                            try:
                                invoke(target, "load", path)
                            except RuntimeError as err:
                                if "requires Wodenbase" not in str(err) or sql(
                                    target, f"SHOW DATABASES LIKE '{db}'", False
                                ):
                                    raise
                            else:
                                raise AssertionError(
                                    "expected native object preflight refusal"
                                )
                            record([case, source, "reject-mysql", fmt])
                            continue
                        invoke(
                            target,
                            "load",
                            path,
                            *(["--no-local-infile"] if fmt == "fallback" else []),
                        )
                        invoke(target, "verify", path)
                        actual = signatures(target, queries)
                        if actual != expected:
                            raise AssertionError(
                                f"independent query mismatch {[q for q, a, b in zip(queries, actual, expected) if a != b]}"
                            )
                        if case == "float_precision":
                            # Both values below render as 16777200 through the
                            # default FLOAT projection. The digest must differ.
                            original = sql(
                                target, "SELECT f FROM precision_t WHERE id=2"
                            )
                            sql(target, "UPDATE precision_t SET f=16777200 WHERE id=2")
                            if (
                                sql(target, "SELECT f FROM precision_t WHERE id=2")
                                != original
                            ):
                                raise AssertionError(
                                    "fixture should have colliding display values"
                                )
                            expect_failure(target, "verify", path, "content mismatch")
                        if case == "counter":
                            for mode in ("fresh", "truncate"):
                                if mode == "truncate":
                                    invoke(
                                        target,
                                        "load",
                                        path,
                                        "--on-existing",
                                        "truncate",
                                    )
                                for table, expected_id in [
                                    ("counter_t", 750),
                                    ("empty_counter", 1201),
                                ]:
                                    actual_id = sql(
                                        target,
                                        f"INSERT INTO {table}(id) VALUES(NULL); SELECT MAX(id) FROM {table}",
                                    ).strip()
                                    if actual_id != str(expected_id).encode():
                                        raise AssertionError(
                                            f"{table} {mode} generated {actual_id!r}"
                                        )
                            invoke(target, "load", path, "--on-existing", "truncate")
                            sql(target, "ALTER TABLE counter_t AUTO_INCREMENT=915")
                            expect_failure(
                                target,
                                "verify",
                                path,
                                "AUTO_INCREMENT counter mismatch",
                            )
                        if case == "advanced_programs":
                            if (
                                sql(
                                    target,
                                    "INSERT INTO aa VALUES(4,'valid');SELECT v FROM aa WHERE id=4",
                                ).strip()
                                != b"VALID"
                            ):
                                raise AssertionError(
                                    "compound trigger body did not run"
                                )
                            for invalid, marker in [
                                ("INSERT INTO aa VALUES(999,'invalid')", "blocked"),
                                ("INSERT INTO filtered_v VALUES(-2,'invalid')", "1369"),
                            ]:
                                try:
                                    sql(target, invalid)
                                except RuntimeError as err:
                                    if marker not in str(err):
                                        raise
                                else:
                                    raise AssertionError(f"expected rejection {marker}")
                        if case == "partition_detail":
                            sql(target, "ALTER TABLE by_hash REMOVE PARTITIONING")
                            # Removing a partition deliberately changes the metadata
                            # projection. Check the original rows independently.
                            before_truncate = signatures(target, queries)
                            if (
                                before_truncate[:-1] != expected[:-1]
                                or before_truncate[-1] == expected[-1]
                            ):
                                raise AssertionError(
                                    "partition removal changed data or left metadata unchanged"
                                )
                            expect_failure(
                                target, "verify", path, "partition definition mismatch"
                            )
                            try:
                                invoke(
                                    target, "load", path, "--on-existing", "truncate"
                                )
                            except RuntimeError as err:
                                if "partition definition mismatch" not in str(err):
                                    raise
                            else:
                                raise AssertionError(
                                    "truncate allowed incompatible partitioning"
                                )
                            if signatures(target, queries) != before_truncate:
                                raise AssertionError(
                                    "preflight failure changed existing data"
                                )
                        if case == "sequence":
                            counters = sql(
                                target,
                                "SELECT NEXTVAL('seq'),NEXTVAL('down_seq'),NEXTVAL('unused')",
                            ).strip()
                            if counters != b"17\t-13\t83":
                                raise AssertionError(
                                    f"bad next sequence values {counters!r}"
                                )
                        if (
                            case == "programs"
                            and sql(
                                target,
                                "INSERT INTO t VALUES(2,10); SELECT n FROM t WHERE id=2",
                            ).strip()
                            != b"22"
                        ):
                            raise AssertionError("trigger effects differ")
                        if case == "programs":
                            sql(target, "DELETE FROM t WHERE id=2; DROP VIEW a_view")
                            expect_failure(
                                target, "verify", path, "missing or mismatched VIEW"
                            )
                        if case == "options" and (
                            sql(
                                target,
                                "INSERT INTO opt(k) VALUES('b'); SELECT id,a FROM opt WHERE k='b'",
                            ).strip()
                            != b"123\t5"
                        ):
                            raise AssertionError(
                                "next AUTO_INCREMENT or default expression changed"
                            )
                        if case == "attributes":
                            try:
                                sql(target, "INSERT INTO attrs(n) VALUES(-1)")
                            except RuntimeError as err:
                                if "3819" not in str(err):
                                    raise
                            else:
                                raise AssertionError("missing CHECK enforcement")
                            sql(target, "ALTER TABLE attrs MODIFY name VARCHAR(43)")
                            expect_failure(
                                target, "verify", path, "writable column mismatch"
                            )
                        if case == "relations":
                            invoke(target, "load", path, "--on-existing", "skip")
                            invoke(target, "load", path, "--on-existing", "drop")
                            if signatures(target, queries) != expected:
                                raise AssertionError("cycle reload changed constraints")

                            try:
                                sql(target, "INSERT INTO tree VALUES(7,99999)")
                            except RuntimeError as err:
                                if "1452" not in str(err):
                                    raise
                            else:
                                raise AssertionError("missing FK enforcement")
                            sql(target, "ALTER TABLE tree DROP FOREIGN KEY fk_tree")
                            expect_failure(
                                target,
                                "verify",
                                path,
                                "foreign key dependency mismatch",
                            )
                        record([case, source, target, fmt])
                    except (AssertionError, RuntimeError) as e:
                        record([case, source, target, fmt], e)
                    finally:
                        drop(target)
    if failed:
        raise SystemExit(f"{failed} failed checks")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mysql", type=int, required=True)
    parser.add_argument("--wb", type=int, required=True)
    parser.add_argument("--tool", type=Path, default=WR)
    parser.add_argument("cases", nargs="*")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as d:
        run(
            args.mysql, args.wb, Path(d), args.cases or list(CASES), args.tool.resolve()
        )
