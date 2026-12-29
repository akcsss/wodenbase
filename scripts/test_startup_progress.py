#!/usr/bin/env python3
"""Exercise startup index diagnostics against a disposable local instance."""
import argparse
from pathlib import Path
import tempfile

from test_release_wal_audit_20261207 import Cluster


def check(binary, mode):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        cluster = Cluster(binary, root)
        log = root / "node-1.log"
        indexes = root / "1" / "objects" / "indexes"

        def launch():
            cluster.launch(1, WB_STARTUP_VALIDATION=mode, WB_MEMORY_TARGET="768M",
                           WB_DISK_RECOVERY_RESERVE_BYTES=2097152)

        try:
            launch()
            with cluster.connect(1) as db, db.cursor() as cur:
                for i in range(16):
                    cur.execute(f"CREATE TABLE empty_{i}(id INT PRIMARY KEY, k INT, KEY ix(k))")
                empty_paths = set(indexes.glob("*/*/*.idx"))
                assert len(empty_paths) == 32, empty_paths
                cur.execute("CREATE TABLE populated(id INT PRIMARY KEY, k INT, KEY ix(k))")
                cur.execute("INSERT INTO populated VALUES (1,5),(2,9)")
            cluster.stop(1)
            # CREATE now materializes both trees. Simulate missing derived
            # files on empty heaps independently of the populated table.
            paths = sorted(set(indexes.glob("*/*/*.idx")) - empty_paths)
            assert len(paths) == 2, paths
            for path in empty_paths:
                path.unlink()
            paths[0].unlink()
            paths[1].write_bytes(b"")
            start = log.stat().st_size
            launch()
            output = log.read_bytes()[start:].decode(errors="replace")
            notices = [s for s in output.splitlines() if "index startup rebuild required at" in s]
            assert len(notices) == 2, notices
            for path in paths:
                assert any(str(path.relative_to(root / "1")) in s for s in notices), notices
            assert output.count("initialized 32 missing indexes on 16 empty heaps") == 1, output
            assert set(indexes.glob("*/*/*.idx")) == empty_paths.union(paths)
            assert cluster.query(1, "SELECT id FROM populated FORCE INDEX(ix) WHERE k=9") == [{"id": 2}]
            cluster.query(1, "INSERT INTO empty_0 VALUES(8,12)")
            assert cluster.query(1, "SELECT id FROM empty_0 FORCE INDEX(ix) WHERE k=12") == [{"id": 8}]
            cluster.stop(1)
            start = log.stat().st_size
            launch()
            output = log.read_bytes()[start:].decode(errors="replace")
            assert "index startup rebuild required at" not in output, output
            assert "missing indexes on" not in output, output
            print(f"{mode}: empty index summary, missing and truncated trees, second restart OK")
        finally:
            cluster.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    for validation in ("auto", "full"):
        check(args.binary, validation)
