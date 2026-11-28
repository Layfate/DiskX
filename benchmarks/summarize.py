#!/usr/bin/env python3
"""Summarize fio JSON runs: the median across runs of each metric, with the
spread, per fio job. Optionally compare two result directories.

    benchmarks/summarize.py RESULT_DIR
    benchmarks/summarize.py --compare BASELINE_DIR CANDIDATE_DIR

A result directory holds run-<n>.json files written by run-fio.sh. Medians
across runs are compared, never single runs; a comparison also reports
whether every candidate run beat every baseline run, so one lucky run cannot
carry a claim. Standard library only.
"""

from __future__ import annotations

import argparse
import json
import statistics
import sys
from pathlib import Path

# (key, label, unit, higher_is_better)
METRICS = [
    ("iops", "IOPS", "", True),
    ("bw_mib_s", "MiB/s", "", True),
    ("p50_us", "p50", "µs", False),
    ("p95_us", "p95", "µs", False),
    ("p99_us", "p99", "µs", False),
]


def job_metrics(job: dict) -> dict[str, float]:
    read = job["read"]
    pct = read.get("clat_ns", {}).get("percentile", {})

    def at(q: str) -> float:
        for key, value in pct.items():
            if abs(float(key) - float(q)) < 1e-6:
                return value / 1000.0
        return float("nan")

    return {
        "iops": float(read["iops"]),
        "bw_mib_s": float(read["bw_bytes"]) / (1024 * 1024),
        "p50_us": at("50"),
        "p95_us": at("95"),
        "p99_us": at("99"),
    }


def load(directory: Path) -> dict[str, dict[str, list[float]]]:
    """job name -> metric -> one value per run."""
    runs = sorted(directory.glob("run-*.json"), key=lambda p: int(p.stem.split("-")[1]))
    if not runs:
        raise SystemExit(f"{directory}: no run-*.json files")
    out: dict[str, dict[str, list[float]]] = {}
    for path in runs:
        data = json.loads(path.read_text())
        for job in data["jobs"]:
            if job.get("error"):
                raise SystemExit(f"{path}: job {job['jobname']} failed: error {job['error']}")
            per_job = out.setdefault(job["jobname"], {k: [] for k, *_ in METRICS})
            for key, value in job_metrics(job).items():
                per_job[key].append(value)
    return out


def fmt(value: float) -> str:
    if value != value:  # NaN
        return "-"
    return f"{value:,.0f}" if value >= 100 else f"{value:,.1f}"


def summary(directory: Path) -> str:
    data = load(directory)
    lines = [f"# {directory}", ""]
    lines.append("| job | runs | " + " | ".join(f"{label} {unit}".strip() for _, label, unit, _ in METRICS) + " |")
    lines.append("| --- | --- |" + " --- |" * len(METRICS))
    for job, metrics in data.items():
        cells = []
        for key, *_ in METRICS:
            values = metrics[key]
            med = statistics.median(values)
            cells.append(f"{fmt(med)} ({fmt(min(values))}–{fmt(max(values))})")
        lines.append(f"| {job} | {len(metrics['iops'])} | " + " | ".join(cells) + " |")
    lines += ["", "Median across runs, with the range in parentheses."]
    return "\n".join(lines)


def compare(baseline: Path, candidate: Path) -> str:
    a, b = load(baseline), load(candidate)
    lines = [f"# {candidate} vs {baseline}", ""]
    lines.append("| job | metric | baseline | candidate | change | every run better |")
    lines.append("| --- | --- | --- | --- | --- | --- |")
    for job in a:
        if job not in b:
            continue
        for key, label, unit, higher in METRICS:
            va, vb = a[job][key], b[job][key]
            ma, mb = statistics.median(va), statistics.median(vb)
            if ma != ma or mb != mb or ma == 0:
                continue
            change = (mb - ma) / ma * 100
            better = min(vb) > max(va) if higher else max(vb) < min(va)
            lines.append(
                f"| {job} | {label} {unit}".rstrip()
                + f" | {fmt(ma)} | {fmt(mb)} | {change:+.1f}% | {'yes' if better else 'no'} |"
            )
    if len(next(iter(a.values()))["iops"]) < 5 or len(next(iter(b.values()))["iops"]) < 5:
        lines += ["", "Fewer than five runs on one side: not a qualifying comparison (BENCHMARKS.md)."]
    return "\n".join(lines)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("dirs", nargs="+", type=Path)
    parser.add_argument("--compare", action="store_true", help="compare BASELINE_DIR and CANDIDATE_DIR")
    args = parser.parse_args(argv)
    if args.compare:
        if len(args.dirs) != 2:
            parser.error("--compare takes exactly two directories")
        print(compare(args.dirs[0], args.dirs[1]))
    else:
        for d in args.dirs:
            print(summary(d))
            print()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
