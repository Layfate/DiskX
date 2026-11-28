#!/usr/bin/env bash
# Runs the read-only system-disk workload several times and keeps every raw
# result (BENCHMARKS.md, "Method").
#
#   sudo benchmarks/run-fio.sh --device /dev/sdX --label cache-off-cold [--runs 5] [--runtime 60]
#
# Each run writes benchmarks/results/<label>/<UTC timestamp>/run-<n>.json;
# environment.txt records the versions and the device. The summary is printed
# at the end (benchmarks/summarize.py). The label names the condition being
# measured; compare two labels with:
#
#   benchmarks/summarize.py --compare benchmarks/results/<a>/<ts> benchmarks/results/<b>/<ts>
#
# The script only reads from the device. Server-side state (cache attached or
# detached, cold or warm) is the operator's to set up before each label; see
# BENCHMARKS.md.

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
DEVICE=""
LABEL=""
RUNS=5
RUNTIME=60
DROP=0

usage() {
    sed -n '2,16p' "$0" >&2
    exit 2
}

while [ $# -gt 0 ]; do
    case "$1" in
        --device) DEVICE=$2; shift 2 ;;
        --label) LABEL=$2; shift 2 ;;
        --runs) RUNS=$2; shift 2 ;;
        --runtime) RUNTIME=$2; shift 2 ;;
        --drop-caches) DROP=1; shift ;;
        *) usage ;;
    esac
done
if [ -z "$DEVICE" ] || [ -z "$LABEL" ]; then usage; fi
[ -b "$DEVICE" ] || { echo "not a block device: $DEVICE" >&2; exit 1; }
case "$LABEL" in *[!A-Za-z0-9._-]*) echo "label: letters, digits, . _ - only" >&2; exit 1 ;; esac
[ "$RUNS" -ge 1 ] 2>/dev/null || usage
command -v fio >/dev/null || { echo "fio is not installed" >&2; exit 1; }

OUT=$REPO/benchmarks/results/$LABEL/$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$OUT"
{
    echo "date_utc: $(date -u +%FT%TZ)"
    echo "label: $LABEL"
    echo "host: $(uname -srmo)"
    grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release 2>/dev/null || true
    echo "fio: $(fio --version)"
    echo "device: $DEVICE ($(blockdev --getsize64 "$DEVICE") bytes)"
    echo "device_path: $(readlink -f "$DEVICE")"
    echo "runs: $RUNS, runtime: ${RUNTIME}s, drop_caches: $DROP"
    echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //')"
    echo "memory: $(grep MemTotal /proc/meminfo)"
} > "$OUT/environment.txt"

for n in $(seq "$RUNS"); do
    if [ "$DROP" -eq 1 ]; then
        sync
        echo 3 > /proc/sys/vm/drop_caches
    fi
    echo "run $n/$RUNS ($LABEL)" >&2
    DEVICE=$DEVICE RUNTIME=$RUNTIME fio --output-format=json \
        "$REPO/benchmarks/fio/system-disk-read.fio" > "$OUT/run-$n.json"
done

python3 "$REPO/benchmarks/summarize.py" "$OUT"
echo "raw results: $OUT" >&2
