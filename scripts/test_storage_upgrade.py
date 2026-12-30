#!/usr/bin/env python3
"""Check real v9/v15 clean and crashed directories against the current release."""
import argparse
import os
from pathlib import Path
import struct
import subprocess
import tempfile
import zlib

ROOT = Path(__file__).resolve().parents[1]


def build_driver(target, output):
    lib = target / "libwodenbase.rlib"
    if not lib.is_file():
        raise FileNotFoundError(f"Build the release library first: {lib}")
    subprocess.run([
        "rustc", "--edition=2021", "-C", "opt-level=3",
        "-L", f"dependency={target / 'deps'}", "--extern", f"wodenbase={lib}",
        ROOT / "scripts/storage_upgrade_fixture.rs", "-o", output,
    ], cwd=ROOT, check=True)


def control(directory):
    raw = (directory / "system/storage.control").read_bytes()
    assert len(raw) == 128 and zlib.crc32(raw[:124]) == int.from_bytes(raw[124:], "little")
    return raw


def undo_versions(directory):
    versions = []
    for segment in (directory / "system/undo").rglob("undo-*.seg"):
        seen = set()
        data = segment.read_bytes()
        assert data[:8] == b"MYUNDO1\0"
        pos = 64
        while pos + 24 <= len(data) and any(data[pos:pos + 4]):
            magic, length, checksum = struct.unpack_from("<III", data, pos)
            assert magic == 0x4d554652
            payload = data[pos+24:pos+24+length]
            assert len(payload) == length and zlib.crc32(payload) == checksum
            seen.add(payload[0])
            pos += 24 + length
        versions.append(seen)
    return versions


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--legacy-release", type=Path, required=True)
    parser.add_argument("--release", type=Path, default=ROOT / "target/release")
    args = parser.parse_args()
    env = dict(os.environ, WB_DURABILITY="strict", WB_UNDO_RETENTION_MS="86400000",
               WB_LOB_REUSE_UNCHANGED="on", WB_STARTUP_VALIDATION="full", WB_UNDO_WRITE_SHARDS="1")
    with tempfile.TemporaryDirectory(prefix="wb-storage-upgrade-") as tmp:
        old, current = Path(tmp)/"legacy", Path(tmp)/"current"
        build_driver(args.legacy_release.resolve(), old)
        build_driver(args.release.resolve(), current)
        for case, setup, setup_exit, migrate, migrate_exit in [
            ("clean", "seed", 0, "upgrade", 0),
            ("crashed", "legacy-crash", 86, "mixed-crash", 87),
            ("prepared", "prepare", 88, "resolve", 0),
        ]:
            directory = Path(tmp) / case

            def run(driver, mode, expected=0):
                result = subprocess.run([driver, directory, mode], env=env)
                if result.returncode != expected:
                    raise RuntimeError(f"{mode} exited {result.returncode}, expected {expected}")

            run(old, setup, setup_exit)
            prior = control(directory)
            assert prior[24:40] == bytes(16)
            assert set().union(*undo_versions(directory)) == {15}
            run(current, migrate, migrate_exit)
            after = control(directory)
            assert after[40:56] == prior[40:56] and after[56:88] != prior[56:88]
            assert struct.unpack_from("<QQ", after, 24) == (1, 1)
            assert {15, 19} in undo_versions(directory)
            run(old, "reject")
            assert control(directory) == after
            for _ in range(2):
                run(current, "verify")
                assert control(directory) == after
            run(current, "finish")
            run(old, "reject")
            print(f"PASS {directory.name}: mixed row versions, undo v15+v19, rollback and restart")


if __name__ == "__main__":
    main()
