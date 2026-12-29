#!/usr/bin/env python3
"""Cross-process sysvar regressions. Requires PyMySQL and cryptography.

Run with a built server:
    python3 scripts/test_dynamic_config.py --binary target/debug/wodenbase
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
from pathlib import Path
import tempfile

import pymysql

from test_release_wal_audit_20261207 import Cluster, available_port


def start(cluster, **options):
    cluster.launch(
        1, WB_LOG_BIN=options.pop("WB_LOG_BIN", 0), WB_MEMORY_TARGET="768M", WB_TOKIO_WORKERS=2,
        WB_DISK_RECOVERY_RESERVE_BYTES=2097152, **options,
    )


def restart(cluster, **options):
    cluster.stop(1)
    assert cluster.nodes[1].returncode == 0
    start(cluster, **options)


def check_values(cluster, expected):
    actual = {row["Variable_name"]: row["Value"]
              for row in cluster.query(1, "SHOW GLOBAL VARIABLES")}
    for name, value in expected.items():
        assert actual[name] == str(value), (name, actual[name], value)


def binlog(cluster):
    options = dict(WB_LOG_BIN=1, WB_SYNC_BINLOG=2, WB_BINLOG_ROTATE_BYTES=1048576,
                   WB_LOG_REPLICA_UPDATES=1)
    start(cluster, **options)
    initial = dict(sync_binlog=2, max_binlog_size=1048576, log_replica_updates="ON",
                   rpl_semi_sync_source_enabled="OFF", rpl_semi_sync_source_timeout=10000,
                   rpl_semi_sync_source_wait_for_replica_count=1,
                   rpl_semi_sync_source_wait_no_replica="ON")
    check_values(cluster, initial)
    persisted = dict(sync_binlog=7, max_binlog_size=4096, log_replica_updates="OFF",
                     rpl_semi_sync_source_enabled="ON", rpl_semi_sync_source_timeout=15,
                     rpl_semi_sync_source_wait_for_replica_count=3,
                     rpl_semi_sync_source_wait_no_replica="OFF")
    for name, value in persisted.items():
        cluster.query(1, f"SET PERSIST {name}={value}")
    check_values(cluster, persisted)
    cluster.query(1, "SET PERSIST_ONLY sync_binlog=3")
    check_values(cluster, persisted)
    persisted["sync_binlog"] = 3
    restart(cluster, **options)
    check_values(cluster, persisted)
    # Also exercise the live writer's rotation threshold, not just SHOW.
    cluster.query(1, "CREATE TABLE rotation_test(id INT PRIMARY KEY, v VARBINARY(2048))")
    for i in range(6):
        cluster.query(1, f"INSERT INTO rotation_test VALUES({i},REPEAT('x', 1800))")
    assert len(cluster.query(1, "SHOW BINARY LOGS")) > 1
    # Preserve the overrides even on an intermediate start without a writer.
    restart(cluster, WB_LOG_BIN=0)
    check_values(cluster, persisted)
    cluster.query(1, "RESET PERSIST")
    restart(cluster, **options)
    check_values(cluster, initial)


def semi_sync_aliases(cluster):
    start(cluster, WB_LOG_BIN=1)
    aliases = [
        ("source_enabled", "master_enabled", "OFF", "ON"),
        ("source_timeout", "master_timeout", 12, 56),
        ("source_wait_for_replica_count", "master_wait_for_slave_count", 2, 3),
        ("source_wait_no_replica", "master_wait_no_slave", "ON", "OFF"),
        ("replica_enabled", "slave_enabled", "OFF", "ON"),
    ]
    expected = {}
    for current, legacy, first, last in aliases:
        key = "rpl_semi_sync_" + current
        cluster.query(1, f"SET PERSIST {key}={first}")
        cluster.query(1, f"SET PERSIST rpl_semi_sync_{legacy}={last}")
        expected[key] = last
    check_values(cluster, expected)
    restart(cluster, WB_LOG_BIN=1)
    check_values(cluster, expected)
    for current, legacy, _, last in aliases:
        check_values(cluster, {"rpl_semi_sync_" + legacy: last})
    rejected(lambda sql: cluster.query(1, sql),
             "SET PERSIST rpl_semi_sync_source_wait_for_replica_count=-1", 1231)
    cluster.query(1, "SET PERSIST_ONLY rpl_semi_sync_master_wait_for_slave_count=0")
    check_values(cluster, expected)
    expected["rpl_semi_sync_source_wait_for_replica_count"] = 1
    stored = cluster.query(1, "SELECT VARIABLE_NAME, VARIABLE_VALUE "
                              "FROM performance_schema.persisted_variables")
    assert {r["VARIABLE_NAME"]: r["VARIABLE_VALUE"] for r in stored} == {
        k: str(v) for k, v in expected.items()
    }, stored
    cluster.query(1, "RESET PERSIST rpl_semi_sync_master_timeout")
    restart(cluster, WB_LOG_BIN=1)
    expected["rpl_semi_sync_source_timeout"] = 10000
    check_values(cluster, expected)


def rejected(run, sql, code):
    try:
        run(sql)
    except pymysql.MySQLError as exc:
        # Older PyMySQL releases decode extension errors as signed shorts.
        assert exc.args[0] % 65536 == code, (sql, exc)
    else:
        raise AssertionError(f"unexpected success: {sql}")


def limits(cluster):
    start(cluster, WB_CHECKPOINT_INTERVAL_MS=10000, WB_UNDO_MEM_SOFT_LIMIT=65536)
    check_values(cluster, dict(wb_checkpoint_interval_ms=10000, wb_undo_mem_soft_limit=65536))
    values = dict(
        wb_checkpoint_interval_ms=0, wb_undo_mem_soft_limit=1048576,
        wb_session_result_limit_bytes=8388608, wb_session_temp_table_limit=3,
        wb_session_temp_storage_limit_bytes=10485760, wb_session_temp_undo_limit_bytes=32768,
        wb_http_max_calls_per_statement=9, wb_http_max_header_bytes=2048,
        wb_http_max_request_bytes=4096, wb_http_max_response_bytes=8192,
        wb_rest_max_timeout_ms=500000, wb_rest_default_timeout_ms=400000,
        wb_rest_max_json_response_bytes=4096, wb_mcp_max_result_rows=5,
        wb_mcp_max_result_bytes=8192, wb_repl_base_backup_drain_ms=0,
    )
    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name, value in values.items():
            rejected(cur.execute, f"SET SESSION {name}={value}", 1229)
            cur.execute(f"SET PERSIST {name.removeprefix('wb_')}={value}")
        for name, bad in dict(
            wb_checkpoint_interval_ms=-1, wb_undo_mem_soft_limit=-1,
            wb_session_result_limit_bytes=-1, wb_session_temp_table_limit=-1,
            wb_http_max_calls_per_statement=1000001, wb_http_max_header_bytes=0,
            wb_http_max_request_bytes=67108865, wb_http_max_response_bytes=0,
            wb_rest_max_timeout_ms=399999, wb_rest_default_timeout_ms=500001,
            wb_rest_max_json_response_bytes=1023, wb_mcp_max_result_rows=0,
            wb_mcp_max_result_bytes=8191, wb_repl_base_backup_drain_ms=3600001,
        ).items():
            rejected(cur.execute, f"SET GLOBAL {name}={bad}", 1231)
        rejected(cur.execute, "SET PERSIST_ONLY wb_rest_max_timeout_ms=100", 1231)
        rejected(cur.execute, "RESET PERSIST rest_max_timeout_ms", 4159)
        rejected(cur.execute, "SET GLOBAL rest_default_timeout_ms=200, "
                              "GLOBAL wb_rest_max_timeout_ms=20", 1231)
        check_values(cluster, values)
        cur.execute("SET PERSIST_ONLY wb_rest_default_timeout_ms=100")
        cur.execute("SET PERSIST_ONLY wb_rest_max_timeout_ms=200")
        check_values(cluster, values)
        cur.execute("SET PERSIST_ONLY wb_rest_max_timeout_ms=500000")
        cur.execute("SET PERSIST_ONLY wb_rest_default_timeout_ms=400000")
        cur.execute("SELECT METRIC_NAME,METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS "
                    "WHERE METRIC_NAME IN ('checkpoint_interval_ms','undo_mem_soft_limit_bytes')")
        assert {r["METRIC_NAME"]: int(r["METRIC_VALUE"]) for r in cur.fetchall()} == {
            "checkpoint_interval_ms": 0, "undo_mem_soft_limit_bytes": 1048576}
        cur.execute("CREATE USER 'limited'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        rejected(cur.execute, "SET GLOBAL wb_checkpoint_interval_ms=1", 1227)
    restart(cluster)
    check_values(cluster, values)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        cur.execute("SET PERSIST_ONLY wb_rest_default_timeout_ms=100")
        cur.execute("SET PERSIST_ONLY wb_rest_max_timeout_ms=200")
        cur.execute("SET GLOBAL wb_checkpoint_interval_ms=DEFAULT")
        cur.execute("SET GLOBAL wb_session_temp_table_limit=DEFAULT")
        check_values(cluster, dict(wb_checkpoint_interval_ms=60000, wb_session_temp_table_limit=1024))
    restart(cluster)
    values.update(wb_rest_default_timeout_ms=100, wb_rest_max_timeout_ms=200)
    check_values(cluster, values)


def sessions(cluster):
    start(cluster)
    with cluster.connect(1) as old, old.cursor() as cur:
        cur.execute("SET GLOBAL wb_session_temp_table_limit=1")
        cur.execute("CREATE TEMPORARY TABLE a(id INT)")
        cur.execute("CREATE TEMPORARY TABLE b(id INT)")
        with cluster.connect(1) as new, new.cursor() as c:
            c.execute("CREATE TEMPORARY TABLE a(id INT)")
            rejected(c.execute, "CREATE TEMPORARY TABLE b(id INT)", 1114)
        cur.execute("SET GLOBAL wb_session_temp_storage_limit_bytes=1")
        with cluster.connect(1) as new, new.cursor() as c:
            rejected(c.execute, "CREATE TEMPORARY TABLE a(id INT)", 1114)
        cur.execute("SET GLOBAL wb_session_temp_storage_limit_bytes=0")
        cur.execute("SET GLOBAL wb_session_temp_undo_limit_bytes=1")
        with cluster.connect(1) as new, new.cursor() as c:
            c.execute("CREATE TEMPORARY TABLE a(id INT)")
            c.execute("BEGIN")
            rejected(c.execute, "INSERT INTO a VALUES (1)", 1114)
            c.execute("ROLLBACK")
        cur.execute("SET GLOBAL wb_session_result_limit_bytes=1")
        rejected(cur.execute, "SELECT REPEAT('q', 4096)", 1037)
        cur.execute("SET GLOBAL wb_session_result_limit_bytes=0")
        cur.execute("SELECT REPEAT('q', 4096)")


def services(cluster):
    port = available_port()
    start(cluster, WB_REST_ENABLED="ON", WB_MCP_ENABLED="ON", WB_REST_PORT=port,
          WB_REST_TLS_MODE="disabled")
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        cur.execute("CREATE API KEY 'limits'")
        token = list(cur.fetchone().values())[6]

    def call(sql, mcp=False, **opts):
        data = {"sql": sql, **opts}
        headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
        if mcp:
            headers.update({"accept": "application/json, text/event-stream",
                            "mcp-protocol-version": "2026-07-28",
                            "mcp-method": "tools/call", "mcp-name": "execute_sql"})
            data = {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "execute_sql", "arguments": data, "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": {"name": "limits-test", "version": "1"},
                    "io.modelcontextprotocol/clientCapabilities": {}}}}
        with closing(HTTPConnection("127.0.0.1", port, timeout=10)) as client:
            client.request("POST", "/mcp" if mcp else "/api/v1/sql", json.dumps(data), headers)
            resp = client.getresponse()
            body = resp.read().decode()
            if resp.getheader("Content-Type", "").startswith("text/event-stream"):
                body = next(line[5:] for line in body.splitlines() if line.startswith("data:") and '"result"' in line)
            value = json.loads(body)
            return value["result"]["structuredContent"] if mcp else value

    cluster.query(1, "SET GLOBAL wb_rest_default_timeout_ms=100")
    cluster.query(1, "SET GLOBAL wb_rest_max_timeout_ms=500")
    for mcp in [False, True]:
        assert call("SELECT 1", mcp, timeout_ms=501)["error"]
        assert call("SELECT SLEEP(1)", mcp)["error"]
        assert call("SELECT 1", mcp)["results"]
    cluster.query(1, "SET GLOBAL wb_rest_max_json_response_bytes=1024")
    assert call("SELECT REPEAT('x',4096)")["error"]["code"] == "RESULT_TOO_LARGE"
    cluster.query(1, "SET GLOBAL wb_mcp_max_result_rows=1")
    assert call("SELECT 1 UNION ALL SELECT 2", True)["error"]["code"] == "RESULT_TOO_LARGE"
    cluster.query(1, "SET GLOBAL wb_mcp_max_result_bytes=8192")
    assert call("SELECT REPEAT('x',10000)", True)["error"]["code"] == "RESULT_TOO_LARGE"


def outbound(cluster):
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", "8")
            self.end_headers()
            self.wfile.write(b"response")

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        origin = f"http://127.0.0.1:{server.server_port}"
        policy = cluster.root / "http.json"
        policy.write_text(json.dumps({"version": 1, "egress": {
            "allowed_origins": [origin], "allow_plaintext_origins": [origin],
            "private_destinations": ["127.0.0.1/32"],
        }}))
        start(cluster, WB_HTTP_LOCAL_CONFIG=policy)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            url = origin + "/"
            get = f"HTTP_GET('{url}')"
            with cluster.connect(1) as conn, conn.cursor() as c:
                c.execute(f"SELECT {get}")
                c.execute("SET GLOBAL wb_http_max_calls_per_statement=1")
                rejected(c.execute, f"SELECT {get}, {get}", 50104)
                c.execute("SET GLOBAL wb_http_max_request_bytes=1")
                rejected(c.execute, f"SELECT HTTP_POST('{url}','hello')", 50104)
                c.execute("SET GLOBAL wb_http_max_response_bytes=1")
                rejected(c.execute, f"SELECT {get}", 50104)
                c.execute("SET GLOBAL wb_http_max_response_bytes=DEFAULT")
                c.execute("SET GLOBAL wb_http_max_header_bytes=1")
                rejected(c.execute, f"SELECT HTTP_POST('{url}','x')", 50104)
        finally:
            server.shutdown()
            worker.join()


def native_backup(cluster):
    start(cluster, WB_ROLE="master", WB_REPL_BASE_BACKUP_DRAIN_MS=60000)
    cluster.query(1, "CREATE TABLE drain_t(id INT PRIMARY KEY)")
    cluster.query(1, "SET GLOBAL wb_repl_base_backup_drain_ms=0")
    with ThreadPoolExecutor(max_workers=1) as pool, cluster.connect(1) as conn, conn.cursor() as cur:
        cur.execute("BEGIN")
        cur.execute("INSERT INTO drain_t VALUES (1)")
        replica = pool.submit(cluster.launch, 2, WB_ROLE="replica",
                              WB_REPL_MASTER_HOST="127.0.0.1", WB_REPL_MASTER_PORT=cluster.ports[1][1],
                              WB_MEMORY_TARGET="768M", WB_TOKIO_WORKERS=2)
        try:
            cluster.until(lambda: any("drain timed out after 0ms" in log.read_text()
                                      for log in cluster.root.glob("node-*.log")), timeout=8)
            cluster.query(1, "SET GLOBAL wb_repl_base_backup_drain_ms=3000")
        finally:
            cur.execute("COMMIT")
        replica.result(timeout=30)
        cluster.caught_up(1, 2)
        assert cluster.query(2, "SELECT id FROM drain_t") == [{"id": 1}]


def file_cache(cluster):
    # Check the option-file overlay without an environment variable. Use
    # the Cluster port and data directory so the same client helpers apply.
    import os
    import subprocess
    path = cluster.root / "file-cache.cnf"
    path.write_text("[wodenbase]\nbuffer_pool_file_cache_max=7\n")
    path.chmod(0o600)
    env = {k: v for k, v in os.environ.items() if not k.startswith("WB_")}
    with (cluster.root / "node-1.log").open("ab") as log:
        cluster.nodes[1] = subprocess.Popen([
            cluster.binary, "--config", str(path), "--host", "127.0.0.1",
            "--port", str(cluster.ports[1][0]), "--data-dir", str(cluster.root / "1"),
        ], env=dict(env, WB_TOKIO_WORKERS="2", WB_MEMORY_TARGET="768M"), stdout=log, stderr=log)
    cluster.until(lambda: cluster.query(1, "SELECT 1"))

    def metrics():
        return {r["METRIC_NAME"]: int(r["METRIC_VALUE"]) for r in cluster.query(
            1, "SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS "
               "WHERE METRIC_NAME LIKE 'buffer_pool_file_cache_%'")}

    assert metrics()["buffer_pool_file_cache_max"] == 7
    cluster.query(1, "SET GLOBAL buffer_pool_file_cache_max=0")
    assert metrics()["buffer_pool_file_cache_effective_max"] == 0
    cluster.query(1, "SET PERSIST wb_buffer_pool_file_cache_max=2")
    restart(cluster, WB_BUFFER_POOL_FILE_CACHE_MAX=4)
    values = metrics()
    assert values["buffer_pool_file_cache_max"] == 2
    assert values["buffer_pool_file_cache_effective_max"] == 2
    assert values["buffer_pool_file_cache_excess"] == max(0, values["buffer_pool_file_cache_entries"] - 2)


def workload(cluster):
    high, normal = "wb_workload_high_cost_limit", "wb_workload_normal_cost_limit"
    start(cluster)

    def check(h, n):
        check_values(cluster, {high: h, normal: n})

    with cluster.connect(1) as conn, conn.cursor() as cur:
        for value in ["-1", "'NaN'", "'Infinity'", "10000"]:
            rejected(cur.execute, f"SET GLOBAL {high}={value}", 1231)
        check(100, 10000)
        # Both values cross the old pair. Only the final pair is a constraint.
        cur.execute("SET PERSIST workload_high_cost_limit=20000, PERSIST workload_normal_cost_limit=30000")
        check(20000, 30000)
        rejected(cur.execute, f"SET PERSIST {high}=99, PERSIST {normal}=99", 1231)
        rejected(cur.execute, f"RESET PERSIST {normal}", 4159)
        check(20000, 30000)
    restart(cluster)
    check(20000, 30000)
    cluster.query(1, f"SET PERSIST_ONLY {normal}=2, PERSIST_ONLY {high}=1.25")
    check(20000, 30000)
    restart(cluster)
    check(1.25, 2)
    cluster.query(1, f"SET GLOBAL {high}=DEFAULT, GLOBAL {normal}=DEFAULT")
    check(100, 10000)
    rejected(lambda q: cluster.query(1, q), f"SET PERSIST {high}=3", 1231)
    check(100, 10000)
    cluster.query(1, "RESET PERSIST")
    restart(cluster)
    check(100, 10000)


def diagnostics(cluster):
    start(cluster, WB_SLOW_SQL_MS=60000)
    log = cluster.root / "node-1.log"
    cluster.query(1, "SET GLOBAL slow_sql_ms=0")
    cluster.query(1, "SELECT SLEEP(0.02) AS diagnostic_marker")
    cluster.query(1, "SET GLOBAL slow_sql_ms=60000")
    cluster.query(1, "SELECT SLEEP(0.02) AS quiet_marker")
    lines = [line for line in log.read_text().splitlines() if "[slow-sql]" in line]
    assert any("diagnostic_marker" in line and "threshold_ms=0 " in line for line in lines), lines
    assert not any("quiet_marker" in line for line in lines), lines
    cluster.query(1, "SET PERSIST wb_slow_sql_ms=42")
    cluster.query(1, "SET PERSIST backup_freeze_budget_ms=2510")
    restart(cluster, WB_SLOW_SQL_MS=60000)
    check_values(cluster, dict(wb_slow_sql_ms=42, long_query_time=60,
                               wb_backup_freeze_budget_ms=2510))
    assert "Slow SQL threshold: 42ms" in log.read_text()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    for test in [binlog, semi_sync_aliases, limits, sessions, services, outbound, native_backup, diagnostics, file_cache, workload]:
        with tempfile.TemporaryDirectory() as tmp:
            cluster = Cluster(args.binary, Path(tmp))
            try:
                test(cluster)
                print(test.__name__, "passed")
            finally:
                cluster.close()


if __name__ == "__main__":
    main()
