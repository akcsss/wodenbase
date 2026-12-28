"""Run with slow_query_log=ON, log_output=TABLE,FILE, long_query_time=0 and history_long enabled."""
from compare_sql import fixture


def main():
    with fixture() as f:
        # MySQL's CSV log uses the producer session time zone on some releases.
        f.query("mysql", f"""SET SESSION time_zone='+00:00'; USE {f.db};
            SELECT id FROM t WHERE id=3;
            SELECT id FROM t WHERE id=3;
            SELECT id FROM t WHERE id=4;
            SELECT 1;
            SHOW TABLES;
            EXPLAIN SELECT * FROM t;
            SELECT id FROM t WHERE v='{"a"*1500}';""")
        for mode in ("history-long", "digest"):
            args = ("--from", "pfs", "--pfs-mode", mode, "--rank", "count")
            r = f.run(*args)
            assert r["collection"]["skipped"]["TRUNCATED_TEXT"] >= 1, r
            s = r["samples"]
            if mode == "digest":
                assert len(s) == 1 and s[0]["observed_count"] == 3, r
                assert r["summary"]["coverage_basis"] == "template_proxy"
            else:
                assert [q["observed_count"] for q in s] == [2, 1], r
        history = f.run("--from", "pfs", "--pfs-mode", "history-long",
                        "--rank", "count", "--top", "1", "--execute")
        assert history["summary"]["comparable"] == 2, history["summary"]
        export = f.root / "selected.sql"
        r = f.run("--from", "slow-table", "--rank", "count", "--top", "1",
                  "--export-sql", export)
        assert r["summary"]["selected"] == 2, r
        assert "id=3" in export.read_text() and "id=4" in export.read_text()
        assert "EXPLAIN" not in export.read_text()
        r = f.run("--from", "file", "--sql-file", export, "--execute")
        assert r["summary"]["comparable"] == 2
        for source in ("pfs", "slow-table"):
            r = f.run("--from", source, "--top", "1", "--rank", "count", "--execute")
            assert r["summary"]["comparable"] >= 1, r
        slow = f.root / "slow.log"
        header = """# Time: 2026-12-01T01:02:03.123456Z
# User@Host: reader[reader] @ localhost []  Id: 7
# Query_time: 0.016293  Lock_time: 0.000005 Rows_sent: 1  Rows_examined: 1
"""
        stamp = "SET timestamp=1796086923;\n"
        first = header + "use " + f.db + ";\n" + stamp + "SELECT id\nFROM t WHERE id=1;\n"
        second = header + stamp + "SELECT id FROM t WHERE id=2;\n"
        slow.write_text(first + second + header + stamp + "SET @x=1;\n")
        args = ["--from", "slow-file", "--slow-log-file", slow]
        r = f.run(*args, "--since", "2026-12-01T01:02:03.123456Z", "--min-ms", "16", "--execute")
        assert r["summary"]["comparable"] == 2 and r["samples"][0]["historical_ps"] == 16293000000
        f.run(*args, "--until", "2026-12-01T01:02:03.123456Z", status=1)
        f.run(*args, "--min-ms", "17", status=1)
        slow.write_text(first + second.rstrip(";\n"))
        assert not f.run(*args, "--execute", status=1)["complete"]
        print("compare-sql collection passed")


if __name__ == "__main__":
    main()
