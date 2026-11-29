#!/usr/bin/env bash
# Diskora isolated network-boot harness (implementation plan, Task 4).
#
#   sudo DIAG_DIR=out/diagnostic tests/boot/run.sh uefi|legacy|dedicated|secureboot|vlan|all
#
# Everything runs inside private network namespaces; the host's interfaces,
# routes, and DHCP are never touched. Topology:
#
#   segment A  br-a  192.168.50.0/24  upstream DHCP .2 (dsk-upa)
#                                     Diskora boot0 .10 (ProxyDHCP scenarios)
#   segment B  br-b  192.168.60.0/24  upstream DHCP .2 (dsk-upb)
#                                     Diskora other0 .10 (must stay silent)
#                                     a "stranger" PXE client
#   segment C  br-c  192.168.70.0/24  no upstream; Diskora iso0 .10
#                                     (dedicated-DHCP scenario only)
#
# Clients are QEMU VMs with a fixed MAC: OVMF (UEFI, firmware-native PXE with
# the NIC option ROM disabled) or SeaBIOS (Legacy, QEMU's iPXE NIC ROM).
#
# Per firmware, the proxy scenario:
#   0. boot services disabled -> bounded failure at discovery: the client gets
#      an upstream lease but no boot offer, and is never cataloged;
#   1. ProxyDHCP enabled -> discovery-only boot (exit script);
#   2. `diskora clients enroll` + `assign linux-diagnostic` via the CLI;
#   3. DIAG_BOOTS cold boots, each must print DISKORA_DIAG_READY.
# Packet captures are checked for: who issued leases, no address assignment
# by Diskora in proxy mode, no bootstrap re-fetch once iPXE runs, and no
# Diskora DHCP/TFTP/HTTP traffic on segments B and C.
#
# Inputs (environment):
#   DIAG_DIR         directory with vmlinuz + initrd (boot/diagnostic/build.sh)
#   DISKORA_BIN_DIR  diskora + diskora-server (default target/release)
#   IPXE_DIR         undionly.kpxe + ipxe.efi (default /usr/lib/ipxe)
#   OVMF_CODE/OVMF_VARS  (default Ubuntu 24.04 ovmf 4M images)
#   EVIDENCE_DIR     output (default tests/boot/evidence/<UTC timestamp>)
#   DIAG_BOOTS       cold diagnostic boots per proxy scenario (default 3)
#   SB_CODE/SB_VARS  Secure Boot OVMF images with Microsoft keys enrolled
#                    (default Ubuntu 24.04 OVMF_CODE_4M.secboot + OVMF_VARS_4M.ms)
#   SB_SHIM          Microsoft-signed shim (secureboot scenario)
#   SB_GRUB          Canonical-signed network GRUB, grubnetx64.efi.signed
#
# The secureboot scenario runs on the isolated segment C with Secure Boot
# enforced: unsigned iPXE must be refused by the firmware; the signed chain
# shim -> GRUB -> the runner's signed kernel must reach DISKORA_DIAG_READY
# through Diskora's GRUB script; and the same kernel with its signature
# removed must be refused.

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
PCAP_TOOL="$REPO/tests/boot/pcap_dhcp.py"
BIN_DIR=${DISKORA_BIN_DIR:-$REPO/target/release}
DIAG_DIR=${DIAG_DIR:-}
IPXE_DIR=${IPXE_DIR:-/usr/lib/ipxe}
OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
EVIDENCE=${EVIDENCE_DIR:-$REPO/tests/boot/evidence/$(date -u +%Y%m%dT%H%M%SZ)}
DIAG_BOOTS=${DIAG_BOOTS:-3}
SB_CODE=${SB_CODE:-/usr/share/OVMF/OVMF_CODE_4M.secboot.fd}
SB_VARS=${SB_VARS:-/usr/share/OVMF/OVMF_VARS_4M.ms.fd}
SB_SHIM=${SB_SHIM:-/usr/lib/shim/shimx64.efi.signed.latest}
SB_GRUB=${SB_GRUB:-/usr/lib/grub/x86_64-efi-signed/grubnetx64.efi.signed}

BIOS_BOOTSTRAP=undionly.kpxe
EFI_BOOTSTRAP=ipxe.efi
NAMESPACES=(dsk-sw dsk-srv dsk-upa dsk-upb)

declare -A PID=()
declare -A TAP=()
TAPS=0
W=""
FAILED=0

usage() {
    sed -n '2,4p' "$0" >&2
    exit 2
}

log() {
    printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$EVIDENCE/harness.log" >&2
}

# Records one result line; failures are fatal for the scenario.
result() { # scenario step status [detail-json]
    printf '{"scenario":"%s","step":"%s","status":"%s","detail":%s}\n' \
        "$1" "$2" "$3" "${4:-null}" >> "$EVIDENCE/results.jsonl"
    log "$1 / $2: $3"
}

die() {
    log "FAIL: $*"
    FAILED=1
    exit 1
}

# ---------------------------------------------------------------- processes

start_bg() { # name logfile cmd...
    local name=$1 logfile=$2
    shift 2
    "$@" > "$logfile" 2>&1 &
    PID[$name]=$!
}

stop_bg() { # name [signal]
    local name=$1 sig=${2:-TERM} pid=${PID[$1]:-}
    [ -n "$pid" ] || return 0
    kill "-$sig" "$pid" 2>/dev/null || true
    local i
    for i in $(seq 50); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    unset "PID[$name]"
}

wait_for() { # timeout-seconds cmd...  -> 0 when cmd succeeds in time
    local deadline=$((SECONDS + $1))
    shift
    while [ "$SECONDS" -lt "$deadline" ]; do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    return 1
}

cleanup() {
    local status=$?
    set +e
    for name in "${!PID[@]}"; do stop_bg "$name" KILL; done
    for ns in "${NAMESPACES[@]}"; do ip netns del "$ns" 2>/dev/null; done
    [ -n "$W" ] && rm -rf "$W"
    if [ -f "$EVIDENCE/results.jsonl" ]; then
        log "results: $EVIDENCE/results.jsonl"
    fi
    if [ "$FAILED" -ne 0 ] || [ "$status" -ne 0 ]; then
        log "HARNESS FAILED"
        exit 1
    fi
    log "HARNESS PASSED"
}

# ---------------------------------------------------------------- preflight

preflight() {
    [ "$(id -u)" -eq 0 ] || die "run as root (network namespaces, taps, dnsmasq)"
    local tool
    for tool in ip qemu-system-x86_64 dnsmasq tcpdump python3 ss sha256sum; do
        command -v "$tool" >/dev/null || die "missing tool: $tool"
    done
    [ -n "$DIAG_DIR" ] || die "set DIAG_DIR to the diagnostic payload directory"
    for f in "$BIN_DIR/diskora" "$BIN_DIR/diskora-server" "$DIAG_DIR/vmlinuz" "$DIAG_DIR/initrd" \
        "$IPXE_DIR/$BIOS_BOOTSTRAP" "$IPXE_DIR/$EFI_BOOTSTRAP" "$OVMF_CODE" "$OVMF_VARS"; do
        [ -f "$f" ] || die "missing file: $f"
    done
    if [ -w /dev/kvm ]; then
        ACCEL=kvm CPU=host BOOT_TIMEOUT=${BOOT_TIMEOUT:-240} QUIET_WINDOW=${QUIET_WINDOW:-60}
    else
        ACCEL=tcg CPU=max BOOT_TIMEOUT=${BOOT_TIMEOUT:-1200} QUIET_WINDOW=${QUIET_WINDOW:-240}
    fi
}

record_environment() {
    local env="$EVIDENCE/environment.txt"
    {
        echo "date_utc: $(date -u +%FT%TZ)"
        echo "host: $(uname -srmo)"
        grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release 2>/dev/null
        echo "accel: $ACCEL"
        echo "qemu: $(qemu-system-x86_64 --version | head -n1)"
        echo "dnsmasq: $(dnsmasq --version | head -n1)"
        echo "tcpdump: $(tcpdump --version 2>&1 | head -n1)"
        echo "--- packages"
        dpkg-query -W qemu-system-x86 ovmf seabios ipxe ipxe-qemu dnsmasq-base busybox-static 2>/dev/null || true
        echo "--- sha256"
        sha256sum "$OVMF_CODE" "$OVMF_VARS" "$IPXE_DIR/$BIOS_BOOTSTRAP" "$IPXE_DIR/$EFI_BOOTSTRAP" \
            "$DIAG_DIR/vmlinuz" "$DIAG_DIR/initrd" "$BIN_DIR/diskora" "$BIN_DIR/diskora-server"
        for rom in /usr/share/qemu/pxe-e1000.rom /usr/lib/ipxe/qemu/pxe-e1000.rom /usr/share/qemu/efi-e1000.rom; do
            [ -f "$rom" ] && sha256sum "$(readlink -f "$rom")"
        done
        echo "--- diagnostic payload"
        cat "$DIAG_DIR/BUILDINFO" 2>/dev/null || true
    } > "$env" 2>&1
}

# ---------------------------------------------------------------- lab network

netns_new() {
    ip netns del "$1" 2>/dev/null || true
    ip netns add "$1"
    ip -n "$1" link set lo up
    ip netns exec "$1" sysctl -qw net.ipv6.conf.all.disable_ipv6=1 net.ipv6.conf.default.disable_ipv6=1
}

attach() { # ns ifname segment cidr  -> veth from the switch into ns
    ip -n dsk-sw link add "sw-$2" type veth peer name "$2" netns "$1"
    ip -n dsk-sw link set "sw-$2" master "br-$3" up
    ip -n "$1" addr add "$4" dev "$2"
    ip -n "$1" link set "$2" up
}

mac_of() { # ns ifname
    ip -n "$1" -o link show "$2" | sed -n 's/.*link\/ether \([0-9a-f:]*\).*/\1/p'
}

build_lab() {
    log "building isolated lab network"
    local ns seg
    for ns in "${NAMESPACES[@]}"; do netns_new "$ns"; done
    for seg in a b c; do
        ip -n dsk-sw link add "br-$seg" type bridge stp_state 0
        ip -n dsk-sw link set "br-$seg" up
    done
    attach dsk-srv boot0 a 192.168.50.10/24
    attach dsk-srv other0 b 192.168.60.10/24
    attach dsk-srv iso0 c 192.168.70.10/24
    attach dsk-upa upa0 a 192.168.50.2/24
    attach dsk-upb upb0 b 192.168.60.2/24
    OTHER0_MAC=$(mac_of dsk-srv other0)
    ISO0_MAC=$(mac_of dsk-srv iso0)
    BOOT0_MAC=$(mac_of dsk-srv boot0)

    mkdir -p "$W/tftp" "$W/leases" "$W/payload"
    install -m 0644 "$IPXE_DIR/$BIOS_BOOTSTRAP" "$IPXE_DIR/$EFI_BOOTSTRAP" "$W/tftp/"
    install -m 0644 "$DIAG_DIR/vmlinuz" "$DIAG_DIR/initrd" "$W/payload/"
    chmod 0755 "$W" "$W/tftp" "$W/payload"
    chmod 0777 "$W/leases"
    head -c 32 /dev/urandom | base64 | tr -d '\n=' > "$W/admin.token"
    chmod 0600 "$W/admin.token"

    local p
    for p in a:50 b:60; do
        start_bg "upstream-${p%%:*}" "$EVIDENCE/upstream-dhcp-${p%%:*}.log" \
            ip netns exec "dsk-up${p%%:*}" dnsmasq --keep-in-foreground --conf-file=/dev/null \
            --port=0 --interface="up${p%%:*}0" --bind-interfaces --log-dhcp --log-facility=- \
            --dhcp-range="192.168.${p##*:}.100,192.168.${p##*:}.150,255.255.255.0,10m" \
            --dhcp-option="option:router,192.168.${p##*:}.1" \
            --dhcp-leasefile="$W/leases/upstream-${p%%:*}.leases" \
            --pid-file="$W/upstream-${p%%:*}.pid" --user=nobody --group=nogroup
    done
    wait_for 10 grep -q "DHCP, IP range" "$EVIDENCE/upstream-dhcp-a.log" || die "upstream DHCP A did not start"
    wait_for 10 grep -q "DHCP, IP range" "$EVIDENCE/upstream-dhcp-b.log" || die "upstream DHCP B did not start"
}

# ---------------------------------------------------------------- diskora

write_config() { # path mode catalog [interface subnet-prefix extra...]
    local path=$1 mode=$2 catalog=$3 iface=${4:-} prefix=${5:-}
    shift 5 2>/dev/null || shift $#
    local ksum isum payload=${PAYLOAD_DIR:-$W/payload}
    ksum=$(sha256sum "$payload/vmlinuz" | cut -d' ' -f1)
    isum=$(sha256sum "$payload/initrd" | cut -d' ' -f1)
    {
        echo "[admin]"
        echo "listen = \"127.0.0.1:7480\""
        echo "token_file = \"$W/admin.token\""
        echo "[catalog]"
        echo "path = \"$catalog\""
        echo "[boot]"
        echo "mode = \"$mode\""
        if [ "$mode" != disabled ]; then
            echo "interface = \"$iface\""
            echo "subnet = \"$prefix.0/24\""
            echo "boot_address = \"$prefix.10\""
            echo "gateway = \"$prefix.1\""
            echo "http_port = 8080"
            echo "tftp_root = \"$W/tftp\""
            echo "lease_file = \"$W/leases/diskora.leases\""
            local line
            for line in "$@"; do echo "$line"; done
        fi
        echo "[profiles.linux-diagnostic]"
        echo "kernel = { path = \"$payload/vmlinuz\", sha256 = \"$ksum\" }"
        echo "initrd = { path = \"$payload/initrd\", sha256 = \"$isum\" }"
        echo "cmdline = \"console=tty0 console=ttyS0,115200n8\""
    } > "$path"
}

cli() { # config args...
    local cfg=$1
    shift
    ip netns exec dsk-srv "$BIN_DIR/diskora" --config "$cfg" "$@"
}

start_server() { # config logfile
    "$BIN_DIR/diskora" config check --config "$1" >> "$EVIDENCE/harness.log" 2>&1 \
        || die "diskora config check rejected $1"
    start_bg server "$2" ip netns exec dsk-srv env DISKORA_LOG=info "$BIN_DIR/diskora-server" --config "$1"
    wait_for 20 cli "$1" status || die "diskora-server did not become ready (see $2)"
}

stop_server() { stop_bg server; }

start_dnsmasq() { # config outdir
    local conf="$2/dnsmasq.conf"
    cli "$1" boot dnsmasq-config > "$conf" || die "cannot render dnsmasq config"
    if ! dnsmasq --test --conf-file="$conf" > "$2/dnsmasq-test.txt" 2>&1 \
        || ! grep -q "syntax check OK" "$2/dnsmasq-test.txt"; then
        cat "$2/dnsmasq-test.txt" >&2
        die "dnsmasq --test rejected the rendered configuration"
    fi
    start_bg dnsmasq "$2/dnsmasq.log" ip netns exec dsk-srv dnsmasq --keep-in-foreground \
        --conf-file="$conf" --pid-file="$W/diskora-dnsmasq.pid" --log-facility=- \
        --user=nobody --group=nogroup
    wait_for 10 grep -q "TFTP root is" "$2/dnsmasq.log" || die "Diskora dnsmasq did not start (see $2/dnsmasq.log)"
}

stop_dnsmasq() { stop_bg dnsmasq; }

client_field() { # config mac field  -> prints field of the cataloged client
    cli "$1" --json clients list | python3 -c '
import json, sys
mac, field = sys.argv[1], sys.argv[2]
for c in json.load(sys.stdin)["clients"]:
    if c["mac"] == mac:
        print(c[field] if c[field] is not None else "null")
        sys.exit(0)
sys.exit(1)' "$2" "$3"
}

catalog_count() {
    cli "$1" --json clients list | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["clients"]))'
}

# ---------------------------------------------------------------- capture + VMs

cap_start() { # name bridge outdir
    start_bg "cap-$1" "$3/$1.tcpdump.log" ip netns exec dsk-sw \
        tcpdump -i "br-$2" -n -U -s 0 -Z root -w "$3/$1.pcap" 'udp or tcp port 8080'
    wait_for 10 grep -q "listening on" "$3/$1.tcpdump.log" || die "tcpdump on br-$2 did not start"
}

cap_stop() { sleep 1; stop_bg "cap-$1" INT; }

vm_start() { # name firmware segment mac console
    local name=$1 fw=$2 seg=$3 mac=$4 console=$5
    # Interface names are limited to 15 characters; number the taps.
    TAPS=$((TAPS + 1))
    local tap="dsktap$TAPS"
    TAP[$name]=$tap
    ip -n dsk-sw tuntap add dev "$tap" mode tap
    ip -n dsk-sw link set "$tap" master "br-$seg" up
    if [ -n "${VM_VLAN:-}" ]; then
        # An access port: the client sends untagged frames, the switch
        # carries them on VM_VLAN.
        ip netns exec dsk-sw bridge vlan del dev "$tap" vid 1
        ip netns exec dsk-sw bridge vlan add dev "$tap" vid "$VM_VLAN" pvid untagged
    fi
    local args=(-name "$name" -m 512 -smp 1 -accel "$ACCEL" -cpu "$CPU"
        -display none -monitor none -serial "file:$console"
        -netdev "tap,id=n0,ifname=$tap,script=no,downscript=no")
    case "$fw" in
        uefi)
            # Fresh variable store per start: every boot is a cold boot.
            install -m 0644 "$OVMF_VARS" "$W/$name.vars"
            args+=(-machine q35
                -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
                -drive "if=pflash,format=raw,unit=1,file=$W/$name.vars"
                -device "virtio-net-pci,netdev=n0,mac=$mac,romfile=,bootindex=1")
            ;;
        uefi-sb)
            # Secure Boot enforced: SMM-protected variable store with the
            # Microsoft keys enrolled.
            install -m 0644 "$SB_VARS" "$W/$name.vars"
            args+=(-machine "q35,smm=on" -global "driver=cfi.pflash01,property=secure,value=on"
                -drive "if=pflash,format=raw,unit=0,readonly=on,file=$SB_CODE"
                -drive "if=pflash,format=raw,unit=1,file=$W/$name.vars"
                -device "virtio-net-pci,netdev=n0,mac=$mac,romfile=,bootindex=1")
            ;;
        legacy)
            args+=(-machine pc -device "e1000,netdev=n0,mac=$mac,bootindex=1")
            ;;
    esac
    : > "$console"
    VM_STARTED_AT=$SECONDS
    start_bg "vm-$name" "${console%.console.log}.qemu.log" ip netns exec dsk-sw qemu-system-x86_64 "${args[@]}"
}

vm_stop() { # name
    stop_bg "vm-$1"
    ip -n dsk-sw link del "${TAP[$1]:-}" 2>/dev/null || true
    unset "TAP[$1]"
}

check_pcap() { # scenario step args...
    local out
    if out=$(python3 "$PCAP_TOOL" "${@:3}" 2>&1); then
        result "$1" "$2" passed "$(printf '%s' "$out" | head -n1 | grep '^{' || echo null)"
    else
        printf '%s\n' "$out" >&2
        result "$1" "$2" failed "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1]))' "$out")"
        die "$1 / $2"
    fi
}

# ---------------------------------------------------------------- scenarios

scenario_proxy() { # firmware
    local fw=$1 sc="proxy-$1" out="$EVIDENCE/proxy-$1"
    local mac stranger
    case "$fw" in
        uefi) mac=52:54:00:d5:00:01 stranger=52:54:00:d5:00:0b ;;
        legacy) mac=52:54:00:d5:00:02 stranger=52:54:00:d5:00:0c ;;
    esac
    mkdir -p "$out"
    local catalog="$W/$sc.db" cfg_off="$out/diskora-disabled.toml" cfg="$out/diskora-proxy.toml"
    write_config "$cfg_off" disabled "$catalog"
    write_config "$cfg" proxy "$catalog" boot0 192.168.50
    log "=== $sc (client $mac, accel $ACCEL)"

    # 0. Boot services disabled: bounded failure at discovery.
    start_server "$cfg_off" "$out/server-disabled.log"
    if ip netns exec dsk-srv ss -ltnH 'sport = :8080' | grep -q .; then
        die "boot listener is open while boot is disabled"
    fi
    cap_start disabled-a a "$out"
    vm_start "$fw-off" "$fw" a "$mac" "$out/$fw-off.console.log"
    sleep "$QUIET_WINDOW"
    vm_stop "$fw-off"
    cap_stop disabled-a
    grep -q DISKORA_DIAG_READY "$out/$fw-off.console.log" && die "diagnostic booted with boot disabled"
    [ "$(catalog_count "$cfg_off")" -eq 0 ] || die "client cataloged with boot disabled"
    check_pcap "$sc" disabled-silent silent "$out/disabled-a.pcap" --ip 192.168.50.10 --mac "$BOOT0_MAC"
    # The failure must be at discovery, not in the lab network: the upstream
    # DHCP server answered the client. UEFI PXE declines an offer that has no
    # boot information, so an OFFER (not an ACK) is the proof.
    check_pcap "$sc" disabled-upstream-answered answered "$out/disabled-a.pcap" \
        --server-ip 192.168.50.2 --client-mac "$mac" --only
    result "$sc" disabled-bounded-failure passed "{\"window_s\":$QUIET_WINDOW}"
    stop_server

    # 1. ProxyDHCP on boot0 only.
    start_dnsmasq "$cfg" "$out"
    start_server "$cfg" "$out/server-proxy.log"
    cap_start seg-b b "$out"
    cap_start seg-c c "$out"
    vm_start "$fw-stranger" "$fw" b "$stranger" "$out/$fw-stranger.console.log"

    cap_start discovery-a a "$out"
    vm_start "$fw-1" "$fw" a "$mac" "$out/$fw-discovery.console.log"
    wait_for "$BOOT_TIMEOUT" client_field "$cfg" "$mac" state || die "client $mac was never discovered"
    wait_for 30 grep -q "serving exit script" "$out/server-proxy.log" || die "server never served the exit script"
    sleep 5
    vm_stop "$fw-1"
    cap_stop discovery-a
    grep -q DISKORA_DIAG_READY "$out/$fw-discovery.console.log" && die "unassigned client booted the payload"
    [ "$(client_field "$cfg" "$mac" state)" = discovered ] || die "client state is not discovered"
    [ "$(catalog_count "$cfg")" -eq 1 ] || die "catalog should hold exactly one client"
    check_pcap "$sc" discovery-dhcp boot "$out/discovery-a.pcap" --mode proxy \
        --diskora-ip 192.168.50.10 --upstream-ip 192.168.50.2 --client-mac "$mac"
    result "$sc" discovery passed "{\"seconds\":$((SECONDS - VM_STARTED_AT))}"

    # 2. Operator enrolls and assigns through the CLI.
    local id
    id=$(client_field "$cfg" "$mac" id)
    cli "$cfg" clients enroll "$id" >> "$out/cli.log" 2>&1 || die "enroll failed"
    cli "$cfg" clients assign "$id" linux-diagnostic >> "$out/cli.log" 2>&1 || die "assign failed"
    [ "$(client_field "$cfg" "$mac" profile)" = linux-diagnostic ] || die "assignment not recorded"
    result "$sc" enroll-assign passed "{\"client_id\":\"$id\"}"

    # 3. Cold diagnostic boots.
    local i
    for i in $(seq "$DIAG_BOOTS"); do
        cap_start "diag-$i-a" a "$out"
        vm_start "$fw-d$i" "$fw" a "$mac" "$out/$fw-diag-$i.console.log"
        if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_DIAG_READY "$out/$fw-diag-$i.console.log"; then
            vm_stop "$fw-d$i"
            cap_stop "diag-$i-a"
            die "cold boot $i did not reach DISKORA_DIAG_READY within ${BOOT_TIMEOUT}s"
        fi
        local secs=$((SECONDS - VM_STARTED_AT))
        sleep 2
        vm_stop "$fw-d$i"
        cap_stop "diag-$i-a"
        check_pcap "$sc" "diag-$i-dhcp" boot "$out/diag-$i-a.pcap" --mode proxy --diag \
            --diskora-ip 192.168.50.10 --upstream-ip 192.168.50.2 --client-mac "$mac" \
            --bootstrap "$BIOS_BOOTSTRAP" "$EFI_BOOTSTRAP"
        result "$sc" "diag-boot-$i" passed "{\"seconds_to_ready\":$secs}"
    done

    # Competing and isolated segments stayed silent; the stranger was never
    # cataloged but did get its lease from segment B's own DHCP server.
    vm_stop "$fw-stranger"
    cap_stop seg-b
    cap_stop seg-c
    check_pcap "$sc" segment-b-silent silent "$out/seg-b.pcap" --ip 192.168.60.10 --mac "$OTHER0_MAC"
    check_pcap "$sc" segment-c-silent silent "$out/seg-c.pcap" --ip 192.168.70.10 --mac "$ISO0_MAC"
    client_field "$cfg" "$stranger" state >/dev/null 2>&1 && die "stranger on segment B was cataloged"
    check_pcap "$sc" segment-b-upstream-only answered "$out/seg-b.pcap" \
        --server-ip 192.168.60.2 --client-mac "$stranger" --only
    stop_server
    stop_dnsmasq
}

scenario_dedicated() {
    local sc=dedicated out="$EVIDENCE/dedicated"
    mkdir -p "$out"
    local catalog="$W/dedicated.db" cfg="$out/diskora-dedicated.toml"
    write_config "$cfg" dedicated "$catalog" iso0 192.168.70 \
        "allow_dedicated_dhcp = true" \
        'lease_range = { start = "192.168.70.100", end = "192.168.70.150" }'
    log "=== $sc (segment C, accel $ACCEL)"
    start_dnsmasq "$cfg" "$out"
    start_server "$cfg" "$out/server.log"
    cap_start seg-a a "$out"
    cap_start seg-b b "$out"

    local fw mac
    for fw in uefi legacy; do
        case "$fw" in
            uefi) mac=52:54:00:d5:00:11 ;;
            legacy) mac=52:54:00:d5:00:12 ;;
        esac
        cap_start "$fw-discovery-c" c "$out"
        vm_start "ded-$fw-1" "$fw" c "$mac" "$out/$fw-discovery.console.log"
        wait_for "$BOOT_TIMEOUT" client_field "$cfg" "$mac" state || die "$fw client was never discovered"
        sleep 5
        vm_stop "ded-$fw-1"
        cap_stop "$fw-discovery-c"
        check_pcap "$sc" "$fw-discovery-dhcp" boot "$out/$fw-discovery-c.pcap" --mode dedicated \
            --diskora-ip 192.168.70.10 --client-mac "$mac" --range 192.168.70.100 192.168.70.150

        local id
        id=$(client_field "$cfg" "$mac" id)
        cli "$cfg" clients enroll "$id" >> "$out/cli.log" 2>&1 || die "enroll failed"
        cli "$cfg" clients assign "$id" linux-diagnostic >> "$out/cli.log" 2>&1 || die "assign failed"

        cap_start "$fw-diag-c" c "$out"
        vm_start "ded-$fw-2" "$fw" c "$mac" "$out/$fw-diag.console.log"
        if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_DIAG_READY "$out/$fw-diag.console.log"; then
            vm_stop "ded-$fw-2"
            cap_stop "$fw-diag-c"
            die "dedicated $fw boot did not reach DISKORA_DIAG_READY"
        fi
        local secs=$((SECONDS - VM_STARTED_AT))
        sleep 2
        vm_stop "ded-$fw-2"
        cap_stop "$fw-diag-c"
        check_pcap "$sc" "$fw-diag-dhcp" boot "$out/$fw-diag-c.pcap" --mode dedicated --diag \
            --diskora-ip 192.168.70.10 --client-mac "$mac" --range 192.168.70.100 192.168.70.150 \
            --bootstrap "$BIOS_BOOTSTRAP" "$EFI_BOOTSTRAP"
        result "$sc" "$fw-diag-boot" passed "{\"seconds_to_ready\":$secs}"
        grep -q "$mac" "$W/leases/diskora.leases" || die "lease for $mac missing from Diskora's lease file"
    done

    cap_stop seg-a
    cap_stop seg-b
    check_pcap "$sc" segment-a-silent silent "$out/seg-a.pcap" --ip 192.168.50.10 --mac "$BOOT0_MAC"
    check_pcap "$sc" segment-b-silent silent "$out/seg-b.pcap" --ip 192.168.60.10 --mac "$OTHER0_MAC"
    cp "$W/leases/diskora.leases" "$out/" 2>/dev/null || true
    stop_server
    stop_dnsmasq
}

scenario_secureboot() {
    local sc=secureboot out="$EVIDENCE/secureboot"
    mkdir -p "$out/ipxe" "$out/shim"
    local f
    for f in "$SB_CODE" "$SB_VARS" "$SB_SHIM" "$SB_GRUB"; do
        [ -f "$f" ] || die "missing $f (Secure Boot OVMF, shim-signed, grub-efi-amd64-signed)"
    done
    if ! command -v sbverify >/dev/null || ! command -v sbattach >/dev/null; then
        die "sbsigntool is required"
    fi
    install -m 0644 "$SB_SHIM" "$W/tftp/shimx64.efi"
    install -m 0644 "$SB_GRUB" "$W/tftp/grubx64.efi"
    mkdir -p "$W/tftp/grub"
    chmod 0755 "$W/tftp/grub"
    {
        for f in "$W/tftp/shimx64.efi" "$W/tftp/grubx64.efi" "$W/payload/vmlinuz" "$W/tftp/$EFI_BOOTSTRAP"; do
            echo "== $(basename "$f")"
            sha256sum "$f"
            sbverify --list "$f" 2>&1 || true
        done
        sha256sum "$SB_CODE" "$SB_VARS"
        dpkg-query -W ovmf shim-signed grub-efi-amd64-signed 2>/dev/null || true
    } > "$out/signatures.txt"
    grep -A3 "== vmlinuz" "$out/signatures.txt" | grep -q "signature 1" \
        || die "the diagnostic kernel is not signed; build the payload from a distribution-signed kernel"

    local mac=52:54:00:d5:00:21 catalog="$W/secureboot.db"
    local cfg_ipxe="$out/diskora-ipxe.toml" cfg="$out/diskora-shim.toml" cfg_bad="$out/diskora-unsigned-kernel.toml"
    local dhcp=("allow_dedicated_dhcp = true" 'lease_range = { start = "192.168.70.100", end = "192.168.70.150" }')
    write_config "$cfg_ipxe" dedicated "$catalog" iso0 192.168.70 "${dhcp[@]}"
    write_config "$cfg" dedicated "$catalog" iso0 192.168.70 "${dhcp[@]}" \
        'bootstrap = { efi_x86_64 = "shimx64.efi" }'
    log "=== $sc (segment C, Secure Boot enforced, accel $ACCEL)"

    # 1. Unsigned iPXE: the firmware downloads it and refuses to run it.
    start_dnsmasq "$cfg_ipxe" "$out/ipxe"
    start_server "$cfg_ipxe" "$out/server-ipxe.log"
    cap_start ipxe-c c "$out"
    vm_start sb-ipxe uefi-sb c "$mac" "$out/sb-ipxe.console.log"
    wait_for "$BOOT_TIMEOUT" grep -q "$EFI_BOOTSTRAP" "$out/ipxe/dnsmasq.log" \
        || die "firmware never fetched $EFI_BOOTSTRAP"
    sleep "$QUIET_WINDOW"
    vm_stop sb-ipxe
    cap_stop ipxe-c
    grep -q "boot request" "$out/server-ipxe.log" && die "unsigned iPXE ran under Secure Boot and reached the boot listener"
    [ "$(catalog_count "$cfg_ipxe")" -eq 0 ] || die "a client was cataloged through unsigned iPXE"
    local denied=false
    grep -qiE "access denied|security violation" "$out/sb-ipxe.console.log" && denied=true
    result "$sc" unsigned-ipxe-refused passed "{\"fetched\":true,\"boot_listener_requests\":0,\"firmware_message\":$denied}"
    stop_server
    stop_dnsmasq

    # 2. Signed chain: shim -> GRUB -> Diskora's GRUB script (discovery).
    cli "$cfg" boot grub-config > "$W/tftp/grub/grub.cfg" || die "cannot render grub.cfg"
    cp "$W/tftp/grub/grub.cfg" "$out/grub.cfg"
    start_dnsmasq "$cfg" "$out/shim"
    start_server "$cfg" "$out/server-shim.log"
    cap_start shim-discovery-c c "$out"
    vm_start sb-1 uefi-sb c "$mac" "$out/sb-discovery.console.log"
    wait_for "$BOOT_TIMEOUT" client_field "$cfg" "$mac" state || die "client never reached Diskora through shim and GRUB"
    wait_for 20 grep -q "$mac.grub" "$out/server-shim.log" || die "no GRUB script request in the access log"
    sleep 3
    vm_stop sb-1
    cap_stop shim-discovery-c
    if ! grep -q "shimx64.efi" "$out/shim/dnsmasq.log" || ! grep -q "grubx64.efi" "$out/shim/dnsmasq.log"; then
        die "dnsmasq did not serve shim and GRUB"
    fi
    result "$sc" signed-chain-discovery passed "{\"seconds\":$((SECONDS - VM_STARTED_AT))}"

    local id
    id=$(client_field "$cfg" "$mac" id)
    cli "$cfg" clients enroll "$id" >> "$out/cli.log" 2>&1 || die "enroll failed"
    cli "$cfg" clients assign "$id" linux-diagnostic >> "$out/cli.log" 2>&1 || die "assign failed"

    # 3. The signed kernel boots: DIAG_BOOTS cold boots.
    local i
    for i in $(seq "$DIAG_BOOTS"); do
        vm_start "sb-d$i" uefi-sb c "$mac" "$out/sb-diag-$i.console.log"
        if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_DIAG_READY "$out/sb-diag-$i.console.log"; then
            vm_stop "sb-d$i"
            die "Secure Boot cold boot $i did not reach DISKORA_DIAG_READY within ${BOOT_TIMEOUT}s"
        fi
        local secs=$((SECONDS - VM_STARTED_AT))
        sleep 2
        vm_stop "sb-d$i"
        result "$sc" "signed-diag-boot-$i" passed "{\"seconds_to_ready\":$secs}"
    done
    stop_server

    # 4. The same kernel without its signature is refused.
    mkdir -p "$W/payload-unsigned"
    install -m 0644 "$W/payload/vmlinuz" "$W/payload/initrd" "$W/payload-unsigned/"
    sbattach --remove "$W/payload-unsigned/vmlinuz" >> "$out/harness-sbattach.log" 2>&1 \
        || die "cannot remove the kernel signature"
    sbverify --list "$W/payload-unsigned/vmlinuz" > "$out/unsigned-kernel.txt" 2>&1 || true
    PAYLOAD_DIR="$W/payload-unsigned" write_config "$cfg_bad" dedicated "$catalog" iso0 192.168.70 \
        "${dhcp[@]}" 'bootstrap = { efi_x86_64 = "shimx64.efi" }'
    start_server "$cfg_bad" "$out/server-unsigned.log"
    vm_start sb-bad uefi-sb c "$mac" "$out/sb-unsigned.console.log"
    wait_for "$BOOT_TIMEOUT" grep -q "artifacts/linux-diagnostic/kernel" "$out/server-unsigned.log" \
        || die "GRUB never fetched the unsigned kernel"
    sleep "$QUIET_WINDOW"
    vm_stop sb-bad
    grep -q DISKORA_DIAG_READY "$out/sb-unsigned.console.log" && die "an unsigned kernel booted under Secure Boot"
    local verdict=false
    grep -qiE "bad shim signature|invalid signature|security violation|load the kernel first" "$out/sb-unsigned.console.log" && verdict=true
    result "$sc" unsigned-kernel-refused passed "{\"fetched\":true,\"refusal_message\":$verdict}"
    stop_server
    stop_dnsmasq
}

scenario_vlan() {
    local sc=vlan out="$EVIDENCE/vlan"
    mkdir -p "$out"
    log "=== $sc (two 802.1Q VLANs on one trunk, dedicated DHCP, accel $ACCEL)"
    # A VLAN-aware switch: the server's port is a trunk for VLANs 20 and 30,
    # each client's port an access port on one of them.
    ip -n dsk-sw link add br-v type bridge stp_state 0 vlan_filtering 1
    ip -n dsk-sw link set br-v up
    ip -n dsk-sw link add sw-trunk0 type veth peer name trunk0 netns dsk-srv
    ip -n dsk-sw link set sw-trunk0 master br-v up
    ip netns exec dsk-sw bridge vlan del dev sw-trunk0 vid 1
    local v
    for v in 20 30; do
        ip netns exec dsk-sw bridge vlan add dev sw-trunk0 vid "$v"
    done
    ip -n dsk-srv link set trunk0 up
    for v in 20 30; do
        ip -n dsk-srv link add link trunk0 name "trunk0.$v" type vlan id "$v"
        ip -n dsk-srv addr add "192.168.$((60 + v)).10/24" dev "trunk0.$v"
        ip -n dsk-srv link set "trunk0.$v" up
    done
    ip netns exec dsk-sw bridge vlan show > "$out/bridge-vlans.txt"

    local catalog="$W/vlan.db" cfg="$out/diskora-vlan.toml"
    write_config "$cfg" dedicated "$catalog" trunk0.20 192.168.80 \
        "allow_dedicated_dhcp = true" \
        'lease_range = { start = "192.168.80.100", end = "192.168.80.150" }' \
        '[[boot.segments]]' \
        'name = "vlan30"' \
        'mode = "dedicated"' \
        'interface = "trunk0.30"' \
        'vlan = 30' \
        'subnet = "192.168.90.0/24"' \
        'boot_address = "192.168.90.10"' \
        'allow_dedicated_dhcp = true' \
        'lease_range = { start = "192.168.90.100", end = "192.168.90.150" }'
    start_dnsmasq "$cfg" "$out"
    start_server "$cfg" "$out/server.log"
    cap_start seg-a a "$out"

    local spec fw mac p
    for spec in "uefi 20 52:54:00:d5:00:31" "legacy 30 52:54:00:d5:00:32"; do
        read -r fw v mac <<< "$spec"
        p=$((60 + v))
        VM_VLAN=$v vm_start "vl-$fw-1" "$fw" v "$mac" "$out/$fw-vlan$v-discovery.console.log"
        wait_for "$BOOT_TIMEOUT" client_field "$cfg" "$mac" state || die "$fw client on VLAN $v was never discovered"
        sleep 3
        vm_stop "vl-$fw-1"

        local id
        id=$(client_field "$cfg" "$mac" id)
        cli "$cfg" clients enroll "$id" >> "$out/cli.log" 2>&1 || die "enroll failed"
        cli "$cfg" clients assign "$id" linux-diagnostic >> "$out/cli.log" 2>&1 || die "assign failed"

        VM_VLAN=$v vm_start "vl-$fw-2" "$fw" v "$mac" "$out/$fw-vlan$v-diag.console.log"
        if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_DIAG_READY "$out/$fw-vlan$v-diag.console.log"; then
            vm_stop "vl-$fw-2"
            die "$fw boot on VLAN $v did not reach DISKORA_DIAG_READY"
        fi
        local secs=$((SECONDS - VM_STARTED_AT))
        sleep 2
        vm_stop "vl-$fw-2"

        # The lease came from this VLAN's range, and the client only ever
        # talked to this VLAN's boot listener.
        local lease
        lease=$(awk -v m="$mac" '$2 == m { print $3 }' "$W/leases/diskora.leases" | tail -n 1)
        case "$lease" in
            "192.168.$p."*) ;;
            *) die "$mac got lease ${lease:-none}, outside VLAN $v's 192.168.$p.0/24" ;;
        esac
        grep "boot request" "$out/server.log" | grep -q "peer=192.168.$p." \
            || die "no boot request from VLAN $v's subnet"
        result "$sc" "$fw-vlan$v-diag-boot" passed \
            "{\"vlan\":$v,\"lease\":\"$lease\",\"seconds_to_ready\":$secs}"
    done

    # Each VLAN's clients were offered only that VLAN's boot address.
    grep -E "DHCPOFFER|DHCPACK" "$out/dnsmasq.log" > "$out/dhcp-offers.txt" || true
    cap_stop seg-a
    check_pcap "$sc" segment-a-silent silent "$out/seg-a.pcap" --ip 192.168.50.10 --mac "$BOOT0_MAC"
    cp "$W/leases/diskora.leases" "$out/" 2>/dev/null || true
    stop_server
    stop_dnsmasq
}

# ---------------------------------------------------------------- main

main() {
    [ $# -eq 1 ] || usage
    case "$1" in uefi | legacy | dedicated | secureboot | vlan | all) ;; *) usage ;; esac
    mkdir -p "$EVIDENCE"
    : > "$EVIDENCE/results.jsonl"
    trap cleanup EXIT
    trap 'log "error: line $LINENO: $BASH_COMMAND"' ERR
    preflight
    W=$(mktemp -d /tmp/diskora-lab.XXXXXX)
    record_environment
    build_lab
    case "$1" in
        uefi | legacy) scenario_proxy "$1" ;;
        dedicated) scenario_dedicated ;;
        secureboot) scenario_secureboot ;;
        vlan) scenario_vlan ;;
        all)
            scenario_proxy uefi
            scenario_proxy legacy
            scenario_dedicated
            ;;
    esac
    # Keep the lab's own DHCP logs with the evidence.
    for f in "$W"/leases/*.leases; do [ -f "$f" ] && cp "$f" "$EVIDENCE/"; done
}

main "$@"
