#!/usr/bin/env python3
"""Cross-process sysvar regressions. Requires PyMySQL and a built server."""
import argparse
from pathlib import Path
import tempfile

import pymysql

from test_release_wal_audit_20261207 import Cluster


def start(cluster, **options):
    cluster.launch(
        1, WB_LOG_BIN=1, WB_MEMORY_TARGET="768M", WB_TOKIO_WORKERS=2,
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
    options = dict(WB_SYNC_BINLOG=2, WB_BINLOG_ROTATE_BYTES=1048576,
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
    cluster.query(1, "RESET PERSIST")
    restart(cluster, **options)
    check_values(cluster, initial)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    for test in [binlog]:
        with tempfile.TemporaryDirectory() as tmp:
            cluster = Cluster(args.binary, Path(tmp))
            try:
                test(cluster)
                print(test.__name__, "passed")
            finally:
                cluster.close()


if __name__ == "__main__":
    main()
