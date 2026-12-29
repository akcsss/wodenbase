-- Wodenbase 96e001a2 与 MySQL 8.0.46 的只读对照。
-- 使用 utf8mb4 和默认反斜线转义。按语句执行，允许单条报错后继续。
-- ERR 后是错误码，斜线分隔多行。结果为实测记录，包含有意保留的差异。
-- 对照命令可使用 mysql --default-character-set=utf8mb4 --force --batch --raw < docs/json-audit.sql

-- 对象比较与键顺序
-- Q01   Wodenbase  0    MySQL  1
SELECT CAST('{"aa":1}' AS JSON) < CAST('{"b":1}' AS JSON);

-- Q02   Wodenbase  ["b", "aa"]    MySQL  ["b", "aa"]
SELECT JSON_KEYS('{"aa":1,"b":1}');

-- Q03   Wodenbase  空结果集    MySQL  1 / 3
SELECT id FROM (
  SELECT 1 AS id, CAST('{"aa":1}' AS JSON) AS j
  UNION ALL SELECT 2, CAST('{"b":1}' AS JSON)
  UNION ALL SELECT 3, CAST('{"aa":2}' AS JSON)
  UNION ALL SELECT 4, CAST('{"b":2}' AS JSON)
) d WHERE j < CAST('{"b":1}' AS JSON) ORDER BY id;

-- JSON_VALUE 默认值与诊断
-- Q04   Wodenbase  ERR1690    MySQL  1
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING JSON DEFAULT '2' ON EMPTY);

-- Q05   Wodenbase  ERR1690    MySQL  BOOLEAN
SELECT JSON_TYPE(JSON_VALUE('{}','$.k' RETURNING JSON DEFAULT 'true' ON EMPTY));

-- Q06   Wodenbase  ERR1690    MySQL  {"fallback": 1}
SELECT JSON_VALUE('[1,2]','$[*]' RETURNING JSON DEFAULT '{"fallback":1}' ON ERROR);

-- Q07   Wodenbase  ERR1690    MySQL  ERR3141
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING JSON DEFAULT 'bad' ON EMPTY);

-- Q08   Wodenbase  ERR1690    MySQL  ERR1292
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING SIGNED DEFAULT 'oops' ON EMPTY);

-- Q09   Wodenbase  ERR1690    MySQL  ERR1690
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING CHAR(1) DEFAULT 'xx' ON EMPTY);

-- JSON_TABLE 转换与 EXISTS PATH
-- Q10   Wodenbase  7 / 7 / 7 / -1    MySQL  -1 / 7 / 7 / -1
SELECT * FROM JSON_TABLE('["7 "," 7","7","7.0"]','$[*]'
  COLUMNS(v INT PATH '$' DEFAULT '-1' ON ERROR)) AS jt;

-- Q11   Wodenbase  -1    MySQL  -1
SELECT JSON_VALUE('"7 "','$' RETURNING SIGNED DEFAULT -1 ON ERROR);

-- Q12   Wodenbase  7 / 7 / 7 / 7    MySQL  -1 / 7 / 7 / 7
SELECT * FROM JSON_TABLE('["7 "," 7","7","7.0"]','$[*]'
  COLUMNS(v DOUBLE PATH '$' DEFAULT '-1' ON ERROR)) AS jt;

-- Q13   Wodenbase  42 / -128 / 0 / 0 / 126 / 42    MySQL  -128 / -128 / 0 / 0 / 126 / 42
SELECT * FROM JSON_TABLE('[-128.5,-127.5,-0.5,0.5,126.5,127.5]','$[*]'
  COLUMNS(v TINYINT PATH '$' DEFAULT '42' ON ERROR)) AS jt;

-- Q14   Wodenbase  42 / 0 / 0 / 254 / 42    MySQL  0 / 0 / 0 / 254 / 42
SELECT * FROM JSON_TABLE('[-0.5,-0.4,0.5,254.5,255.5]','$[*]'
  COLUMNS(v TINYINT UNSIGNED PATH '$' DEFAULT '42' ON ERROR)) AS jt;

-- Q15   Wodenbase  1 / 0    MySQL  2001 / 0000
SELECT * FROM JSON_TABLE('[{"x":1},{}]','$[*]'
  COLUMNS(v YEAR EXISTS PATH '$.x')) AS jt;

-- Q16   Wodenbase  1 / 0    MySQL  ERR3140
SELECT * FROM JSON_TABLE('[{"x":1},{}]','$[*]'
  COLUMNS(v JSON EXISTS PATH '$.x')) AS jt;

-- 高精度 Schema 枚举
-- Q17   Wodenbase  ERR1235    MySQL  1
SELECT JSON_SCHEMA_VALID('{"enum":[{"multipleOf":2,"n":18446744073709551616}]}','{"multipleOf":2,"n":18446744073709551616}');

-- Q18   Wodenbase  ERR1235    MySQL  {"valid": true}
SELECT JSON_SCHEMA_VALIDATION_REPORT('{"enum":[{"multipleOf":2,"n":18446744073709551616}]}','{"multipleOf":2,"n":18446744073709551616}');

-- Q19   Wodenbase  1    MySQL  1
SELECT JSON_SCHEMA_VALID('{"enum":[{"multipleOf":2,"n":17}]}','{"multipleOf":2,"n":17}');

-- JSON_SEARCH 相对路径与去重
-- Q20   Wodenbase  "$[1].a"    MySQL  "$[last].a"
SELECT JSON_SEARCH('[{"a":"x"},{"a":"y"}]','one','y',NULL,'$[last]');

-- Q21   Wodenbase  "$[1]"    MySQL  ["$[last]", "$[1]"]
SELECT JSON_SEARCH('["a","b"]','all','b',NULL,'$[last]','$[1]');

-- Q22   Wodenbase  1    MySQL  2
SELECT JSON_LENGTH(JSON_SEARCH('["a","b"]','all','b',NULL,'$[last]','$[1]'));

-- 成员名转义与 Unicode
-- Q23   Wodenbase  ERR3143    MySQL  1
SELECT JSON_EXTRACT('{"k":1}','$.\\u006b');

-- Q24   Wodenbase  1    MySQL  1
SELECT JSON_EXTRACT('{"k":1}','$."\\u006b"');

-- Q25   Wodenbase  "$.\"café\""    MySQL  "$.café"
SELECT JSON_SEARCH('{"café":"x"}','one','x');

-- 返回类型语法
-- Q26   Wodenbase  ERR1064    MySQL  1
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING CHAR(10) CHARACTER SET utf8mb4);

-- Q27   Wodenbase  ERR1064    MySQL  1
SELECT JSON_VALUE('{"a":1}','$.a' RETURNING CHAR(10) BINARY);

-- 文档校对
-- Q28   Wodenbase  [1, 2]    MySQL  [1, 2]
SELECT JSON_VALUE('{"a":[1,2]}','$.a');

-- Q29   Wodenbase  2    MySQL  2
SELECT JSON_LENGTH('[1,2]','$[*]');

-- 实际取用的非法默认值
-- Q30   Wodenbase  ERR3666    MySQL  ERR1067
SELECT * FROM JSON_TABLE('[{}]','$[*]'
  COLUMNS(x INT PATH '$.x' DEFAULT '[]' ON EMPTY)) AS j;

-- 兼容性文档中保留的差异
-- Q31   Wodenbase  空结果集    MySQL  ERR3141
SELECT * FROM JSON_TABLE('[]','$[*]'
  COLUMNS(x INT PATH '$.x' DEFAULT 'bad' ON EMPTY)) AS j;

-- Q32   Wodenbase  DECIMAL    MySQL  DOUBLE
SELECT JSON_TYPE('18446744073709551616');
