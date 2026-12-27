"""Offline checks for bounded Zone Map inspection and repair."""

import io
import json
import unittest
from contextlib import redirect_stdout
from unittest.mock import Mock, patch

import zone_map_repair as repair


class ZoneMapRepairTests(unittest.TestCase):
    def test_ranges_stream_and_preserve_gaps(self):
        self.assertEqual(list(repair.ranges([], 2)), [])
        self.assertEqual(list(repair.ranges([3, 4, 5, 8, 9], 2)),
                         [(3, 4), (5, 5), (8, 9)])

        def zones():
            yield from range(17)
            self.fail("first batch consumed the remaining preview")

        self.assertEqual(next(repair.ranges(zones(), 16)), (0, 15))

    def test_preview_shares_budget_and_counts_each_zone_once(self):
        heaps = {sid: ("db", "t", sid, None, 1, 4, 200, "", "", "")
                 for sid in (1, 2)}
        windows = []

        def inspect(cursor, schema, table, sid, lo, hi):
            windows.append((sid, lo, hi))
            return {z: [("a", "UNKNOWN"), ("b", "MISSING")]
                    for z in range(lo, hi + 1)}

        output = io.StringIO()
        with patch.object(repair, "inspect_storage", return_value=heaps), \
                patch.object(repair, "inspect_zones", side_effect=inspect), \
                redirect_stdout(output):
            repair.run(Mock(), "db", "t", 3, 33, 4, 8, False)
        self.assertEqual(windows, [(1, 3, 18), (1, 19, 19), (2, 3, 18)])
        rows = [json.loads(line) for line in output.getvalue().splitlines()]
        self.assertEqual([row["targets"] for row in rows], [17, 16])
        self.assertEqual(rows[0]["nominal_heap_pages"], 68)
        self.assertEqual(rows[0]["columns"], [["a", "UNKNOWN", 17], ["b", "MISSING", 17]])

    def test_missing_evidence_stops_before_first_repair(self):
        heaps = {1: ("db", "t", 1, None, 1, 4, 12, "", "", "")}
        cursor = Mock()
        with patch.object(repair, "inspect_storage", return_value=heaps), \
                patch.object(repair, "inspect_zones", return_value={0: [("a", "UNKNOWN")]}):
            with self.assertRaisesRegex(ValueError, "unavailable or hidden"):
                repair.run(cursor, "db", "t", 0, 3, 4, 8, True)
        cursor.execute.assert_not_called()
