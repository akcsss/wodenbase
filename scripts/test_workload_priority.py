#!/usr/bin/env python3
"""Real-client DML fallback, cancellation, timeout and cursor admission regression.

Uses only the requested binary and new local data under --output. Requires the
PyMySQL, mysql-connector-python and cryptography pins in requirements.txt.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import threading
import time

import mysql.connector
import pymysql

from bench_workload_priority import Server, connect, free_port, statement


def rejected_startup_options(binary, root):
    cases = [{"WB_WORKLOAD_HIGH_COST_LIMIT": value} for value in ("NaN", "inf", "-1")]
    cases += [{"WB_WORKLOAD_HIGH_COST_LIMIT": "10000"},
              {"WB_WORKLOAD_HIGH_COST_LIMIT": "10001", "WB_WORKLOAD_PRIORITY_ENABLED": "off"}]
    results = []
    for index, options in enumerate(cases):
        env = {key: value for key, value in os.environ.items() if not key.startswith("WB_")}
        env.update(options)
        result = subprocess.run([str(binary), "--host", "127.0.0.1", "--port", str(free_port()),
                                 "--data-dir", str(root / f"invalid-config-{index}")],
                                env=env, capture_output=True, timeout=10)
        output = result.stdout + result.stderr
        (root / f"invalid-config-{index}.log").write_bytes(output)
        assert result.returncode != 0 and b"workload" in output.lower(), (options, result.returncode, output)
        results.append({"options": options, "exit_code": result.returncode})
    return results


def wait_for(predicate, description, seconds=5):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.02)
    raise AssertionError(description)


def status(connection):
    with connection.cursor() as cursor:
        return {key.lower(): int(value) for key, value in
                statement(cursor, "SHOW GLOBAL STATUS LIKE 'Wb_workload_%'")}


def connection_id(connection):
    with connection.cursor() as cursor:
        return statement(cursor, "SELECT CONNECTION_ID()")[0][0]


def execute_async(connection, sql, args=None):
    result = []

    def run():
        try:
            with connection.cursor() as cursor:
                result.append(("ok", statement(cursor, sql, args)))
        except pymysql.MySQLError as error:
            result.append(("error", error.args[0]))

    thread = threading.Thread(target=run, daemon=True)
    thread.start()
    return thread, result


def kill(admin, query_id):
    with admin.cursor() as cursor:
        statement(cursor, f"KILL QUERY {int(query_id)}")


def check_upsert_fallback(admin, writer, writer_id):
    # The first COM_QUERY publishes the text shape. On a cache hit the
    # compiled DML path declines ON DUPLICATE KEY UPDATE after admission.
    with writer.cursor() as cur:
        statement(cur, "CREATE TABLE wl_upsert(batch_id VARCHAR(64), group_id VARCHAR(32), "
                       "run_id VARCHAR(64) UNIQUE, PRIMARY KEY(batch_id, group_id))")
    sql = ("INSERT /*Data-Replication*/ INTO test.wl_upsert (batch_id, group_id, run_id) "
           "VALUES ('batch','one',%s),('batch',%s,%s) "
           "ON DUPLICATE KEY UPDATE run_id=VALUES(run_id)")
    before = status(admin)
    for values in (("a", "two", "b"), ("c", "three", "d")):
        thread, result = execute_async(writer, sql, values)
        thread.join(5)
        if thread.is_alive():
            snapshot = status(admin)
            kill(admin, writer_id)
            thread.join(3)
            raise AssertionError(f"upsert stalled during admission: {snapshot}")
        assert result and result[0][0] == "ok", result
    after = status(admin)
    # The two uncosted upserts and the status probe itself all use HIGH.
    for key in ("classified", "completed"):
        counter = "wb_workload_high_" + key
        assert after[counter] - before[counter] == 3, (before, after)
    for key in ("active", "queued", "cancelled"):
        counter = "wb_workload_high_" + key
        assert after[counter] == before[counter], (before, after)
    with admin.cursor() as cur:
        assert ("test",) in statement(cur, "SHOW DATABASES")
        assert ("test",) in statement(cur, "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA")
        rows = statement(cur, "SELECT group_id,run_id FROM wl_upsert ORDER BY group_id")
        assert rows == (("one", "c"), ("three", "d"), ("two", "b")), rows
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    root = args.output.resolve()
    root.mkdir(parents=True, exist_ok=False)
    rejected = rejected_startup_options(args.binary.resolve(), root)
    server = Server(args.binary.resolve(), root / "data", root / "server.log", True,
                    overrides={"WB_BLOCKING_POOL_SIZE": "4", "WB_BLOCKING_POOL_MAX": "4",
                               "WB_TXN_ADMISSION": "1", "WB_PARALLEL_DEGREE": "64",
                               "WB_WORKLOAD_HIGH_COST_LIMIT": "50",
                               "WB_WORKLOAD_NORMAL_COST_LIMIT": "100"})
    connections = []
    active = []
    report = {"rejected_startup_options": rejected}
    try:
        admin, owner, queued = [connect(server.port) for _ in range(3)]
        connections += [admin, owner, queued]
        owner_id, queued_id = connection_id(owner), connection_id(queued)
        report["upsert_fallback"] = check_upsert_fallback(admin, owner, owner_id)
        with admin.cursor() as cur:
            statement(cur, "CREATE TABLE wl_cursor(id INT PRIMARY KEY, v INT, payload VARCHAR(64))")
            statement(cur, "INSERT INTO wl_cursor SELECT n,IF(MOD(n,7)=0,NULL,n),'cursor payload' FROM generate_series(1,20000) g(n)")
            statement(cur, "ANALYZE TABLE wl_cursor")
            scan = "SELECT /*+ NO_PARALLEL */ * FROM wl_cursor"
            explain = json.loads(statement(cur, "EXPLAIN FORMAT=JSON " + scan)[0][0])
            assert explain["query_block"]["workload"]["priority"] == "LOW", explain
            report["cursor_explain"] = explain["query_block"]["workload"]
            # Use the same connection and plan across both live transitions.
            statement(cur, "SET GLOBAL wb_workload_priority_enabled=OFF")
            before = status(admin)["wb_workload_low_classified"]
            assert len(statement(cur, scan)) == 20000
            assert status(admin)["wb_workload_low_classified"] == before
            statement(cur, "SET GLOBAL wb_workload_priority_enabled=ON")
            assert len(statement(cur, scan)) == 20000
            assert status(admin)["wb_workload_low_classified"] == before + 1
        # A large startup degree used to serialize even NO_PARALLEL scans.
        # Hold two LOW queries open, then finish a third before either releases.
        slow = "SELECT /*+ NO_PARALLEL */ SUM(SLEEP(0.01)) FROM wl_cursor"

        def start_holder(holder):
            holder_id = connection_id(holder)
            thread, _ = execute_async(holder, slow)
            active.append((thread, holder_id))
            wait_for(lambda: status(admin)["wb_workload_low_active"] == len(active),
                     f"LOW scan {len(active)} stalled despite available workers")

        more = [connect(server.port) for _ in range(2)]
        connections.extend(more)
        start_holder(owner)
        start_holder(more[0])
        completed = status(admin)["wb_workload_low_completed"]
        with queued.cursor() as cur:
            started = time.monotonic()
            probe = scan.replace("NO_PARALLEL", "NO_PARALLEL MAX_EXECUTION_TIME(5000)")
            assert len(statement(cur, probe)) == 20000
            report["overlapping_low_seconds"] = time.monotonic() - started
        binary = mysql.connector.connect(host="127.0.0.1", port=server.port, user="root", password="root",
                                         database="test", autocommit=True, use_pure=True)
        try:
            with binary.cursor(prepared=True) as cur:
                cur.execute(probe)
                assert len(cur.fetchall()) == 20000
        finally:
            binary.close()
        assert all(thread.is_alive() for thread, _ in active)
        overlap = status(admin)
        assert overlap["wb_workload_low_active"] == 2, overlap
        assert overlap["wb_workload_low_completed"] == completed + 2, overlap
        # Neither nonlocking worker read may pin the only writer permit.
        with queued.cursor() as cur:
            statement(cur, "BEGIN")
            assert statement(cur, "SELECT v FROM wl_cursor WHERE id=1 FOR UPDATE") == ((1,),)
            statement(cur, "UPDATE wl_cursor SET v=2 WHERE id=1")
            statement(cur, "COMMIT")
            assert statement(cur, "SELECT v FROM wl_cursor WHERE id=1") == ((2,),)
        assert all(thread.is_alive() for thread, _ in active)
        start_holder(more[1])

        # All three non-HIGH workers are now occupied. Exercise genuine
        # capacity waits, including cancellation and the reserved HIGH path.
        second, outcome = execute_async(queued, scan)
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 1, "LOW did not queue at the worker ceiling")
        with admin.cursor() as cur:
            started = time.monotonic()
            assert statement(cur, "SELECT 1") == ((1,),)
            assert ("wl_cursor",) in statement(cur, "SHOW TABLES")
            assert statement(cur, "SELECT SLEEP(0.01)") == ((0,),)
            report["high_probe_seconds"] = time.monotonic() - started
        assert report["high_probe_seconds"] < 2
        kill(admin, queued_id)
        second.join(3)
        assert not second.is_alive() and outcome == [("error", 1317)], outcome
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 0, "KILL leaked queued admission")
        report["queued_kill"] = outcome

        started = time.monotonic()
        with queued.cursor() as cur:
            try:
                statement(cur, "SELECT /*+ MAX_EXECUTION_TIME(100) NO_PARALLEL */ * FROM wl_cursor")
                raise AssertionError("queued timeout did not fail")
            except pymysql.MySQLError as error:
                assert error.args[0] == 3024, error
        report["queued_timeout_seconds"] = time.monotonic() - started
        assert report["queued_timeout_seconds"] < 2
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 0, "timeout leaked queued admission")

        lost = connect(server.port)
        connections.append(lost)
        disconnected, outcome = execute_async(lost, scan)
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 1, "disconnect request did not queue")
        lost._sock.shutdown(socket.SHUT_RDWR)
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 0, "lost peer retained queued admission")
        disconnected.join(3)
        assert not disconnected.is_alive()
        report["queued_disconnect"] = outcome

        for tls in (False, True):
            lost = pymysql.connect(host="127.0.0.1", port=server.port, user="root", password="root",
                                   database="test", autocommit=True, read_timeout=10,
                                   ssl={"check_hostname": False} if tls else None,
                                   ssl_disabled=not tls)
            connections.append(lost)
            assert isinstance(lost._sock, ssl.SSLSocket) == tls
            disconnected, outcome = execute_async(lost, scan)
            wait_for(lambda: status(admin)["wb_workload_low_queued"] == 1, "buffered disconnect did not queue")
            # A queued client can send QUIT before FIN. TLS encrypts these
            # bytes; EOF detection must work without reading either protocol.
            lost._sock.sendall(b"\x01\x00\x00\x00\x01")
            lost._sock.shutdown(socket.SHUT_WR)
            wait_for(lambda: status(admin)["wb_workload_low_queued"] == 0, "buffered peer FIN retained admission")
            disconnected.join(3)
            assert not disconnected.is_alive()
            report["queued_buffered_disconnect_tls" if tls else "queued_buffered_disconnect_plain"] = outcome

        for thread, query_id in active:
            kill(admin, query_id)
            thread.join(3)
            assert not thread.is_alive()
        active.clear()
        wait_for(lambda: status(admin)["wb_workload_low_active"] == 0, "active cancellation leaked admission")

        binary = mysql.connector.connect(host="127.0.0.1", port=server.port, user="root", password="root",
                                         database="test", autocommit=True, use_pure=True)
        try:
            prepared = binary.cmd_stmt_prepare(scan.encode())
            result = binary.cmd_stmt_execute(prepared["statement_id"], flags=1)
            columns = result["columns"] if isinstance(result, dict) else result[1]
            eof = result["eof"] if isinstance(result, dict) else result[2]
            assert eof["status_flag"] & 0x40, result
            wait_for(lambda: status(admin)["wb_workload_low_active"] == 0, "idle cursor pinned active admission")
            with admin.cursor() as cur:
                assert len(statement(cur, scan)) == 20000
            binary.cmd_stmt_fetch(prepared["statement_id"], rows=3)
            fetched, _ = binary.get_rows(binary=True, columns=columns)
            assert len(fetched) == 3, fetched
            binary.cmd_stmt_close(prepared["statement_id"])
            report["cursor_fetch_rows"] = len(fetched)
        finally:
            binary.close()
        wait_for(lambda: status(admin)["wb_workload_low_active"] == 0, "cursor close leaked active admission")
        wait_for(lambda: status(admin)["wb_workload_low_queued"] == 0, "cursor close leaked queued admission")
        report["final_status"] = status(admin)
        (root / "result.json").write_text(json.dumps(report, indent=2))
        print(json.dumps(report, indent=2))
    finally:
        for thread, query_id in active:
            try:
                kill(admin, query_id)
            except Exception:
                pass
            thread.join(3)
        for connection in connections:
            try:
                connection.close()
            except Exception:
                pass
        server.close()


if __name__ == "__main__":
    main()
