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


def replication_aliases(cluster):
    start(cluster, WB_LOG_BIN=1, WB_SKIP_REPLICA_START=1)
    check_values(cluster, {"skip_slave_start": "ON", "skip_replica_start": "ON"})
    cluster.query(1, "CREATE USER 'alias_client'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="alias_client", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in ("log_slave_updates", "log_replica_updates", "slave_exec_mode",
                     "replica_exec_mode", "sync_source_info", "sync_master_info",
                     "source_verify_checksum", "master_verify_checksum"):
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1227)

    # The session snapshot that another thread reads must refresh both names.
    with cluster.connect(1) as conn, conn.cursor() as cur:
        cur.execute("SELECT CONNECTION_ID() AS id")
        thread = cur.fetchone()["id"]
        cur.execute("SET SESSION max_insert_delayed_threads=0")
        for name in ("max_insert_delayed_threads", "max_delayed_threads"):
            sql = ("SELECT VARIABLE_VALUE FROM performance_schema.variables_by_thread "
                   f"WHERE THREAD_ID={thread} AND VARIABLE_NAME='{name}'")
            cur.execute(sql)
            assert cur.fetchone()["VARIABLE_VALUE"] == "0", name
            assert cluster.query(1, sql)[0]["VARIABLE_VALUE"] == "0", name

    expected = {}
    for old, new, first, last in [
        ("slave_exec_mode", "replica_exec_mode", "IDEMPOTENT", "STRICT"),
        ("log_replica_updates", "log_slave_updates", "ON", "OFF"),
        ("master_verify_checksum", "source_verify_checksum", "OFF", "ON"),
        ("sync_source_info", "sync_master_info", "1", "123"),
        ("slave_net_timeout", "replica_net_timeout", "75", "87"),
        ("rpl_stop_slave_timeout", "rpl_stop_replica_timeout", "111", "121"),
        ("slave_transaction_retries", "replica_transaction_retries", "10", "11"),
        ("max_delayed_threads", "max_insert_delayed_threads", "20", "19"),
    ]:
        cluster.query(1, f"SET PERSIST {old}='{first}'")
        cluster.query(1, f"SET PERSIST {new}='{last}'")
        expected.update({old: last, new: last})
    check_values(cluster, expected)
    cluster.query(1, "SET PERSIST_ONLY slave_net_timeout=95")
    check_values(cluster, expected)
    restart(cluster, WB_LOG_BIN=1)
    expected.update(slave_net_timeout="95", replica_net_timeout="95")
    check_values(cluster, expected)
    overrides = cluster.query(1, "SELECT VARIABLE_NAME FROM performance_schema.persisted_variables")
    assert {row["VARIABLE_NAME"] for row in overrides} == {
        "replica_exec_mode", "log_replica_updates", "source_verify_checksum", "sync_source_info",
        "replica_net_timeout", "rpl_stop_replica_timeout", "replica_transaction_retries",
        "max_delayed_threads",
    }, overrides
    cluster.query(1, "RESET PERSIST slave_net_timeout")
    cluster.query(1, "RESET PERSIST log_replica_updates")
    restart(cluster, WB_LOG_BIN=1)
    check_values(cluster, dict(replica_net_timeout=60, slave_net_timeout=60,
                               log_slave_updates="ON", log_replica_updates="ON"))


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

    def call(sql, mcp=False, origin=None, **opts):
        data = {"sql": sql, **opts}
        headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
        if origin:
            headers["Origin"] = origin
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
            if origin and resp.status == 403:
                assert "ORIGIN_DENIED" in body
                return None
            if resp.getheader("Content-Type", "").startswith("text/event-stream"):
                body = next(line[5:] for line in body.splitlines() if line.startswith("data:") and '"result"' in line)
            value = json.loads(body)
            return value["result"]["structuredContent"] if mcp else value

    # Block a real execution to test both admission layers and their lifetime.
    cluster.query(1, "SET GLOBAL mcp_max_inflight=1, GLOBAL rest_max_inflight=4")
    with ThreadPoolExecutor(max_workers=1) as pool:
        running = pool.submit(call, "SELECT SLEEP(3)", True)
        cluster.until(lambda: int(admission_metrics(cluster)["rest_max_inflight_used"]) == 1, timeout=3)
        assert call("SELECT 1", True)["error"]
        assert call("SELECT 1")["results"]
        cluster.query(1, "SET GLOBAL mcp_max_inflight=2, GLOBAL rest_max_inflight=1")
        assert call("SELECT 1")["error"]["code"] == "CAPACITY_EXCEEDED"
        assert int(admission_metrics(cluster)["mcp_max_inflight_used"]) == 1
        cluster.query(1, "SET GLOBAL rest_max_inflight=4")
        assert call("SELECT 1", True)["results"]
        assert running.result()["results"]
    cluster.until(lambda: int(admission_metrics(cluster)["mcp_max_inflight_used"]) == 0)
    snapshot = admission_metrics(cluster)
    assert int(snapshot["rest_max_inflight_used"]) == 0
    assert int(snapshot["rest_max_inflight_rejected"]) > 0
    assert int(snapshot["mcp_max_inflight_rejected"]) > 0
    cluster.query(1, "SET GLOBAL wb_rest_default_timeout_ms=100")
    cluster.query(1, "SET GLOBAL wb_rest_max_timeout_ms=500")
    for mcp in [False, True]:
        assert call("SELECT 1", mcp, timeout_ms=501)["error"]
        assert call("SELECT SLEEP(1)", mcp)["error"]
        assert call("SELECT 1", mcp)["results"]
    cluster.query(1, "SET GLOBAL wb_rest_max_json_response_bytes=1024")
    assert call("SELECT REPEAT('x',4096)")["error"]["code"] == "RESULT_TOO_LARGE"
    origin = "https://console.example.org"
    assert call("SELECT 1", True, origin=origin) is None
    cluster.query(1, f"SET GLOBAL mcp_allowed_origins='{json.dumps([origin])}'")
    assert call("SELECT 1", True, origin=origin)["results"]
    cluster.query(1, "SET GLOBAL mcp_allowed_origins=DEFAULT")
    assert call("SELECT 1", True, origin=origin) is None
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


def start_with_file(cluster, contents, *args, node=1, **settings):
    import os
    import subprocess
    path = cluster.root / ("limits.cnf" if node == 1 else "replica.cnf")
    path.write_text("[wodenbase]\n" + contents)
    path.chmod(0o600)
    env = {k: v for k, v in os.environ.items() if not k.startswith("WB_")}
    with (cluster.root / f"node-{node}.log").open("ab") as log:
        cluster.nodes[node] = subprocess.Popen([
            cluster.binary, "--config", str(path), "--host", "127.0.0.1",
            "--port", str(cluster.ports[node][0]), "--data-dir", str(cluster.root / str(node)), *args,
        ], env=dict(env, WB_TOKIO_WORKERS="2", WB_MEMORY_TARGET="768M", **settings),
            stdout=log, stderr=log)
    cluster.until(lambda: cluster.query(node, "SELECT 1"))


def file_cache(cluster):
    start_with_file(cluster, "buffer_pool_file_cache_max=7\n")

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
        cur.execute("SET PERSIST workload_high_cost_limit=20000, workload_normal_cost_limit=30000")
        check(20000, 30000)
        rejected(cur.execute, f"SET PERSIST {high}=99, {normal}=99", 1231)
        rejected(cur.execute, f"RESET PERSIST {normal}", 4159)
        check(20000, 30000)
    restart(cluster)
    check(20000, 30000)
    cluster.query(1, f"SET PERSIST_ONLY {normal}=2, {high}=1.25")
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


def phase_two_settings(cluster):
    defaults = dict(
        slow_sql_ms=1000, backup_freeze_budget_ms=1000, buffer_pool_file_cache_max=1024,
        hnsw_query_memo="ON", workload_high_cost_limit=100, workload_normal_cost_limit=10000,
        hash_join_mem_limit_mb="AUTO", hash_join_work_area="ON",
        hash_join_grace_max_depth=4, hash_join_grace_partitions=128, hash_join_fallback="chunked",
    )
    values = dict(
        slow_sql_ms=1567, backup_freeze_budget_ms=1, buffer_pool_file_cache_max=17,
        hnsw_query_memo="OFF", workload_high_cost_limit=301.25, workload_normal_cost_limit=12000,
        hash_join_mem_limit_mb="0", hash_join_work_area="OFF",
        hash_join_grace_max_depth=1, hash_join_grace_partitions=3, hash_join_fallback="error",
    )

    def check(mapping):
        check_values(cluster, {"wb_" + name: value for name, value in mapping.items()})

    start(cluster)
    check(defaults)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name, value in values.items():
            rejected(cur.execute, f"SET SESSION wb_{name}='{value}'", 1229)
            cur.execute(f"SET PERSIST {name}='{value}'")
        check(values)
        for name, value in [
            ("backup_freeze_budget_ms", 0), ("backup_freeze_budget_ms", 30001),
            ("slow_sql_ms", -1), ("buffer_pool_file_cache_max", -1),
            ("hnsw_query_memo", 2), ("hash_join_work_area", 2),
            ("hash_join_mem_limit_mb", "'-1'"), ("hash_join_mem_limit_mb", "'1.5'"),
            ("hash_join_mem_limit_mb", "'17592186044416'"),
            ("hash_join_fallback", "'nlj'"), ("hash_join_grace_max_depth", 0),
            ("hash_join_grace_max_depth", 9), ("hash_join_grace_partitions", 1),
            ("hash_join_grace_partitions", 257),
        ]:
            rejected(cur.execute, f"SET PERSIST_ONLY wb_{name}={value}", 1231)
        cur.execute("CREATE USER 'limited'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name, value in values.items():
            rejected(cur.execute, f"SET GLOBAL {name}='{value}'", 1227)
    restart(cluster)
    check(values)
    rows = cluster.query(1, "SELECT VARIABLE_NAME FROM performance_schema.persisted_variables")
    assert {row["VARIABLE_NAME"] for row in rows} == {"wb_" + name for name in defaults}
    cluster.query(1, "SET PERSIST_ONLY wb_hash_join_mem_limit_mb='auto'")
    check(values)
    cluster.stop(1, crash=True)
    start(cluster, WB_HASH_JOIN_MEM_LIMIT_MB=4)
    check(dict(values, hash_join_mem_limit_mb="AUTO"))
    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name in defaults:
            cur.execute(f"SET GLOBAL wb_{name}=DEFAULT")
            cur.execute(f"RESET PERSIST {name}")
    check(defaults)
    restart(cluster, WB_HASH_JOIN_MEM_LIMIT_MB=4)
    check(dict(defaults, hash_join_mem_limit_mb="4"))


def policy_concurrency(cluster):
    start(cluster)
    pairs = [(2, 3, 8), (20000, 30000, 64)]

    def update(scope, high, normal, partitions):
        prefix = "GLOBAL " if scope == "GLOBAL" else ""
        return (f"SET {scope} workload_high_cost_limit={high}, "
                f"{prefix}workload_normal_cost_limit={normal}, "
                f"{prefix}hash_join_grace_partitions={partitions}, "
                f"{prefix}rest_max_sessions={partitions * 4}, "
                f"{prefix}rest_max_sessions_per_key={partitions}, "
                f"{prefix}repl_apply_batch_txns={partitions}, "
                f"{prefix}repl_apply_batch_bytes={partitions * 512}, "
                f"{prefix}ai_max_queue={partitions * 3}")

    cluster.query(1, update("PERSIST", *pairs[0]))
    # Cause a real atomic-rename failure in this disposable data directory.
    file = cluster.root / "1/system/mysqld-auto.cnf"
    old = file.with_suffix(".saved")
    file.rename(old)
    file.mkdir()
    try:
        rejected(lambda sql: cluster.query(1, sql), update("PERSIST", *pairs[1]), 4159)
    finally:
        file.rmdir()
        old.rename(file)
    names = ["wb_workload_high_cost_limit", "wb_workload_normal_cost_limit",
             "wb_hash_join_grace_partitions", "wb_rest_max_sessions", "wb_rest_max_sessions_per_key",
             "wb_repl_apply_batch_txns", "wb_repl_apply_batch_bytes", "wb_ai_max_queue"]
    expected = [(*pair, pair[2] * 4, pair[2], pair[2], pair[2] * 512, pair[2] * 3) for pair in pairs]
    check_values(cluster, dict(zip(names, expected[0])))
    ready = threading.Barrier(3)

    def exercise(index):
        with cluster.connect(1) as conn, conn.cursor() as cur:
            ready.wait(timeout=30)
            for _ in range(60):
                if index < 2:
                    cur.execute(update("GLOBAL", *pairs[index]))
                else:
                    cur.execute("SHOW GLOBAL VARIABLES")
                    values = {r["Variable_name"]: r["Value"] for r in cur.fetchall()}
                    observed = tuple(int(values[k]) for k in names)
                    assert observed[:3] in pairs, observed
                    assert observed[3:5] in [row[3:5] for row in expected], observed
                    assert observed[5:] in [row[5:] for row in expected], observed

    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(exercise, range(3)))
    restart(cluster)
    check_values(cluster, dict(zip(names, expected[0])))


def admission_metrics(cluster, node=1):
    return {row["METRIC_NAME"]: row["METRIC_VALUE"] for row in cluster.query(
        node, "SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS "
        "WHERE METRIC_NAME LIKE 'rest_max_%' OR METRIC_NAME LIKE 'mcp_max_%' "
        "OR METRIC_NAME LIKE 'repl_max_%' OR METRIC_NAME='admission_policy_version'")}


def admission_startup(cluster):
    port = available_port()
    config = """wb_rest_max_connections=10
wb_rest_max_sessions=32
wb_rest_max_sessions_per_key=5
wb_rest_max_inflight=25
wb_mcp_max_inflight=6
wb_repl_max_connections=2048
wb_repl_max_base_backups=0
"""
    start_with_file(cluster, config, "--rest-max-inflight", "8",
                    WB_REST_MAX_INFLIGHT="15", WB_REST_MAX_CONNECTIONS="23",
                    WB_REST_ENABLED="ON", WB_REST_TLS_MODE="disabled", WB_REST_PORT=str(port))
    check_values(cluster, dict(wb_rest_max_connections=23, wb_rest_max_sessions=32,
                               wb_rest_max_sessions_per_key=5, wb_rest_max_inflight=8,
                               wb_mcp_max_inflight=6, wb_repl_max_connections=1024,
                               wb_repl_max_base_backups=1))
    metrics = admission_metrics(cluster)
    assert int(metrics["rest_max_sessions_per_key_effective"]) == 5
    assert int(metrics["rest_max_inflight_effective"]) == 8
    cluster.query(1, "SET GLOBAL rest_max_connections=1073741824")
    metrics = admission_metrics(cluster)
    assert int(metrics["rest_max_connections_requested"]) == 1 << 30
    assert 1 <= int(metrics["rest_max_connections_effective"]) <= 1 << 30


def admission_settings(cluster):
    names = ["rest_max_connections", "rest_max_sessions", "rest_max_sessions_per_key",
             "rest_max_inflight", "mcp_max_inflight", "repl_max_connections", "repl_max_base_backups"]
    values = [11, 8, 3, 4, 2, 10, 5]

    def check(expected):
        check_values(cluster, {"wb_" + k: v for k, v in zip(names, expected)})

    start(cluster)
    defaults = [512, 256, "AUTO", 64, 16, 16, 1]
    check(defaults)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name, maximum in zip(names, [1 << 30] * 5 + [1024, 16]):
            rejected(cur.execute, f"SET SESSION wb_{name}=1", 1229)
            for invalid in [-1, 0, maximum + 1]:
                rejected(cur.execute, f"SET PERSIST_ONLY {name}={invalid}", 1231)
            cur.execute(f"SET GLOBAL {name}={maximum}")
        rejected(cur.execute, "SET GLOBAL rest_max_sessions_per_key='1.5'", 1232)
        cur.execute("CREATE USER 'limited'@'%' IDENTIFIED BY 'pw'")
        before = int(admission_metrics(cluster)["admission_policy_version"])
        cur.execute("SET PERSIST " + ", ".join(f"{k}={v}" for k, v in zip(names, values)))
        assert int(admission_metrics(cluster)["admission_policy_version"]) == before + 1
        check(values)
        cur.execute("SET PERSIST_ONLY rest_max_sessions_per_key='auto', rest_max_sessions=12")
        check(values)
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in names:
            rejected(cur.execute, f"SET GLOBAL {name}=1", 1227)
    cluster.stop(1, crash=True)
    start(cluster, WB_REST_MAX_SESSIONS_PER_KEY=32)
    check([11, 12, "AUTO", 4, 2, 10, 5])
    assert int(admission_metrics(cluster)["admission_policy_version"]) == 1
    assert int(admission_metrics(cluster)["rest_max_sessions_per_key_effective"]) == 3
    for table in ["variables_info", "persisted_variables"]:
        where = "WHERE VARIABLE_SOURCE='PERSISTED'" if table == "variables_info" else ""
        rows = cluster.query(1, f"SELECT VARIABLE_NAME FROM performance_schema.{table} {where}")
        assert {row["VARIABLE_NAME"] for row in rows} == {"wb_" + k for k in names}
    for name in names:
        cluster.query(1, f"SET GLOBAL wb_{name}=DEFAULT")
        cluster.query(1, f"RESET PERSIST {name}")
    check(defaults)
    restart(cluster, WB_REPL_MODE="semi_sync", WB_REPL_SEMI_SYNC_WAIT_COUNT=2,
            WB_REST_MAX_SESSIONS_PER_KEY=32)
    check([512, 256, 32, 64, 16, 16, 1])
    for scope in ["GLOBAL", "PERSIST", "PERSIST_ONLY"]:
        rejected(lambda q: cluster.query(1, q), f"SET {scope} repl_max_connections=1", 1231)
    cluster.query(1, "SET PERSIST wb_repl_max_connections=2, rest_max_sessions=20")
    restart(cluster, WB_REPL_MODE="semi_sync", WB_REPL_SEMI_SYNC_WAIT_COUNT=3)
    # Skip only the now-infeasible replication cap, retaining valid overrides.
    check([512, 20, "AUTO", 64, 16, 16, 1])


def admission_sessions(cluster):
    port = available_port()
    options = dict(WB_REST_ENABLED="ON", WB_REST_PORT=port, WB_REST_TLS_MODE="disabled",
                   WB_REST_MAX_SESSIONS_PER_KEY=64)
    start(cluster, **options)
    keys = []
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        for i in range(3):
            cur.execute(f"CREATE API KEY 'quota{i}'")
            keys.append(list(cur.fetchone().values())[6])

    def request(key, method="POST", path="/api/v1/sessions"):
        with closing(HTTPConnection("127.0.0.1", port, timeout=5)) as client:
            client.request(method, path, "{}" if method == "POST" else None,
                           {"Authorization": "Bearer " + keys[key], "Content-Type": "application/json"})
            response = client.getresponse()
            return response.status, response.getheader("location"), json.loads(response.read() or "{}")

    def create(key):
        status, location, _ = request(key)
        assert status == 201
        return location

    def close_session(key, path):
        assert request(key, "DELETE", path)[0] == 204

    # Explicit 64 is distinct from AUTO even though both initially allow 64.
    cluster.query(1, "SET GLOBAL rest_max_sessions=8")
    a, b, c = create(0), create(0), create(0)
    cluster.query(1, "SET PERSIST rest_max_sessions=2, rest_max_sessions_per_key=DEFAULT")
    snapshot = admission_metrics(cluster)
    assert int(snapshot["rest_max_sessions_excess"]) == 1
    assert int(snapshot["rest_max_sessions_per_key_excess"]) == 2
    assert request(0)[0] == 429
    assert request(1)[0] == 503
    assert request(0, "GET", a)[0] == 200
    close_session(0, c)
    assert request(1)[0] == 503
    close_session(0, b)
    d = create(1)
    assert request(2)[0] == 503
    cluster.query(1, "SET GLOBAL wb_rest_max_sessions=8")
    e = create(0)
    for key, path in [(0, a), (1, d), (0, e)]:
        close_session(key, path)
    restart(cluster, **options)
    a = create(0)
    assert request(0)[0] == 429
    close_session(0, a)

    with closing(HTTPConnection("127.0.0.1", port, timeout=5)) as held:
        held.request("GET", "/health/live")
        response = held.getresponse()
        response.read()
        assert response.status == 200
        cluster.query(1, "SET GLOBAL rest_max_connections=1")
        cluster.until(lambda: int(admission_metrics(cluster)["rest_max_connections_used"]) == 1)
        try:
            request(1)
        except (ConnectionError, OSError):
            pass
        else:
            raise AssertionError("a new connection bypassed the shared cap")
        assert int(admission_metrics(cluster)["rest_max_connections_rejected"]) > 0
        held.request("GET", "/api/v1/status", headers={"Authorization": "Bearer " + keys[0]})
        assert json.loads(held.getresponse().read())["connections_limit"] == 1
        cluster.query(1, "SET GLOBAL rest_max_connections=2")
        created = create(1)
        # Closing the POST socket is asynchronous at the server. With
        # one long-lived connection the next DELETE needs that slot.
        cluster.until(lambda: int(admission_metrics(cluster)["rest_max_connections_used"]) == 1)
        close_session(1, created)


def admission_sequence(cluster):
    import uuid
    replicas = ",".join(str(uuid.uuid4()) for _ in range(2))
    start(cluster, WB_ROLE="master", WB_SEQUENCE_SYNC_POLICY="remote_apply",
          WB_SEQUENCE_SYNC_REPLICAS=replicas)
    for scope in ["GLOBAL", "PERSIST", "PERSIST_ONLY"]:
        rejected(lambda q: cluster.query(1, q), f"SET {scope} repl_max_connections=1", 1231)
    cluster.query(1, "SET PERSIST wb_repl_max_connections=2")
    restart(cluster, WB_ROLE="auto")
    check_values(cluster, dict(wb_repl_max_connections=2))
    rejected(lambda q: cluster.query(1, q), "SET GLOBAL repl_max_connections=1", 1231)


def admission_replication(cluster):
    import socket
    start(cluster, WB_ROLE="master", WB_REPL_MODE="semi_sync", WB_REPL_SEMI_SYNC_TIMEOUT_MS=3000)
    cluster.query(1, "CREATE TABLE admission_data(id INT PRIMARY KEY)")
    cluster.query(1, "SET PERSIST repl_max_connections=2, repl_max_base_backups=2")
    cluster.launch(2, WB_ROLE="replica", WB_REPL_MASTER_HOST="127.0.0.1",
                   WB_REPL_MASTER_PORT=cluster.ports[1][1], WB_MEMORY_TARGET="768M", WB_TOKIO_WORKERS=2)
    cluster.caught_up(1, 2)
    cluster.until(lambda: cluster.master(1)["Connected_Senders"] == 1)
    cluster.query(1, "SET GLOBAL repl_max_connections=1")
    with socket.create_connection(("127.0.0.1", cluster.ports[1][1]), timeout=5) as extra:
        try:
            assert not extra.recv(1)
        except ConnectionResetError:
            pass
    assert int(admission_metrics(cluster)["repl_max_connections_rejected"]) > 0
    before = cluster.master(1)
    cluster.query(1, "INSERT INTO admission_data VALUES (1)")
    cluster.caught_up(1, 2)
    assert cluster.master(1)["Semi_Sync_Acked_Commits"] > before["Semi_Sync_Acked_Commits"]
    cluster.query(2, "STOP WB REPLICATION")
    cluster.until(lambda: int(admission_metrics(cluster)["repl_max_connections_used"]) == 0)
    import time
    time.sleep(0.05)
    effect = json.loads(cluster.query(1, "EXPLAIN SET GLOBAL repl_slot_timeout_ms=1")[0]["Retention_preview"])
    assert effect["additional_losses"] == 1, effect
    rejected(lambda q:cluster.query(1, q), "SET GLOBAL repl_slot_timeout_ms=1", 1231)
    check_values(cluster, {"wb_repl_slot_timeout_ms":300000})
    cluster.query(2, "START WB REPLICATION")
    cluster.caught_up(1, 2)
    cluster.query(2, "SET GLOBAL repl_max_connections=3, GLOBAL repl_max_base_backups=2")
    fence = cluster.query(1, "STOP MASTER WRITES WAIT 30")[0]
    cluster.query(2, f"PROMOTE TO MASTER AT LSN {fence['Fence_LSN']} "
                     f"FENCE_TOKEN='{fence['Fence_Token']}' WAIT 30")
    cluster.query(1, f"DEMOTE TO REPLICA WITH MASTER='127.0.0.1:{cluster.ports[2][1]}'")
    cluster.query(2, "INSERT INTO admission_data VALUES (2)")
    cluster.caught_up(2, 1)
    snapshot = admission_metrics(cluster, 2)
    assert int(snapshot["repl_max_connections_effective"]) == 3
    assert int(snapshot["repl_max_connections_used"]) == 1
    assert int(snapshot["repl_max_base_backups_effective"]) == 2
    assert cluster.query(1, "SELECT COUNT(*) AS n FROM admission_data")[0]["n"] == 2


def hnsw(cluster):
    start(cluster, WB_HNSW_QUERY_MEMO="OFF")
    with cluster.connect(1) as conn, conn.cursor() as cur:
        def run(sql):
            cur.execute(sql)
            return cur.fetchall()

        def counts():
            rows = run("SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS "
                       "WHERE METRIC_NAME LIKE 'hnsw_query_memo%'")
            counters = {r["METRIC_NAME"]: int(r["METRIC_VALUE"]) for r in rows}
            return counters["hnsw_query_memo_hits"], counters["hnsw_query_memo_inserts"]

        run("SET SESSION wb_hnsw_brute_threshold=0")
        for table, dtype in [("vf", "FLOAT32"), ("vh", "FLOAT16")]:
            run("SET GLOBAL hnsw_query_memo=OFF")
            run(f"CREATE TABLE {table}(id INT PRIMARY KEY, v VECTOR(2,{dtype}) NOT NULL)")
            run(f"INSERT INTO {table} VALUES " + ",".join(f"({i},'[1,{i}]')" for i in range(200)))
            run(f"CREATE INDEX ix ON {table}(v) USING HNSW WITH(metric=l2,m=4,ef_construction=32)")
            sql = f"SELECT id FROM {table} ORDER BY L2_DISTANCE(v,TO_VECTOR('[1,1]')) LIMIT 1"
            hits, inserts = counts()
            assert run(sql) == [{"id": 1}]
            assert counts() == (hits, inserts)
            run("SET GLOBAL wb_hnsw_query_memo=ON")
            assert run(sql) == run(sql) == [{"id": 1}]
            assert counts() == (hits + 1, inserts + 1)
            run("SET SESSION wb_vector_query_cache=OFF")
            run(sql)
            run("SET SESSION wb_vector_query_cache=ON")
            run("SET GLOBAL hnsw_query_memo=OFF")
            run(sql)
            assert counts() == (hits + 1, inserts + 1)
            run("SET GLOBAL hnsw_query_memo=ON")
            run(sql)
            assert counts() == (hits + 1, inserts + 2)
            run(f"DELETE FROM {table} WHERE id=1")
            assert run(sql)[0]["id"] != 1


def hash_join(cluster, mode):
    start(cluster, WB_VEC_HASH_JOIN=mode, WB_VECTORIZED=mode, WB_ADAPTIVE_JOIN=0)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        def run(sql):
            cur.execute(sql)
            return cur.fetchall()

        def metrics():
            rows = run("SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS "
                       "WHERE METRIC_NAME LIKE '%hash_join%'")
            return {r["METRIC_NAME"]: int(r["METRIC_VALUE"]) for r in rows}

        for table in ("a", "b"):
            run(f"CREATE TABLE {table}(v INT, k INT)")
            run(f"INSERT INTO {table} VALUES " + ",".join(f"({i},{i % 64})" for i in range(400)))
        sql = "SELECT /*+ HASH_JOIN(a,b) */ a.v AS av, b.v AS bv FROM a JOIN b ON a.k=b.k"
        run(f"PREPARE j FROM '{sql}'")
        expected = sorted((i, j) for i in range(400) for j in range(400) if i % 64 == j % 64)

        def verify():
            result = run("EXECUTE j")
            assert sorted((r["av"], r["bv"]) for r in result) == expected

        verify()
        before = metrics()
        vector_hits = before["vec_hash_join_hits"] + before["vec_hash_join_stream_hits"]
        assert (vector_hits > 0) == (mode == "on"), before
        run("SET GLOBAL hash_join_mem_limit_mb=0, GLOBAL hash_join_grace_partitions=3, "
            "GLOBAL hash_join_grace_max_depth=1, GLOBAL hash_join_work_area=OFF")
        verify()
        after = metrics()
        assert after["hash_join_spill_bytes"] > before["hash_join_spill_bytes"], after
        run("SET GLOBAL wb_hash_join_fallback='error'")
        rejected(run, "EXECUTE j", 1105)
        assert metrics()["hash_join_charged_bytes"] == 0
        run("SET GLOBAL hash_join_mem_limit_mb=DEFAULT, GLOBAL hash_join_work_area=ON")
        verify()
        run("SET GLOBAL hash_join_mem_limit_mb=8")
        verify()
        run("DEALLOCATE PREPARE j")

        # One unsplittable partition, larger than the replay window. Check
        # the residual and the complete output on both execution paths.
        for table in ("hot_a", "hot_b"):
            run(f"CREATE TABLE {table}(v INT, k INT, p VARCHAR(1500))")
            run(f"INSERT INTO {table} VALUES " + ",".join(
                f"({i},0,REPEAT('x',1024))" for i in range(96)))
        hot = ("SELECT /*+ HASH_JOIN(hot_a,hot_b) */ hot_a.v AS av, hot_b.v AS bv, "
               "LENGTH(hot_a.p) AS ap, LENGTH(hot_b.p) AS bp "
               "FROM hot_a JOIN hot_b ON hot_a.k=hot_b.k AND hot_a.v+hot_b.v < 3")
        before = metrics()
        run("SET GLOBAL hash_join_mem_limit_mb=0, GLOBAL hash_join_fallback='chunked', "
            "GLOBAL hash_join_grace_partitions=2")
        assert sorted((r["av"], r["bv"], r["ap"], r["bp"]) for r in run(hot)) == [
            (i, j, 1024, 1024) for i in range(3) for j in range(3-i)]
        assert metrics()["hash_join_skew_chunks"] > before["hash_join_skew_chunks"]
        run("SET GLOBAL hash_join_fallback='error'")
        rejected(run, hot, 1105)


def hash_join_row(cluster):
    hash_join(cluster, "off")


def hash_join_vector(cluster):
    hash_join(cluster, "on")


def tuning_settings(cluster):
    # (built-in value, nondefault value, first invalid high value)
    mib = 1 << 20
    limits = {
        "rest_session_idle_timeout_ms": (300000, 30000, (1 << 30) + 1),
        "rest_transaction_idle_timeout_ms": (60000, 40000, (1 << 30) + 1),
        "rest_memory_limit_mb": (128, 96, (1 << 30) + 1),
        "rest_max_header_bytes": (16384, 4096, (1 << 30) + 1),
        "rest_max_request_bytes": (8 * mib, 2 * mib, (1 << 30) + 1),
        "http_memory_limit_mb": (128, 72, 65537),
        "ai_memory_limit_mb": (128, 73, 65537),
        "http_max_inflight": (32, 3, 257),
        "ai_max_inflight": (32, 4, 257),
        "http_max_queue": (128, 7, 4097),
        "ai_max_queue": (128, 8, 4097),
        "backup_open_files": (64, 32, 4097),
        "backup_copy_threads": ("AUTO", 16, 65),
        "backup_spool_limit_bytes": (16 << 30, 128 * mib, -1),
        "backup_chunk_memory_bytes": (128 * mib, 32 * mib, (1 << 30) + 1),
        "backup_bandwidth_bytes_per_sec": (0, 64 * mib, -1),
        "backup_foreground_commit_target_us": (0, 900, 60000001),
        "parallel_threshold_rows": (100000, 800, -1),
        "parallel_min_pages": (64, 0, -1),
        "hash_join_parallelism": ("AUTO", 3, 65),
        "vectorized": ("auto", "off", "'invalid'"),
        "plan_cache": ("ON", "OFF", 2),
        "repl_apply_batch_txns": (16, 3, 1000001),
        "repl_apply_batch_bytes": (4 * mib, mib, (1 << 40) + 1),
        "repl_progress_sync_txns": (64, 17, 1000001),
        "repl_progress_sync_interval_ms": (100, 50, 60001),
        "repl_relay_sync_txns": (32, 19, 1000001),
        "repl_relay_sync_interval_ms": (100, 40, 60001),
    }
    defaults = {"wb_" + k: v[0] for k, v in limits.items()}
    configured = {"wb_" + k: v[1] for k, v in limits.items()}
    start(cluster)
    check_values(cluster, defaults)

    def run(sql):
        return cluster.query(1, sql)

    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name, (_, value, invalid) in limits.items():
            rejected(cur.execute, f"SET SESSION wb_{name}='{value}'", 1229)
            rejected(cur.execute, f"SET PERSIST_ONLY {name}={invalid}", 1231)
        for name, n in [("backup_open_files", 15), ("backup_spool_limit_bytes", 4*mib-1),
                        ("backup_chunk_memory_bytes", 8*mib-1), ("backup_copy_threads", 0),
                        ("hash_join_parallelism", 0), ("repl_apply_batch_bytes", 0)]:
            rejected(cur.execute, f"SET GLOBAL {name}={n}", 1231)
        cur.execute("CREATE USER 'limited'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in limits:
            rejected(cur.execute, f"SET GLOBAL {name}=1", 1227)
    assignment = ", ".join(f"{k}='{v[1]}'" for k, v in limits.items())
    run("SET PERSIST " + assignment)
    check_values(cluster, configured)
    assert {r["VARIABLE_NAME"] for r in run("SELECT VARIABLE_NAME FROM performance_schema.persisted_variables")} == set(defaults)
    restart(cluster)
    check_values(cluster, configured)
    run("SET PERSIST_ONLY backup_copy_threads='auto', hash_join_parallelism=DEFAULT")
    check_values(cluster, configured)
    cluster.stop(1, crash=True)
    start(cluster, WB_BACKUP_COPY_THREADS=4, WB_HASH_JOIN_PARALLELISM=5)
    check_values(cluster, dict(configured, wb_backup_copy_threads="AUTO", wb_hash_join_parallelism="AUTO"))
    run("SET GLOBAL " + ", GLOBAL ".join(f"wb_{k}=DEFAULT" for k in limits))
    check_values(cluster, defaults)
    for name in limits:
        run(f"RESET PERSIST {name}")
    restart(cluster)
    check_values(cluster, defaults)
    cluster.stop(1)
    start_with_file(cluster, "".join(f"wb_{k}={v[1]}\n" for k, v in limits.items()))
    check_values(cluster, configured)


def tuning_requests(cluster):
    port = available_port()
    start(cluster, WB_REST_ENABLED="ON", WB_REST_PORT=port, WB_MCP_ENABLED="ON",
          WB_REST_TLS_MODE="disabled", WB_REST_MAX_REQUEST_BYTES=1024,
          WB_REST_SESSION_IDLE_TIMEOUT_MS=30000, WB_REST_TRANSACTION_IDLE_TIMEOUT_MS=10000)
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        cur.execute("CREATE API KEY 'tuning'")
        token = list(cur.fetchone().values())[6]

    def set_limit(name, n):
        cluster.query(1, f"SET GLOBAL wb_rest_{name}={n}")

    with closing(HTTPConnection("127.0.0.1", port, timeout=10)) as client:
        def call(path, body=None, status=200, extra=None):
            client.request("GET" if body is None else "POST", "/api/v1/" + path, body,
                           {"Authorization": "Bearer " + token, "Content-Type": "application/json", **(extra or {})})
            response = client.getresponse()
            data = response.read()
            assert response.status == status, (path, response.status, data[:200])
            return json.loads(data or "{}")

        s = call("sessions", "{}", 201)
        path = "sessions/" + s["id"]
        set_limit("session_idle_timeout_ms", 20000)
        assert call(path)["expires_at_ms"] == s["expires_at_ms"]
        renewed = call(path + "/touch", "{}")
        assert renewed["expires_at_ms"] < s["expires_at_ms"]
        call(path + "/sql", '{"sql":"BEGIN"}')
        txn = call(path)["expires_at_ms"]
        set_limit("transaction_idle_timeout_ms", 3000)
        assert call(path + "/touch", "{}")["expires_at_ms"] == txn
        call(path + "/sql", '{"sql":"SELECT 1"}')
        assert call(path)["expires_at_ms"] < txn
        call(path + "/sql", '{"sql":"ROLLBACK"}')
        assert call(path)["expires_at_ms"] > txn
        raw = '{"sql":"SELECT 1"}'
        call("sql", raw.ljust(1024))
        call("sql", raw.ljust(1025), 413)
        set_limit("max_request_bytes", 2048)
        call("sql", raw.ljust(2048))
        set_limit("max_header_bytes", 512)
        call(path, status=400, extra={"x-large": "x"*1024})
        set_limit("max_header_bytes", 2048)
        call(path, extra={"x-large": "x"*1024})
        set_limit("session_idle_timeout_ms", 100)
        call(path + "/touch", "{}")
        cluster.until(lambda: not call("status")["sessions"], timeout=5)
        call(path, status=404)


def tuning_backup(cluster):
    start(cluster)
    def run(q):
        return cluster.query(1, q)
    run("CREATE TABLE tuning_backup(id INT PRIMARY KEY)")
    run("INSERT INTO tuning_backup VALUES(42)")
    run("SET GLOBAL backup_open_files=64, GLOBAL backup_copy_threads=32, "
        "GLOBAL backup_chunk_memory_bytes=16777216, GLOBAL backup_foreground_commit_target_us=5000")
    uri = (cluster.root / "repository").resolve().as_uri()
    job = run(f"BACKUP DATABASE TO '{uri}'")[0]
    def finished():
        matches = [r for r in run("SHOW WB BACKUP JOBS") if r["Job_ID"] == job["Job_ID"]]
        if not matches:
            return False
        assert matches[0]["State"] not in ("FAILED", "CANCELLED"), matches
        return matches[0]["State"] == "COMPLETED"
    cluster.until(finished, timeout=120)
    assert run(f"SHOW WB BACKUPS FROM '{uri}'")
    def budgets():
        rows = dict(tuple(r.values()) for r in run("SHOW WB BACKUP STATUS"))
        return json.loads(rows["Backup_Resources"])
    values = budgets()
    assert values["copy_threads"] == 16 and values["chunk_memory_bytes"] == 16777216, values
    assert values["foreground_commit_target_us"] == 5000
    run("SET GLOBAL wb_backup_open_files=128")
    assert budgets()["copy_threads"] == 32


def tuning_plans(cluster):
    start(cluster)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        cur.execute("CREATE TABLE p (id INT PRIMARY KEY, v INT)")
        cur.execute("INSERT INTO p VALUES " + ",".join(f"({n},{n%8})" for n in range(1024)))
        cur.execute("PREPARE q FROM 'SELECT SUM(v) AS n FROM p'")
        def version():
            cur.execute("SELECT METRIC_VALUE AS v FROM information_schema.WB_ENGINE_STATUS "
                        "WHERE METRIC_NAME='planning_policy_version'")
            return int(cur.fetchone()["v"])
        previous = version()
        for vector, cache, parallel in [("off", "OFF", "1"), ("on", "ON", "4"), ("auto", "ON", "AUTO")]:
            cur.execute(f"SET GLOBAL vectorized='{vector}', GLOBAL plan_cache={cache}, "
                        f"GLOBAL hash_join_parallelism='{parallel}', GLOBAL parallel_min_pages=0, "
                        "GLOBAL parallel_threshold_rows=1")
            current = version()
            assert current > previous
            previous = current
            cur.execute(f"SET GLOBAL vectorized='{vector}'")
            assert version() == current
            for _ in range(2):
                cur.execute("EXECUTE q")
                assert int(cur.fetchone()["n"]) == 3584
        cur.execute("DEALLOCATE PREPARE q")


def system_metrics(cluster, node=1):
    return {row["METRIC_NAME"]: row["METRIC_VALUE"] for row in cluster.query(
        node, "SELECT METRIC_NAME, METRIC_VALUE FROM information_schema.WB_ENGINE_STATUS")}


def systems_settings(cluster):
    mib = 1 << 20
    settings = {
        "buffer_pool_pct": (25, 101), "executor_memory_pct": (25, 0),
        "query_mem_quota_pct": (25, 101), "parallel_degree": (6, 257),
        "parallel_disable": ("OFF", 2), "event_workers": (3, 33),
        "backup_queue_capacity": (3, 257), "backup_workers": (4, 9),
        "lock_wait_ms": (1700, -1), "repl_apply_workers": (4, 17),
        "repl_relay_segment_bytes": (8192, 4095), "repl_reconnect_ms": (250, 0),
        "workload_priority_enabled": ("OFF", 2), "buffer_pool_io_threads": (3, 17),
        "repl_apply_queue_bytes": (mib, 65535), "repl_chunk_bytes": (2*mib, 4095),
        "repl_heartbeat_ms": (250, 0), "repl_max_inflight_bytes": (65536, 4095),
        "repl_require_secure_transport": ("ON", 2),
        "default_auth_plugin": ("mysql_native_password", "'unknown'"),
        "mcp_allowed_origins": ('["https://example.org"]', "'[1]'"),
        "disk_write_min_free_bytes": (320*mib, 0), "sequence_wal_batch": (7, 0),
        "repl_mode": ("semi_sync", "'unknown'"), "repl_semi_sync_wait_count": (2, 0),
        "repl_semi_sync_timeout_ms": (40, 0),
    }
    start(cluster)
    def run(sql):
        return cluster.query(1, sql)

    defaults = {r["Variable_name"]: r["Value"] for r in run("SHOW GLOBAL VARIABLES")
                if r["Variable_name"].removeprefix("wb_") in settings}
    assert len(defaults) == 26, defaults
    expected = {"wb_" + k: v[0] for k, v in settings.items()}
    with cluster.connect(1) as conn, conn.cursor() as cur:
        for name, (_, invalid) in settings.items():
            if name != "parallel_degree":
                rejected(cur.execute, f"SET SESSION wb_{name}=DEFAULT", 1229)
            rejected(cur.execute, f"SET PERSIST_ONLY {name}={invalid}", 1231)
        cur.execute("CREATE USER 'limited'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in settings:
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1227)
    run("GRANT SYSTEM_VARIABLES_ADMIN ON *.* TO 'limited'@'%'")
    with cluster.connect(1, user="limited", password="pw", database=None) as conn, conn.cursor() as cur:
        cur.execute("SET GLOBAL repl_reconnect_ms=DEFAULT")
        for name in ["default_auth_plugin", "mcp_allowed_origins", "repl_mode",
                     "repl_require_secure_transport", "repl_semi_sync_timeout_ms",
                     "repl_semi_sync_wait_count"]:
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1227 if name == "default_auth_plugin" else 1142)
    with cluster.connect(1) as conn, conn.cursor() as cur:
        cur.execute("SET SESSION wb_parallel_degree=7")
        run("SET PERSIST " + ", ".join(f"{k}='{v[0]}'" for k, v in settings.items()))
        cur.execute("SELECT @@session.wb_parallel_degree AS degree")
        assert cur.fetchone()["degree"] == 7
        cur.execute("SET SESSION wb_parallel_degree=DEFAULT")
        cur.execute("SELECT @@session.wb_parallel_degree AS degree")
        assert cur.fetchone()["degree"] == 6
    check_values(cluster, expected)
    with cluster.connect(1) as fresh:
        assert fresh._auth_plugin_name == "mysql_native_password", fresh._auth_plugin_name
    run("CREATE USER 'new_plugin'@'%' IDENTIFIED BY 'sample-pass'")
    with cluster.connect(1, user="new_plugin", password="sample-pass", database=None) as fresh:
        assert fresh._auth_plugin_name == "mysql_native_password"
    run("SET GLOBAL default_auth_plugin='caching_sha2_password'")
    with cluster.connect(1, user="new_plugin", password="sample-pass", database=None) as fresh:
        assert fresh._auth_plugin_name == "caching_sha2_password"
    run("SET GLOBAL default_auth_plugin='mysql_native_password'")
    check_values(cluster, dict(replica_parallel_workers=4, slave_parallel_workers=4))
    assert run("SELECT @@session.wb_parallel_degree AS degree")[0]["degree"] == 6
    metrics = system_metrics(cluster)
    for name, value in {
        "buffer_pool_pages": 12288, "executor_memory_target_bytes": 192*mib,
        "query_mem_limit_bytes": 48*mib, "buffer_pool_io_threads": 3,
        "disk_write_floor_bytes": 320*mib,
        "lock_wait_ms": 1700, "repl_next_chunk_bytes": mib,
        "repl_next_max_inflight_bytes": mib,
    }.items():
        assert int(metrics[name]) == value, (name, metrics[name], value)
    assert {r["VARIABLE_NAME"] for r in run(
        "SELECT VARIABLE_NAME FROM performance_schema.persisted_variables")} == set(expected)
    restart(cluster)
    check_values(cluster, expected)
    run("SET PERSIST_ONLY parallel_degree='AUTO', buffer_pool_io_threads=DEFAULT")
    check_values(cluster, expected)
    cluster.stop(1, crash=True)
    start(cluster, WB_PARALLEL_DEGREE=9, WB_BUFFER_POOL_IO_THREADS=2)
    check_values(cluster, dict(expected, wb_parallel_degree=4, wb_buffer_pool_io_threads="AUTO"))
    run("SET GLOBAL " + ", GLOBAL ".join(f"wb_{k}=DEFAULT" for k in settings))
    check_values(cluster, defaults)
    for name in settings:
        run(f"RESET PERSIST {name}")
    restart(cluster)
    check_values(cluster, defaults)
    cluster.stop(1)
    start_with_file(cluster, "".join(f"wb_{k}='{v[0]}'\n" for k, v in settings.items()))
    check_values(cluster, expected)


def managed_reload(cluster):
    import os
    import signal
    import socket
    import ssl
    import subprocess
    if os.name != "posix":
        return
    port = available_port()
    root = cluster.root.resolve()
    source = root / "limits.cnf"
    base = f"rest_enabled=ON\nrest_port={port}\n"
    plain = "ssl_mode=disabled\nrest_tls_mode=disabled\n"
    start_with_file(cluster, base + plain)
    for name in ("main", "http"):
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-days", "2", "-subj", "/CN=localhost",
                        "-keyout", str(root / f"{name}.key"), "-out", str(root / f"{name}.crt")],
                       check=True, capture_output=True)
    for name, obj in [("ai", {"version": 1}), ("http", {"version": 1}), ("store", {"buckets": []})]:
        path = root / f"{name}.json"
        path.write_text(json.dumps(obj))
        path.chmod(0o600)
    def hup(contents):
        previous = int(system_metrics(cluster)["config_reload_attempts"])
        source.write_text("[wodenbase]\n" + base + contents)
        cluster.nodes[1].send_signal(signal.SIGHUP)
        cluster.until(lambda: int(system_metrics(cluster)["config_reload_attempts"]) > previous)
        return system_metrics(cluster)

    def cert(name):
        return ssl.PEM_cert_to_DER_cert((root / f"{name}.crt").read_text())

    def rest_cert():
        with socket.create_connection(("127.0.0.1", port), timeout=4) as sock:
            with ssl._create_unverified_context().wrap_socket(sock, server_hostname="localhost") as tls:
                return tls.getpeercert(binary_form=True)

    def mysql_cert():
        with cluster.connect(1, ssl={"check_hostname": False}) as conn:
            return conn._sock.getpeercert(binary_form=True) if conn._secure else None

    files = (f"ai_local_config={root}/ai.json\nhttp_local_config={root}/http.json\n"
             f"object_store_config={root}/store.json\nbackup_remote_spool_dir={root}/spool\n")
    native = (f"repl_tls_mode=verify_identity\nrepl_tls_ca={root}/main.crt\n"
              f"repl_tls_cert={root}/main.crt\nrepl_tls_key={root}/main.key\n"
              "repl_tls_server_name=localhost\n")
    shared = (f"ssl_mode=auto\nssl_ca={root}/main.crt\nssl_cert={root}/main.crt\n"
              f"ssl_key={root}/main.key\nrest_tls_mode=required\n")
    separate = f"rest_ssl_cert={root}/http.crt\nrest_ssl_key={root}/http.key\n"
    assert mysql_cert() is None
    with cluster.connect(1) as old, old.cursor() as cur:
        metrics = hup(files + native + shared)
        for group in ["ai", "http", "object_store", "spool", "repl_tls", "listener_tls"]:
            assert int(metrics[f"config_reload_{group}_version"]) == 1, group
        assert (root / "spool").is_dir()
        assert mysql_cert() == rest_cert() == cert("main")
        cur.execute("SELECT 1")
        hup(files + native + shared + separate)
        assert mysql_cert() == cert("main") and rest_cert() == cert("http")
        invalid = (files.replace("ai.json", "absent.json").replace("http.json", "absent.json")
                   .replace("store.json", "absent.json").replace("/spool", "/1/tmp")
                   + native.replace("main.key", "http.key")
                   + shared + separate.replace("http.key", "main.key"))
        metrics = hup(invalid)
        assert int(metrics["config_reload_failures"]) == 1
        for group in ["ai", "http", "object_store", "spool", "repl_tls", "listener_tls"]:
            assert int(metrics[f"config_reload_{group}_version"]) == 2, group
        assert mysql_cert() == cert("main") and rest_cert() == cert("http")
    with cluster.connect(1, ssl={"check_hostname": False}) as old, old.cursor() as cur:
        hup(plain)
        assert mysql_cert() is None
        with closing(HTTPConnection("127.0.0.1", port, timeout=5)) as client:
            client.request("GET", "/")
            assert client.getresponse().status >= 200
        cur.execute("SELECT 1")
    cluster.stop(1)
    start_with_file(cluster, base + shared + separate + files + native)
    assert mysql_cert() == cert("main") and rest_cert() == cert("http")


def systems_replication(cluster):
    import os
    import signal
    import subprocess
    if os.name != "posix":
        return
    root = cluster.root.resolve()

    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", "/CN=TestRoot", "-keyout", "ca.key", "-out", "ca.crt")
    openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
            "-keyout", "node.key", "-out", "node.csr")
    (root / "extensions").write_text("subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n"
                                     "extendedKeyUsage=clientAuth,serverAuth\n")
    openssl("x509", "-req", "-in", "node.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
            "-CAcreateserial", "-days", "2", "-out", "node.crt", "-extfile", "extensions")
    common = dict(WB_REPL_AUTH_TOKEN="config-regression-token-on-loopback",
                  WB_REPL_BIND_HOST="127.0.0.1")
    start_with_file(cluster, "repl_tls_mode=disabled\n", WB_ROLE="master",
                    WB_REPL_PORT=str(cluster.ports[1][1]), **common)
    cluster.query(1, "CREATE TABLE native_data(id INT PRIMARY KEY, v VARBINARY(8192))")
    start_with_file(cluster, "repl_tls_mode=disabled\n", node=2, WB_ROLE="replica",
                    WB_REPL_MASTER_HOST="127.0.0.1", WB_REPL_MASTER_PORT=str(cluster.ports[1][1]),
                    WB_REPL_PORT=str(cluster.ports[2][1]), **common)
    cluster.caught_up(1, 2)
    cluster.query(1, "SET GLOBAL repl_semi_sync_wait_count=2, GLOBAL repl_mode=semi_sync, "
                     "GLOBAL repl_max_connections=2, GLOBAL repl_semi_sync_timeout_ms=50")
    rejected(lambda sql: cluster.query(1, sql), "SET GLOBAL repl_max_connections=1", 1231)
    cluster.query(1, "SET GLOBAL repl_max_connections=1, GLOBAL repl_semi_sync_wait_count=1, "
                     "GLOBAL repl_semi_sync_timeout_ms=3000, GLOBAL repl_max_inflight_bytes=8192")
    for node in [1, 2]:
        cluster.query(node, "SET GLOBAL repl_chunk_bytes=8192, GLOBAL repl_heartbeat_ms=150, "
                            "GLOBAL repl_apply_queue_bytes=65536, GLOBAL repl_reconnect_ms=100")
        (root / ("limits.cnf" if node == 1 else "replica.cnf")).write_text(
            f"[wodenbase]\nrepl_tls_mode=verify_identity\nrepl_tls_ca={root}/ca.crt\n"
            f"repl_tls_cert={root}/node.crt\nrepl_tls_key={root}/node.key\n"
            "repl_tls_server_name=localhost\n")
        cluster.nodes[node].send_signal(signal.SIGHUP)
        cluster.until(lambda: int(system_metrics(cluster, node)["config_reload_repl_tls_version"]) == 1)
    for node in [1, 2]:
        assert int(system_metrics(cluster, node)["repl_links_pending_reconnect"]) > 0
    # The existing socket continues streaming until explicitly reconnected.
    assert "via plaintext-loopback" in str(cluster.replica(2))
    cluster.query(1, "INSERT INTO native_data VALUES(1,REPEAT('x',8000))")
    cluster.caught_up(1, 2)
    cluster.query(2, "STOP WB REPLICATION")
    cluster.until(lambda: cluster.master(1)["Connected_Senders"] == 0)
    cluster.query(2, "START WB REPLICATION")
    cluster.until(lambda: cluster.master(1)["Connected_Senders"] == 1)
    cluster.caught_up(1, 2)
    for node in [1, 2]:
        assert int(system_metrics(cluster, node)["repl_links_pending_reconnect"]) == 0
    assert "via TLS" in str(cluster.replica(2)), cluster.replica(2)
    before = cluster.master(1)["Semi_Sync_Acked_Commits"]
    for i in range(2, 7):
        cluster.query(1, f"INSERT INTO native_data VALUES({i},REPEAT('x',8000))")
    cluster.caught_up(1, 2)
    assert cluster.master(1)["Semi_Sync_Acked_Commits"] > before
    assert cluster.query(2, "SELECT SUM(LENGTH(v)) AS n FROM native_data")[0]["n"] == 48000
    cluster.query(1, "SET GLOBAL repl_mode=async")


def systems_resources(cluster):
    import concurrent.futures
    mib = 1 << 20
    start(cluster, WB_BUFFER_POOL_PAGES=4096, WB_QUERY_MEM_LIMIT_MB=32,
          WB_EXECUTOR_MEMORY_TARGET=128, WB_REPL_APPLY_QUEUE_BYTES=65536,
          WB_REPL_CHUNK_BYTES=2*mib)
    def run(sql):
        return cluster.query(1, sql)

    run("SET PERSIST buffer_pool_pct=25, executor_memory_pct=25, query_mem_quota_pct=25")
    metrics = system_metrics(cluster)
    assert int(metrics["buffer_pool_pages"]) == 4096
    assert int(metrics["executor_memory_target_bytes"]) == 128*mib
    assert int(metrics["query_mem_limit_bytes"]) == 32*mib
    for key in ["buffer_pool_pct", "executor_memory_pct", "query_mem_quota_pct"]:
        assert metrics[key + "_overridden"] == "1"
    assert int(metrics["repl_next_chunk_bytes"]) == 65536
    run(f"SET GLOBAL repl_apply_queue_bytes={4*mib}")
    assert int(system_metrics(cluster)["repl_next_chunk_bytes"]) == 2*mib
    for name in ["wb_buffer_pool_pages", "wb_executor_memory_target_mb", "wb_query_mem_limit_mb"]:
        run(f"SET PERSIST {name}='AUTO'")
    metrics = system_metrics(cluster)
    assert int(metrics["buffer_pool_pages"]) == 12288
    assert int(metrics["executor_memory_target_bytes"]) == 192*mib
    assert int(metrics["query_mem_limit_bytes"]) == 48*mib
    # Group validation must compare the durable and running pairs separately.
    run("SET GLOBAL repl_max_connections=20")
    rejected(run, "SET PERSIST repl_mode=semi_sync, repl_semi_sync_wait_count=19", 1231)
    run("SET PERSIST_ONLY repl_max_connections=20, repl_mode=semi_sync, repl_semi_sync_wait_count=19")
    check_values(cluster, {"wb_repl_mode": "async"})
    run("SET GLOBAL repl_max_connections=2")
    rejected(run, "SET GLOBAL backup_workers=5, GLOBAL buffer_pool_io_threads=1, "
                  "GLOBAL repl_mode=semi_sync, GLOBAL repl_semi_sync_wait_count=3", 1231)
    assert int(system_metrics(cluster)["buffer_pool_io_threads"]) == int(metrics["buffer_pool_io_threads"])
    check_values(cluster, {"wb_backup_workers": 2, "wb_repl_mode": "async"})
    run("SET PERSIST_ONLY repl_mode=async")
    run("CREATE SEQUENCE positive")
    run("CREATE SEQUENCE negative INCREMENT BY -1 MINVALUE 1 MAXVALUE 999 START WITH 999")
    for i, batch in enumerate([2, 1, 20, 5]):
        run(f"SET GLOBAL sequence_wal_batch={batch}")
        assert run("SELECT NEXTVAL('positive') AS n")[0]["n"] == i+1
        assert run("SELECT NEXTVAL('negative') AS n")[0]["n"] == 999-i
    cluster.stop(1, crash=True)
    start(cluster, WB_BUFFER_POOL_PAGES=4096, WB_QUERY_MEM_LIMIT_MB=32, WB_EXECUTOR_MEMORY_TARGET=128)
    assert run("SELECT NEXTVAL('positive') AS n")[0]["n"] > 4
    assert run("SELECT NEXTVAL('negative') AS n")[0]["n"] < 996
    metrics = system_metrics(cluster)
    assert int(metrics["buffer_pool_pages"]) == 12288
    assert int(metrics["executor_memory_target_bytes"]) == 192*mib
    assert int(metrics["query_mem_limit_bytes"]) == 48*mib
    run("CREATE TABLE io_changes(id INT PRIMARY KEY, v INT)")
    def writer():
        with cluster.connect(1) as conn, conn.cursor() as cur:
            for i in range(50):
                cur.execute("INSERT INTO io_changes VALUES (%s,%s)", (i, i))
    def resize():
        with cluster.connect(1) as conn, conn.cursor() as cur:
            for n in [1, 4, 2, 5, 1]:
                cur.execute(f"SET GLOBAL buffer_pool_io_threads={n}, GLOBAL backup_workers={n}, "
                            f"GLOBAL event_workers={n}, GLOBAL workload_priority_enabled={n%2}")
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        jobs = [pool.submit(fn) for fn in [writer, resize, resize]]
        for job in jobs:
            job.result(timeout=60)
    restart(cluster)
    assert run("SELECT SUM(v) AS total FROM io_changes")[0]["total"] == sum(range(50))


def recovery_policies(cluster):
    mib = 1 << 20
    options = dict(WB_WAL_SEGMENT_BYTES="4M", WB_MEMORY_LIMIT="512M")
    start(cluster, **options)

    def run(sql):
        return cluster.query(1, sql)

    def layout(segment, reserve, floor):
        m = system_metrics(cluster)
        assert int(m["wal_segment_bytes"]) == segment*mib, m["wal_segment_bytes"]
        assert int(m["disk_write_floor_bytes"]) == floor*mib
        assert int(m["disk_recovery_reserve_bytes"]) == reserve*mib
        status = {r["Variable_name"]: int(r["Value"]) for r in run("SHOW GLOBAL STATUS LIKE 'Wb_disk_%'")}
        assert status["Wb_disk_recovery_reserve_armed"] == int(reserve > 0), status
        assert status["Wb_disk_cleanup_reserved_bytes"] == ((2*segment+32)*mib if reserve else 0)
        path = cluster.root / "1/system/disk-recovery.reserve"
        if reserve:
            stat = path.stat()
            assert stat.st_size == reserve*mib and stat.st_blocks*512 >= stat.st_size
        else:
            assert not path.exists()

    initial = dict(wb_memory_limit_mb=512, wb_repl_max_retained_bytes=16384*mib,
                   wb_repl_slot_timeout_ms=300000, wb_binlog_retention_bytes="AUTO",
                   wb_wal_segment_bytes=4*mib, wb_disk_recovery_reserve_bytes=2*mib)
    check_values(cluster, initial)
    layout(4, 2, 40)
    run("CREATE USER 'resource_limited'@'%' IDENTIFIED BY 'pw'")
    with cluster.connect(1, user="resource_limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in initial:
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1227)
    run("GRANT SYSTEM_VARIABLES_ADMIN ON *.* TO 'resource_limited'@'%'")
    with cluster.connect(1, user="resource_limited", password="pw", database=None) as conn, conn.cursor() as cur:
        for name in ["binlog_retention_bytes", "repl_max_retained_bytes", "repl_slot_timeout_ms"]:
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1142)
        for name in ["wal_segment_bytes", "disk_recovery_reserve_bytes"]:
            rejected(cur.execute, f"SET GLOBAL {name}=DEFAULT", 1227)
        rejected(cur.execute, "EXPLAIN SET GLOBAL binlog_retention_bytes=0", 1142)
    for name, invalid in [("memory_limit", 0), ("repl_slot_timeout_ms", 0),
                          ("wal_segment_bytes", 127), ("disk_recovery_reserve_bytes", -1),
                          ("repl_max_retained_bytes", -1), ("binlog_retention_bytes", -1)]:
        rejected(run, f"SET SESSION {name}=DEFAULT", 1229)
        rejected(run, f"SET PERSIST_ONLY {name}={invalid}", 1231)
    rejected(run, "SET GLOBAL memory_limit=256, GLOBAL repl_slot_timeout_ms=1", 1231)
    rejected(run, f"SET PERSIST wal_segment_bytes={16*mib}, disk_write_min_free_bytes={40*mib}", 1231)
    assert not run("SELECT * FROM performance_schema.persisted_variables")
    check_values(cluster, initial)
    run("CREATE TABLE phase6_rows(id INT PRIMARY KEY, v VARBINARY(8192))")
    run("INSERT INTO phase6_rows VALUES(1,REPEAT('x',8000))")
    run("SET PERSIST memory_limit=640")
    for cap in [384, 640]:
        run(f"SET GLOBAL wb_memory_limit={cap}")
        m = system_metrics(cluster)
        assert int(m["sql_memory_hard_limit_bytes"]) == cap*mib
        assert int(m["process_memory_hard_limit_bytes"]) == cap*mib*9//8
        assert int(m["buffer_pool_pages"]) == cap*mib//5//16384
    run("SET GLOBAL wb_buffer_pool_pages=4096")
    rejected(run, "SET GLOBAL memory_limit=32", 1231)
    rejected(run, "SET PERSIST memory_limit=32", 1231)
    assert system_metrics(cluster)["sql_memory_hard_limit_bytes"] == str(640*mib)
    run("SET GLOBAL wb_buffer_pool_pages='AUTO'")
    run("SET PERSIST repl_max_retained_bytes=5242880, repl_slot_timeout_ms=120000")
    run("SET PERSIST_ONLY binlog_retention_bytes=0")
    run(f"SET PERSIST wal_segment_bytes={8*mib}, disk_recovery_reserve_bytes={3*mib}")
    layout(8, 3, 48)
    for size in [2, 0, 3]:
        run(f"SET GLOBAL disk_recovery_reserve_bytes={size*mib}")
        layout(8, size, 48 if size else 0)
    run(f"SET GLOBAL disk_write_min_free_bytes={50*mib}")
    run(f"SET GLOBAL wal_segment_bytes={4*mib}, GLOBAL disk_write_min_free_bytes={36*mib}")
    layout(4, 3, 36)
    run("SET GLOBAL disk_write_min_free_bytes=DEFAULT")
    layout(4, 3, 40)
    # Refuse an allocation larger than the volume without touching the old file.
    impossible = (1 << 61)
    try:
        run(f"SET PERSIST disk_recovery_reserve_bytes={impossible}")
    except pymysql.MySQLError as err:
        assert "space" in str(err).lower(), err
    else:
        raise AssertionError("unbounded reserve accepted")
    layout(4, 3, 40)
    run("SET PERSIST_ONLY memory_limit_mb=512")
    check_values(cluster, {"wb_memory_limit_mb":640, "wb_binlog_retention_bytes":"AUTO"})
    run("INSERT INTO phase6_rows VALUES(2,REPEAT('y',8000))")
    cluster.stop(1, crash=True)
    start(cluster, **options)
    layout(8, 3, 48)
    check_values(cluster, dict(initial, wb_wal_segment_bytes=8*mib, wb_disk_recovery_reserve_bytes=3*mib,
                               wb_repl_max_retained_bytes=5*mib, wb_repl_slot_timeout_ms=120000,
                               wb_binlog_retention_bytes=0))
    assert run("SELECT SUM(LENGTH(v)) AS n FROM phase6_rows")[0]["n"] == 16000
    run("SET PERSIST memory_limit='AUTO'")
    run("SET PERSIST binlog_retention_bytes='AUTO'")
    restart(cluster, **options)
    check_values(cluster, {"wb_memory_limit_mb":"AUTO", "wb_binlog_retention_bytes":"AUTO"})
    for key in initial:
        run(f"RESET PERSIST {key}")
    restart(cluster, **options)
    layout(4, 2, 40)
    check_values(cluster, initial)


def retention_history(cluster):
    start(cluster, WB_LOG_BIN=1, WB_BINLOG_ROTATE_BYTES="1M", WB_BINLOG_RETENTION_HOURS=0)

    def run(sql):
        return cluster.query(1, sql)

    def files():
        return [r["Log_name"] for r in run("SHOW BINARY LOGS")]

    run("CREATE TABLE log_limits(id INT PRIMARY KEY, v VARBINARY(2048))")
    run("SET GLOBAL binlog_retention_bytes=8192")
    for i in range(12):
        run(f"INSERT INTO log_limits VALUES({i},REPEAT('x',1800))")
    assert int(files()[-1].split(".")[-1]) > 1
    run("SET GLOBAL binlog_retention_bytes='AUTO'")
    for _ in range(3):
        run("FLUSH BINARY LOGS")
    before = files()
    assert len(before) >= 3
    preview = json.loads(run("EXPLAIN SET GLOBAL binlog_retention_bytes=0")[0]["Retention_preview"])
    assert preview["additional_files"] == len(before)-1, preview
    assert files() == before
    rejected(run, "SET PERSIST binlog_retention_bytes=0", 1231)
    assert files() == before
    check_values(cluster, {"wb_binlog_retention_bytes":"AUTO"})
    assert not run("SELECT * FROM performance_schema.persisted_variables")
    run("SET PERSIST_ONLY binlog_retention_bytes=0")
    restart(cluster, WB_LOG_BIN=1, WB_BINLOG_RETENTION_HOURS=0)
    assert set(before).issubset(files())
    assert int(system_metrics(cluster)["binlog_retention_paused"]) == 1
    run("SET GLOBAL binlog_retention_bytes=DEFAULT")
    assert int(system_metrics(cluster)["binlog_retention_paused"]) == 0
    run("RESET PERSIST binlog_retention_bytes")
    assert run("SELECT COUNT(*) AS n FROM log_limits")[0]["n"] == 12


def key_source_reload(cluster):
    import os
    import signal
    if os.name != "posix":
        return
    root = cluster.root.resolve()
    source = root / "limits.cnf"
    # Let the server create the original mode-0600 ring and an envelope.
    start_with_file(cluster, "")
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        cur.execute("CREATE API KEY 'historical'")
        original = list(cur.fetchone().values())[6]
    cluster.stop(1)
    previous = root / "1/rest-keys.wodenbase"
    second = root / "prior.json"
    second.write_bytes(previous.read_bytes())
    second.chmod(0o600)
    key = root / "archive"
    key.write_text(os.urandom(32).hex())
    key.chmod(0o600)
    next_key = root / "archive-next"
    next_key.write_text(json.dumps({"keys": {"archive": key.read_text()}}))
    next_key.chmod(0o600)
    settings = {"WB_REST_ENCRYPT_KEY": "hex:" + os.urandom(32).hex()}

    def options(backup, old):
        return f"backup_key_file={backup}\n" + (f"rest_previous_keys_file={old}\n" if old else "")

    def hup(backup, old):
        n = int(system_metrics(cluster)["config_reload_attempts"])
        source.write_text("[wodenbase]\n" + options(backup, old))
        cluster.nodes[1].send_signal(signal.SIGHUP)
        cluster.until(lambda: int(system_metrics(cluster)["config_reload_attempts"]) > n)
        m = system_metrics(cluster)
        return tuple(int(m[k]) for k in ["config_reload_backup_keys_version",
                                         "config_reload_rest_previous_keys_version",
                                         "config_reload_failures"])

    start_with_file(cluster, options(key, previous), **settings)
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        def verify():
            cur.execute("SHOW API KEY 'historical'")
            if list(cur.fetchone().values())[6] != original:
                raise AssertionError("credential changed during key source reload")
        verify()
        assert hup(next_key, second) == (1, 1, 0)
        previous.unlink()
        key.unlink()
        verify()
        assert hup(next_key, None) == (2, 1, 1)
        verify()
        next_key.chmod(0o644)
        second.write_text("malformed")
        assert hup(next_key, second) == (2, 1, 2)
        verify()
        next_key.chmod(0o600)
        cur.execute("ALTER INSTANCE ROTATE API KEY MASTER KEY")
        assert hup(next_key, None) == (3, 2, 2)
        verify()
    cluster.stop(1, crash=True)
    start_with_file(cluster, options(next_key, None), **settings)
    with cluster.connect(1, ssl={"check_hostname": False}) as conn, conn.cursor() as cur:
        verify()
    persisted = root / "1/system/mysqld-auto.cnf"
    if persisted.exists():
        assert b"previous_keys_file" not in persisted.read_bytes()
        assert b"backup_key_file" not in persisted.read_bytes()


def recovery_failures(cluster):
    import concurrent.futures
    import random
    mib = 1 << 20
    start_with_file(cluster, "wb_memory_limit_mb=512\nwb_wal_segment_bytes=4M\n"
                    "wb_disk_recovery_reserve_bytes=2M\nwb_repl_slot_timeout_ms=4000\n"
                    "wb_repl_max_retained_bytes=16M\nwb_binlog_retention_bytes=1M\n")
    check_values(cluster, dict(wb_memory_limit_mb=512, wb_repl_slot_timeout_ms=4000,
                               wb_wal_segment_bytes=4*mib, wb_repl_max_retained_bytes=16*mib,
                               wb_disk_recovery_reserve_bytes=2*mib, wb_binlog_retention_bytes=mib))

    def run(sql):
        return cluster.query(1, sql)
    system = cluster.root / "1/system"
    before = system_metrics(cluster)
    staging = system / "mysqld-auto.cnf.tmp"
    staging.mkdir()
    try:
        for assignment in ["memory_limit=384", f"disk_recovery_reserve_bytes={3*mib}",
                           "wal_segment_bytes=65536", "repl_slot_timeout_ms=9000",
                           "binlog_retention_bytes='AUTO'"]:
            try:
                run("SET PERSIST " + assignment)
            except pymysql.MySQLError as exc:
                assert "persist" in str(exc).lower(), exc
            else:
                raise AssertionError(assignment)
    finally:
        staging.rmdir()
    after = system_metrics(cluster)
    for name in ["memory_limit_configured_bytes", "sql_memory_hard_limit_bytes", "buffer_pool_pages",
                 "wal_segment_bytes", "disk_write_floor_bytes", "disk_recovery_reserve_bytes"]:
        assert before[name] == after[name], name
    assert not run("SELECT * FROM performance_schema.persisted_variables")
    assert not (system / "disk-recovery.reserve.staged").exists()
    assert (system / "disk-recovery.reserve").stat().st_size == 2*mib
    run("CREATE TABLE live_wal(k INT PRIMARY KEY, body VARBINARY(8192))")
    run("SET GLOBAL wal_segment_bytes=65536")
    initial_id = int(system_metrics(cluster)["wal_active_segment_id"])
    rng = random.Random(2026)
    rows = [rng.randbytes(4096) for _ in range(128)]

    def write():
        with cluster.connect(1) as conn, conn.cursor() as cur:
            for n, body in enumerate(rows):
                cur.execute(f"INSERT INTO live_wal VALUES({n},UNHEX('{body.hex()}'))")

    def adjust():
        with cluster.connect(1) as conn, conn.cursor() as cur:
            for size in [131072, 65536, 262144, 65536]:
                cur.execute(f"SET GLOBAL wal_segment_bytes={size}")
                cur.execute("SET GLOBAL memory_limit=448")
                cur.execute("SET GLOBAL memory_limit=512")
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        jobs = [pool.submit(fn) for fn in (write, adjust)]
        for job in jobs:
            job.result(timeout=90)
    assert int(system_metrics(cluster)["wal_active_segment_id"]) > initial_id
    run("SET PERSIST wal_segment_bytes=131072, disk_recovery_reserve_bytes=0")
    cluster.stop(1, crash=True)
    start(cluster)
    assert not (system / "disk-recovery.reserve").exists()
    check_values(cluster, {"wb_wal_segment_bytes":131072, "wb_disk_recovery_reserve_bytes":0})
    assert [r["body"] for r in run("SELECT body FROM live_wal ORDER BY k")] == rows
    run(f"SET PERSIST disk_recovery_reserve_bytes={2*mib}")
    restart(cluster)
    assert (system / "disk-recovery.reserve").stat().st_size == 2*mib


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    for test in [
        binlog, semi_sync_aliases, replication_aliases, limits, sessions, services, outbound, native_backup,
        diagnostics, file_cache, workload, phase_two_settings, policy_concurrency, hnsw,
        hash_join_row, hash_join_vector, admission_startup, admission_settings, admission_sessions,
        admission_sequence, admission_replication, tuning_settings, tuning_requests,
        tuning_backup, tuning_plans, systems_settings, systems_resources, systems_replication,
        managed_reload,
        recovery_failures,
        key_source_reload,
        recovery_policies, retention_history,
    ]:
        with tempfile.TemporaryDirectory() as tmp:
            cluster = Cluster(args.binary, Path(tmp))
            try:
                test(cluster)
                print(test.__name__, "passed")
            finally:
                cluster.close()


if __name__ == "__main__":
    main()
