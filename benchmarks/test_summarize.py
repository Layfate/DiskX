#!/usr/bin/env python3
"""Tests for benchmarks/summarize.py, on synthetic fio JSON."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import summarize  # noqa: E402


def fio_run(iops: float, p99_us: float, error: int = 0) -> dict:
    def job(name: str) -> dict:
        return {
            "jobname": name,
            "error": error,
            "read": {
                "iops": iops,
                "bw_bytes": iops * 4096,
                "clat_ns": {
                    "percentile": {
                        "50.000000": p99_us * 500,
                        "95.000000": p99_us * 900,
                        "99.000000": p99_us * 1000,
                        "99.900000": p99_us * 2000,
                    }
                },
            },
        }

    return {"jobs": [job("randread-4k-qd1"), job("seqread-1m")]}


def write_runs(directory: Path, runs: list[dict]) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    for n, run in enumerate(runs, 1):
        (directory / f"run-{n}.json").write_text(json.dumps(run))
    return directory


class SummarizeTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_median_and_range_per_job(self):
        d = write_runs(self.root / "a", [fio_run(i, 100) for i in (100, 300, 200, 500, 400)])
        data = summarize.load(d)
        self.assertEqual(sorted(data), ["randread-4k-qd1", "seqread-1m"])
        self.assertEqual(data["seqread-1m"]["iops"], [100, 300, 200, 500, 400])
        self.assertAlmostEqual(data["seqread-1m"]["p99_us"][0], 100.0)
        text = summarize.summary(d)
        self.assertIn("| randread-4k-qd1 | 5 | 300 (100–500)", text)

    def test_runs_are_read_in_numeric_order(self):
        d = write_runs(self.root / "a", [fio_run(i, 100) for i in range(1, 12)])
        self.assertEqual(summarize.load(d)["seqread-1m"]["iops"], [float(i) for i in range(1, 12)])

    def test_compare_requires_every_run_better(self):
        base = write_runs(self.root / "base", [fio_run(100 + i, 200 - i) for i in range(5)])
        better = write_runs(self.root / "better", [fio_run(200 + i, 100 - i) for i in range(5)])
        text = summarize.compare(base, better)
        self.assertIn("| randread-4k-qd1 | IOPS | 102 | 202 | +98.0% | yes |", text)
        self.assertIn("| randread-4k-qd1 | p99 µs | 198 | 98.0 | -50.5% | yes |", text)
        self.assertNotIn("not a qualifying", text)

        overlap = write_runs(self.root / "overlap", [fio_run(v, 150) for v in (90, 300, 300, 300, 300)])
        self.assertIn("| IOPS | 102 | 300 | +194.1% | no |", summarize.compare(base, overlap))

    def test_few_runs_are_flagged(self):
        base = write_runs(self.root / "base", [fio_run(100, 100)] * 3)
        cand = write_runs(self.root / "cand", [fio_run(110, 90)] * 5)
        self.assertIn("not a qualifying comparison", summarize.compare(base, cand))

    def test_failed_job_and_empty_dir_are_errors(self):
        bad = write_runs(self.root / "bad", [fio_run(100, 100, error=5)])
        with self.assertRaises(SystemExit):
            summarize.load(bad)
        (self.root / "empty").mkdir()
        with self.assertRaises(SystemExit):
            summarize.load(self.root / "empty")


if __name__ == "__main__":
    unittest.main()
