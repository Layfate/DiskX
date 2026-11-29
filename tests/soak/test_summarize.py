#!/usr/bin/env python3
"""Tests for tests/soak/summarize.py."""

import json
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import summarize  # noqa: E402


def cycle(n, rss=20000, fds=40, ok=True, pool=3.0, lvs=7, targets=0, uefi=17, legacy=9):
    return {
        "cycle": n,
        "t": n * 60.0,
        "ok": ok,
        "failures": [] if ok else ["uefi: no DISKORA_SAN_READY"],
        "boot_seconds": {"uefi": uefi if ok else None, "legacy": legacy},
        "server": {"rss_kb": rss, "fds": fds, "cpu_ticks": n * 10},
        "helper": {"rss_kb": 9000, "fds": 12, "cpu_ticks": n * 3},
        "pool": {"data_percent": pool, "metadata_percent": 10.0},
        "catalog_bytes": 400000,
        "diskora_lvs": lvs,
        "lio_targets": targets,
    }


def by_name(summary):
    return {c["check"]: c for c in summary["checks"]}


class SummarizeTest(unittest.TestCase):
    def test_a_steady_run_passes(self):
        s = summarize.summarize([cycle(n) for n in range(1, 101)])
        self.assertTrue(s["passed"], s)
        self.assertEqual(s["cycles"], 100)
        self.assertEqual(s["boot_seconds"]["uefi"]["p50"], 17)
        self.assertAlmostEqual(s["cpu"]["server"]["percent_of_one_core"], 0.167, places=2)

    def test_a_failed_cycle_fails_the_run(self):
        cycles = [cycle(n) for n in range(1, 21)]
        cycles[7] = cycle(8, ok=False)
        s = summarize.summarize(cycles)
        self.assertFalse(s["passed"])
        self.assertEqual(by_name(s)["every-cycle-ok"]["failed_cycles"], [8])

    def test_memory_growth_beyond_the_limit_fails(self):
        cycles = [cycle(n, rss=20000 + n * 1500) for n in range(1, 101)]
        s = summarize.summarize(cycles)
        self.assertFalse(by_name(s)["server-memory-bounded"]["passed"])
        # A warm-up rise in the first cycles alone is not growth.
        cycles = [cycle(n, rss=80000 if n <= 3 else 20000) for n in range(1, 101)]
        self.assertTrue(by_name(summarize.summarize(cycles))["server-memory-bounded"]["passed"])

    def test_descriptor_leak_fails(self):
        s = summarize.summarize([cycle(n, fds=40 + n) for n in range(1, 101)])
        self.assertFalse(by_name(s)["server-descriptors-bounded"]["passed"])

    def test_leaked_volumes_exports_and_pool_space_fail(self):
        s = summarize.summarize([cycle(n, lvs=7 + n // 10, pool=3.0 + n * 0.05) for n in range(1, 51)])
        checks = by_name(s)
        self.assertFalse(checks["no-volume-leak"]["passed"])
        self.assertFalse(checks["pool-returns-to-baseline"]["passed"])
        s = summarize.summarize([cycle(n, targets=1 if n == 5 else 0) for n in range(1, 11)])
        self.assertEqual(by_name(s)["no-export-leak"]["cycles_with_exports_left"], [5])

    def test_minimum_duration(self):
        s = summarize.summarize([cycle(n) for n in range(1, 11)], min_hours=168)
        self.assertFalse(by_name(s)["duration"]["passed"])

    def test_empty_and_malformed_input(self):
        self.assertFalse(summarize.summarize([])["passed"])
        with self.assertRaises(ValueError):
            summarize.load(['{"cycle": 1}', "not json"])

    def test_main_exit_code(self):
        import tempfile

        with tempfile.NamedTemporaryFile("w", suffix=".jsonl", delete=False) as f:
            for n in range(1, 11):
                f.write(json.dumps(cycle(n)) + "\n")
            path = f.name
        try:
            out = sys.stdout
            sys.stdout = open(os.devnull, "w")
            try:
                self.assertEqual(summarize.main([path]), 0)
                self.assertEqual(summarize.main([path, "--min-hours", "1"]), 1)
            finally:
                sys.stdout.close()
                sys.stdout = out
        finally:
            os.unlink(path)


if __name__ == "__main__":
    unittest.main()
