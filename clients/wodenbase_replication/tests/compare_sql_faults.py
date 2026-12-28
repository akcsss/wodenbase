"""Fail-closed CLI, no-clobber publication, cancellation and result caps."""
import json
import os
import signal
import subprocess as sp
import time
from compare_sql import fixture, WR


def main():
    with fixture() as f:
        f.file.write_text("SELECT id FROM t")
        args = ["--from", "file", "--sql-file", f.file]
        path = f.root / "existing"
        path.write_text("keep")
        for invalid in (["--output", path], ["--threads", "8"], ["--runs", "0"],
                        ["--min-coverage", "NaN"], ["--regression-ratio", "inf"],
                        ["--dry-run"], ["--input", path], ["--min-ms", "1"],
                        ["--export-sql", path], ["--pfs-mode", "digest"]):
            p = sp.run(f.command + args + invalid, env=f.env, capture_output=True, timeout=5)
            assert p.returncode == 1 and not p.stdout, (invalid, p)
        assert path.read_text() == "keep"
        # A pair of concurrent publishers must leave exactly one complete report.
        shared = f.root / "shared.json"
        publishers = [sp.Popen(f.command + args + ["--output", shared], env=f.env,
                               stdout=sp.PIPE, stderr=sp.PIPE) for _ in range(2)]
        try:
            for publisher in publishers:
                assert not publisher.communicate(timeout=10)[0]
            assert sorted(p.returncode for p in publishers) == [0, 1]
            assert json.loads(shared.read_text())["summary"]["selected"] == 1
        finally:
            for publisher in publishers:
                if publisher.poll() is None:
                    publisher.kill()
                    publisher.wait()
        config = f.root / "compare.toml"
        config.write_text(f"""[source]
database="{f.db}"
port=1
[target]
port=1
[compare-sql]
runs=45
seed=99
""")
        preview = sp.run([WR, "compare-sql", "--config", config, *args, "--runs", "23", "-p"],
                         stdin=sp.DEVNULL, capture_output=True, check=True, timeout=5)
        report = json.loads(preview.stdout)
        assert report["config"]["runs"] == 23 and report["config"]["seed"] == 99
        r = f.run(*args, "--max-duration-s", "1", "--runs", "1000", "--execute", status=1)
        assert not r["complete"] and not r["environment"]
        f.file.write_bytes(b"SELECT id FROM t;\xff")
        assert not f.run(*args, "--execute", status=1)["complete"]
        f.file.write_text("SELECT id FROM t;\n"*101)
        assert not f.run(*args, "--execute", status=1)["complete"]
        f.file.write_text("SELECT id FROM t;\n"*5)
        p = sp.Popen(f.command + args + ["--runs", "100", "--execute"], env=f.env,
                     stdout=sp.PIPE, stderr=sp.PIPE, text=True)
        try:
            for line in p.stderr:
                if "measure," in line:
                    break
            started = time.monotonic()
            p.send_signal(signal.SIGINT)
            output, err = p.communicate(timeout=4)
            assert time.monotonic() - started < 3 and p.returncode == 1, err
            assert not json.loads(output)["complete"] and "cancelled" in err, err
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
        f.file.write_text("SELECT a.id FROM t a,t b,t c,t d,t e,t f,t g,t h")
        report = f.run(*args, "--execute", "--timeout-ms", "20000", status=1)
        assert not report["complete"] and "budget" in report["error"], report["error"]
        f.file.write_text("SELECT COUNT(*) FROM t a,t b,t c,t d,t e,t f,t g,t h,t i,t j,t k,t l")
        report = f.run(*args, "--execute", "--timeout-ms", "300", status=1)
        assert not report["complete"] or report["samples"][0]["verdict"] == "execution_error"
        f.file.write_text("SELECT id FROM t")
        assert f.run(*args, "--execute")["summary"]["comparable"] == 1
        # Keep row count and byte length constant. Only the second validation
        # digest can distinguish the changed value from the original one.
        f.file.write_text("SELECT v FROM t WHERE id=1")
        cmd = f.command.copy()
        cmd[cmd.index("--max-qps") + 1] = "40"
        with sp.Popen(cmd + args + ["--execute"], env=f.env, stdout=sp.PIPE,
                      stderr=sp.PIPE, text=True) as p:
            for line in p.stderr:
                if "measure," in line:
                    f.query("wb", f"UPDATE {f.db}.t SET v='CHANGED_VALUE' WHERE id=1")
                    break
            output, err = p.communicate(timeout=10)
            assert p.returncode == 1, err
            sample = json.loads(output)["samples"][0]
            assert sample["verdict"] == "unstable" and sample["phase"] == "validate_after"
            assert "paired_ratio" not in sample
        print("compare-sql budgets, cancellation and error reporting passed")


if __name__ == "__main__":
    main()
