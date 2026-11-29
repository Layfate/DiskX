#!/usr/bin/env python3
"""Summarize a Diskora soak run (soak.jsonl from tests/storage/rehearse.sh
with SOAK_MINUTES set, or the same format from a lab run) and decide whether
it passed.

Each line is one boot cycle:

  {"cycle": 1, "t": 312.4, "ok": true, "failures": [],
   "boot_seconds": {"uefi": 17, "legacy": 9},
   "server": {"rss_kb": 23100, "fds": 41, "cpu_ticks": 812},
   "helper": {"rss_kb": 9800, "fds": 12, "cpu_ticks": 301},
   "pool": {"data_percent": 3.1, "metadata_percent": 10.2},
   "catalog_bytes": 405504, "diskora_lvs": 7, "lio_targets": 0}

Usage: summarize.py soak.jsonl [--max-rss-growth-mib 64] [--max-fd-growth 16]
                               [--max-pool-growth 1.0] [--min-hours 0]

Prints a JSON summary; exits 1 if any check fails.
"""

from __future__ import annotations

import argparse
import json
import statistics
import sys


def load(lines):
    cycles = []
    for n, line in enumerate(lines, 1):
        line = line.strip()
        if not line:
            continue
        try:
            cycles.append(json.loads(line))
        except json.JSONDecodeError as err:
            raise ValueError(f"line {n}: {err}") from err
    return cycles


def window(values, fraction=0.1, skip=0):
    """The first and last `fraction` of `values` (at least one each), after
    skipping `skip` warm-up entries."""
    values = values[skip:] if len(values) > skip else values
    k = max(1, int(len(values) * fraction))
    return values[:k], values[-k:]


def percentile(values, p):
    if not values:
        return None
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, round(p / 100 * (len(ordered) - 1))))
    return ordered[idx]


def summarize(cycles, max_rss_growth_mib=64.0, max_fd_growth=16, max_pool_growth=1.0, min_hours=0.0):
    checks = []

    def check(name, ok, **detail):
        checks.append({"check": name, "passed": bool(ok), **detail})

    if not cycles:
        check("cycles", False, reason="no cycles recorded")
        return {"passed": False, "cycles": 0, "checks": checks}

    hours = cycles[-1].get("t", 0) / 3600
    failed = [c["cycle"] for c in cycles if not c.get("ok")]
    check("duration", hours >= min_hours, hours=round(hours, 2), required=min_hours)
    check("every-cycle-ok", not failed, failed_cycles=failed[:20], failed_count=len(failed))

    # Warm-up: caches, connection pools and SQLite settle in the first cycles.
    skip = min(3, max(0, len(cycles) - 2))
    for proc in ("server", "helper"):
        rss = [c[proc]["rss_kb"] for c in cycles if c.get(proc, {}).get("rss_kb") is not None]
        if rss:
            first, last = window(rss, skip=skip)
            growth_mib = (statistics.median(last) - statistics.median(first)) / 1024
            check(f"{proc}-memory-bounded", growth_mib <= max_rss_growth_mib,
                  first_median_mib=round(statistics.median(first) / 1024, 1),
                  last_median_mib=round(statistics.median(last) / 1024, 1),
                  growth_mib=round(growth_mib, 1), limit_mib=max_rss_growth_mib,
                  max_mib=round(max(rss) / 1024, 1))
        fds = [c[proc]["fds"] for c in cycles if c.get(proc, {}).get("fds") is not None]
        if fds:
            first, last = window(fds, skip=skip)
            growth = max(last) - max(first)
            check(f"{proc}-descriptors-bounded", growth <= max_fd_growth,
                  first_max=max(first), last_max=max(last), growth=growth, limit=max_fd_growth)

    pool = [c["pool"]["data_percent"] for c in cycles if c.get("pool", {}).get("data_percent") is not None]
    if pool:
        growth = pool[-1] - pool[0]
        check("pool-returns-to-baseline", growth <= max_pool_growth,
              first=pool[0], last=pool[-1], growth=round(growth, 2), limit=max_pool_growth)
    lvs = [c["diskora_lvs"] for c in cycles if c.get("diskora_lvs") is not None]
    if lvs:
        check("no-volume-leak", lvs[-1] <= lvs[0], first=lvs[0], last=lvs[-1], max=max(lvs))
    targets = [c["lio_targets"] for c in cycles if c.get("lio_targets") is not None]
    if targets:
        leaked = [c["cycle"] for c in cycles if c.get("lio_targets", 0) > 0]
        check("no-export-leak", not leaked, cycles_with_exports_left=leaked[:20])

    boots = {}
    for c in cycles:
        for client, secs in (c.get("boot_seconds") or {}).items():
            if secs is not None:
                boots.setdefault(client, []).append(secs)
    boot_stats = {
        client: {"count": len(v), "p50": percentile(v, 50), "p95": percentile(v, 95), "max": max(v)}
        for client, v in sorted(boots.items())
    }
    cpu = {}
    for proc in ("server", "helper"):
        ticks = [c[proc]["cpu_ticks"] for c in cycles if c.get(proc, {}).get("cpu_ticks") is not None]
        if len(ticks) >= 2 and cycles[-1].get("t", 0) > cycles[0].get("t", 0):
            span = cycles[-1]["t"] - cycles[0]["t"]
            # USER_HZ is 100 on Linux.
            cpu[proc] = {"percent_of_one_core": round((ticks[-1] - ticks[0]) / 100 / span * 100, 3)}

    passed = all(c["passed"] for c in checks)
    return {
        "passed": passed,
        "cycles": len(cycles),
        "hours": round(hours, 2),
        "boot_seconds": boot_stats,
        "cpu": cpu,
        "checks": checks,
    }


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("path")
    ap.add_argument("--max-rss-growth-mib", type=float, default=64.0)
    ap.add_argument("--max-fd-growth", type=int, default=16)
    ap.add_argument("--max-pool-growth", type=float, default=1.0)
    ap.add_argument("--min-hours", type=float, default=0.0)
    args = ap.parse_args(argv)
    with open(args.path, encoding="utf-8") as f:
        cycles = load(f)
    summary = summarize(cycles, args.max_rss_growth_mib, args.max_fd_growth,
                        args.max_pool_growth, args.min_hours)
    json.dump(summary, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0 if summary["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
