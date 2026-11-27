#!/usr/bin/env bash
# Evidence recorder for physical boot runs (implementation plan, Task 5).
#
#   sudo tests/physical/record.sh env     RUN_DIR
#   sudo tests/physical/record.sh boot    RUN_DIR LABEL --mac MAC [--upstream-ip IP] [--discovery]
#   sudo tests/physical/record.sh summary RUN_DIR
#
# Runs on the lab server, next to an installed diskora-server and
# diskora-dnsmasq (docs/lab/network-boot.md). It never changes the server
# configuration; it captures, asks the operator, checks and records.
#
#   env      server facts, digests, rendered dnsmasq config, and a hardware
#            record template (hardware.md) for the operator to fill in.
#   boot     one cold boot: packet capture on the boot interface while the
#            operator powers the client on, then the operator's verdict
#            (DISKORA_DIAG_READY on screen or not) and an optional screen
#            photo; then checks the capture with tests/boot/pcap_dhcp.py and
#            the boot listener's access log (the client's leased address
#            fetched the kernel and initrd, in full). With --discovery the
#            boot is a first, unassigned boot: success is the exit script,
#            and no artifacts are expected.
#   summary  results.jsonl as a Markdown table for the CHANGELOG.
#
# Inputs (environment): CONFIG (default /etc/diskora/diskora.toml),
# DISKORA (default: diskora on PATH).

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
PCAP_TOOL="$REPO/tests/boot/pcap_dhcp.py"
CONFIG=${CONFIG:-/etc/diskora/diskora.toml}
DISKORA=${DISKORA:-diskora}

die() {
    echo "record: $*" >&2
    exit 1
}

usage() {
    sed -n '4,6p' "$0" >&2
    exit 2
}

# Reads boot settings from the Diskora config: mode iface boot_address port
# kernel_path initrd_path.
read_config() {
    python3 - "$CONFIG" <<'EOF'
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    c = tomllib.load(f)
b = c.get("boot", {})
p = c.get("profiles", {}).get("linux-diagnostic", {})
print(b.get("mode", "disabled"), b.get("interface", "-"), b.get("boot_address", "-"),
      b.get("http_port", 8080), p.get("kernel", {}).get("path", "-"), p.get("initrd", {}).get("path", "-"))
EOF
}

load_config() {
    [ -r "$CONFIG" ] || die "cannot read $CONFIG (set CONFIG)"
    read -r MODE IFACE BOOT_IP HTTP_PORT KERNEL INITRD < <(read_config)
    [ "$MODE" != disabled ] || die "boot is disabled in $CONFIG"
}

ask() { # prompt -> REPLY (from the terminal, even under sudo)
    printf '%s' "$1" > /dev/tty
    IFS= read -r REPLY < /dev/tty
}

json_str() { python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$1"; }

cmd_env() {
    local run=$1
    load_config
    mkdir -p "$run"
    {
        echo "date_utc: $(date -u +%FT%TZ)"
        echo "server: $(uname -srmo)"
        grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release 2>/dev/null
        echo "boot: mode=$MODE interface=$IFACE boot_address=$BOOT_IP http_port=$HTTP_PORT"
        echo "nic: $(ethtool -i "$IFACE" 2>/dev/null | tr '\n' ' ')"
        echo "link: $(ip -br addr show dev "$IFACE" 2>/dev/null)"
        echo "dnsmasq: $(dnsmasq --version | head -n1)"
        echo "diskora: $("$DISKORA" --version 2>/dev/null || echo unknown)"
        echo "--- packages"
        dpkg-query -W dnsmasq-base ipxe busybox-static 2>/dev/null || true
        echo "--- sha256"
        sha256sum "$KERNEL" "$INITRD" "$(command -v "$DISKORA")" "$(command -v diskora-server)" 2>/dev/null || true
        local root
        root=$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb")).get("boot",{}).get("tftp_root","/var/lib/diskora/tftp"))' "$CONFIG")
        sha256sum "$root"/* 2>/dev/null || true
        echo "--- services"
        systemctl is-active diskora-server diskora-dnsmasq 2>/dev/null || true
    } > "$run/environment.txt" 2>&1
    "$DISKORA" --config "$CONFIG" boot dnsmasq-config > "$run/dnsmasq.conf" 2>&1 || true
    if [ ! -f "$run/hardware.md" ]; then
        cp "$REPO/docs/lab/templates/hardware-record.md" "$run/hardware.md"
        echo "wrote $run/hardware.md: fill it in for this client"
    fi
    touch "$run/results.jsonl"
    echo "recorded $run/environment.txt"
}

cmd_boot() {
    local run=$1 label=$2
    shift 2
    local mac="" upstream="" kind=diagnostic
    while [ $# -gt 0 ]; do
        case "$1" in
            --mac) mac=${2,,}; shift 2 ;;
            --upstream-ip) upstream=$2; shift 2 ;;
            --discovery) kind=discovery; shift ;;
            *) usage ;;
        esac
    done
    [ -n "$mac" ] || usage
    [[ "$label" =~ ^[A-Za-z0-9._-]+$ ]] || die "label: letters, digits, . _ - only"
    [ -f "$run/environment.txt" ] || die "run '$0 env $run' first"
    [ "$MODE" = proxy ] && [ -z "$upstream" ] && die "proxy mode: pass --upstream-ip (the segment's DHCP server)"
    local out="$run/$label"
    [ -e "$out" ] && die "$out exists; use a new label for each boot"
    mkdir -p "$out"

    local cursor
    cursor=$(journalctl -u diskora-server -n 0 --show-cursor 2>/dev/null | sed -n 's/^-- cursor: //p')
    tcpdump -ni "$IFACE" -s 0 -U -w "$out/boot.pcap" \
        "udp port 67 or udp port 68 or udp port 4011 or udp port 69 or tcp port $HTTP_PORT" \
        > "$out/tcpdump.log" 2>&1 &
    local cap=$!
    sleep 2
    kill -0 "$cap" 2>/dev/null || die "tcpdump did not start (see $out/tcpdump.log)"

    local started
    started=$(date +%s)
    echo "Capturing on $IFACE. Cold boot the client now: power it fully OFF, then ON." > /dev/tty
    if [ "$kind" = discovery ]; then
        ask "Press Enter when it shows 'Diskora: $mac has no boot assignment', or type 'fail' and Enter: "
    else
        ask "Press Enter when DISKORA_DIAG_READY is on its screen, or type 'fail' and Enter: "
    fi
    local verdict=passed
    [ "$REPLY" = "" ] || verdict=failed
    local observed=$(($(date +%s) - started))
    local note=""
    if [ "$verdict" = failed ]; then
        ask "Last stage seen on screen (e.g. 'PXE-E53', 'iPXE no script', 'kernel panic'): "
        note=$REPLY
    fi
    ask "Path of a photo/video of the screen (optional, Enter to skip): "
    local photo=""
    if [ -n "$REPLY" ]; then
        [ -f "$REPLY" ] || die "no such file: $REPLY"
        photo="$out/screen.${REPLY##*.}"
        cp "$REPLY" "$photo"
    fi
    sleep 2
    kill -INT "$cap" 2>/dev/null || true
    wait "$cap" 2>/dev/null || true

    if [ -n "$cursor" ]; then
        journalctl -u diskora-server -u diskora-dnsmasq --after-cursor "$cursor" -o short-iso-precise \
            > "$out/journal.txt" 2>&1 || true
    else
        journalctl -u diskora-server -u diskora-dnsmasq --since "@$started" -o short-iso-precise \
            > "$out/journal.txt" 2>&1 || true
    fi

    local pcap_args=(boot "$out/boot.pcap" --mode "$MODE" --diskora-ip "$BOOT_IP" --client-mac "$mac")
    [ -n "$upstream" ] && pcap_args+=(--upstream-ip "$upstream")
    [ "$kind" = diagnostic ] && pcap_args+=(--diag)
    local pcap_status=passed
    python3 "$PCAP_TOOL" "${pcap_args[@]}" > "$out/pcap-check.txt" 2>&1 || pcap_status=failed

    # The access log must show the leased address fetching both artifacts in
    # full. Lease addresses come from the capture.
    local http_status=n/a
    if [ "$kind" = diagnostic ]; then
        http_status=passed
        python3 "$REPO/tests/physical/artifacts_served.py" "$out/pcap-check.txt" "$out/journal.txt" \
            "$KERNEL" "$INITRD" > "$out/artifacts-check.txt" 2>&1 || http_status=failed
    fi
    local overall=passed
    [ "$verdict" = passed ] && [ "$pcap_status" = passed ] && [ "$http_status" != failed ] || overall=failed
    local detail
    detail=$(head -n1 "$out/pcap-check.txt" | grep '^{' || echo null)
    printf '{"label":%s,"kind":"%s","mac":"%s","result":"%s","operator_ready":"%s","pcap_checks":"%s","artifacts_served":"%s","operator_observed_s":%d,"note":%s,"photo":%s,"pcap":%s}\n' \
        "$(json_str "$label")" "$kind" "$mac" "$overall" "$verdict" "$pcap_status" "$http_status" "$observed" \
        "$(json_str "$note")" "$(json_str "${photo#"$run"/}")" "$detail" >> "$run/results.jsonl"
    echo "boot $label: $overall (operator: $verdict, capture: $pcap_status, artifacts: $http_status)"
    [ "$pcap_status" = passed ] || sed 's/^/  /' "$out/pcap-check.txt"
    [ "$http_status" != failed ] || sed 's/^/  /' "$out/artifacts-check.txt"
    [ "$overall" = passed ]
}

cmd_summary() {
    python3 - "$1/results.jsonl" <<'EOF'
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
print("| Boot | Kind | Client MAC | Result | Operator saw | Capture checks | Artifacts served | Lease (issuer) | Note |")
print("| --- | --- | --- | --- | --- | --- | --- | --- | --- |")
for r in rows:
    leases = ", ".join(f"{ip} ({src})" for ip, src in (r.get("pcap") or {}).get("leases", []))
    print(f"| {r['label']} | {r.get('kind', 'diagnostic')} | {r['mac']} | {r['result']} | {r['operator_ready']} | {r['pcap_checks']} "
          f"| {r['artifacts_served']} | {leases or '-'} | {r['note'] or '-'} |")
diag = [r for r in rows if r.get("kind", "diagnostic") == "diagnostic"]
passed = sum(r["result"] == "passed" for r in diag)
print(f"\n{passed}/{len(diag)} diagnostic boots passed.")
EOF
}

main() {
    [ $# -ge 2 ] || usage
    local cmd=$1
    shift
    case "$cmd" in
        env) [ $# -eq 1 ] || usage; [ "$(id -u)" -eq 0 ] || die "run as root"; cmd_env "$1" ;;
        boot) [ $# -ge 2 ] || usage; [ "$(id -u)" -eq 0 ] || die "run as root (tcpdump, journal)"
            load_config; cmd_boot "$@" ;;
        summary) [ $# -eq 1 ] || usage; cmd_summary "$1" ;;
        *) usage ;;
    esac
}

main "$@"
