#!/usr/bin/env bash
# Diskora iSCSI sanboot rehearsal (implementation plan, Task 5 preparation).
#
#   sudo tests/iscsi/rehearse.sh
#   tests/iscsi/rehearse.sh images DIR   only build the scratch LUN images
#                                        (legacy.img, uefi.img) for a physical
#                                        attach check; see docs/lab/physical-boot.md
#
# Rehearses the storage half of the Windows 11 feasibility run in VMs, with
# scratch volumes in place of Windows: before anyone spends a licensed image
# and a physical client, the same LIO target setup, ACL, CHAP and iPXE
# scripts must carry a firmware handoff and post-handoff block reads.
#
# Topology:
#   root namespace   dsk-san0 192.168.80.1/24   LIO portal :3260, dnsmasq
#                                               (DHCP+TFTP), HTTP :8081
#        │ veth (the only link; LIO portals live in the root namespace)
#   dsk-isw namespace  br-s  ── QEMU taps
#
# Scenarios, each a cold VM boot with a fixed MAC (denials run first):
#   legacy    SeaBIOS + QEMU's iPXE NIC ROM -> sanboot -> MBR boot sector
#             (tests/iscsi/mkscratch.py) prints DISKORA_SAN_HANDOFF, reads
#             LBA 1 over INT 13h and prints the DISKORA_SAN_READY stored there.
#   uefi      OVMF native PXE -> TFTP ipxe.efi -> iPXE -> sanboot -> GRUB
#             from the LUN's ESP prints DISKORA_SAN_HANDOFF, then cats
#             DISKORA_SAN_READY from a file on that ESP.
#   acl-deny  a client whose initiator IQN is not in the ACL: no handoff and
#             no session.
#   chap-deny the right initiator IQN with a wrong CHAP secret: same.
# For legacy and uefi the target must still list the initiator as logged in
# after the handoff, which shows storage stays attached once the loaded OS
# code is running.
#
# Inputs (environment): IPXE_DIR, OVMF_CODE, OVMF_VARS as in tests/boot/run.sh;
# EVIDENCE_DIR (default tests/iscsi/evidence/<UTC timestamp>).

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
LIO="$REPO/tests/iscsi/lio_lab.py"
IPXE_DIR=${IPXE_DIR:-/usr/lib/ipxe}
OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
EVIDENCE=${EVIDENCE_DIR:-$REPO/tests/iscsi/evidence/$(date -u +%Y%m%dT%H%M%SZ)}

NS=dsk-isw
HOST_IF=dsk-san0
SRV=192.168.80.1
PORTAL=$SRV:3260
HTTP_PORT=8081
IQN_CLIENT=iqn.2026-11.invalid.diskora:client
TARGETS=(rehearse-legacy rehearse-uefi)

declare -A PID=()
CREATED=()
W=""
FAILED=0
TAPS=0

log() {
    printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*" | tee -a "$EVIDENCE/harness.log" >&2
}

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
    for _ in $(seq 50); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
    done
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    unset "PID[$name]"
}

wait_for() { # timeout-seconds cmd...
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
    if [ -d "$EVIDENCE" ]; then
        for t in "${CREATED[@]}"; do python3 "$LIO" status "$t" > "$EVIDENCE/$t.final-status.json" 2>&1; done
        dmesg 2>/dev/null | grep -iE 'iscsi|target' | tail -n 200 > "$EVIDENCE/dmesg-iscsi.txt"
    fi
    for t in "${CREATED[@]}"; do python3 "$LIO" destroy "$t" >/dev/null 2>&1; done
    ip link del "$HOST_IF" 2>/dev/null
    ip netns del "$NS" 2>/dev/null
    [ -n "$W" ] && rm -rf "$W"
    if [ "$FAILED" -ne 0 ] || [ "$status" -ne 0 ]; then
        log "REHEARSAL FAILED"
        exit 1
    fi
    log "REHEARSAL PASSED"
}

preflight() {
    [ "$(id -u)" -eq 0 ] || die "run as root (LIO, namespaces, taps, dnsmasq)"
    local tool
    for tool in ip qemu-system-x86_64 dnsmasq python3 grub-mkstandalone mkfs.vfat mmd mcopy sfdisk; do
        command -v "$tool" >/dev/null || die "missing tool: $tool"
    done
    for f in "$IPXE_DIR/ipxe.efi" "$OVMF_CODE" "$OVMF_VARS"; do
        [ -f "$f" ] || die "missing file: $f"
    done
    local m
    for m in target_core_mod target_core_file iscsi_target_mod; do
        modprobe "$m" || die "cannot load kernel module $m"
    done
    mountpoint -q /sys/kernel/config || mount -t configfs none /sys/kernel/config
    python3 -c 'import rtslib_fb' || die "python3-rtslib-fb is not installed"
    for t in "${TARGETS[@]}"; do
        if python3 "$LIO" status "$t" | grep -q '"exists": true'; then
            die "lab target $t already exists; run: $LIO destroy $t"
        fi
    done
    if [ -w /dev/kvm ]; then
        ACCEL=kvm CPU=host BOOT_TIMEOUT=${BOOT_TIMEOUT:-180} DENY_WINDOW=${DENY_WINDOW:-60}
    else
        ACCEL=tcg CPU=max BOOT_TIMEOUT=${BOOT_TIMEOUT:-900} DENY_WINDOW=${DENY_WINDOW:-240}
    fi
}

record_environment() {
    {
        echo "date_utc: $(date -u +%FT%TZ)"
        echo "host: $(uname -srmo)"
        grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release 2>/dev/null
        echo "accel: $ACCEL"
        echo "qemu: $(qemu-system-x86_64 --version | head -n1)"
        echo "dnsmasq: $(dnsmasq --version | head -n1)"
        echo "grub: $(grub-mkstandalone --version)"
        echo "rtslib-fb: $(python3 -c 'import rtslib_fb, importlib.metadata as m; print(m.version("rtslib-fb"))' 2>/dev/null || echo unknown)"
        echo "--- packages"
        dpkg-query -W qemu-system-x86 ovmf seabios ipxe ipxe-qemu dnsmasq-base grub-efi-amd64-bin \
            python3-rtslib-fb "linux-modules-extra-$(uname -r)" 2>/dev/null || true
        echo "--- kernel modules"
        for m in target_core_mod target_core_file iscsi_target_mod; do
            echo "$m $(modinfo -F version "$m" 2>/dev/null) $(modinfo -n "$m" 2>/dev/null)"
        done
        echo "--- sha256"
        sha256sum "$OVMF_CODE" "$OVMF_VARS" "$IPXE_DIR/ipxe.efi"
        local rom
        for rom in /usr/share/qemu/pxe-e1000.rom /usr/lib/ipxe/qemu/pxe-e1000.rom; do
            [ -f "$rom" ] && sha256sum "$(readlink -f "$rom")"
        done
        sha256sum "$W"/*.img
    } > "$EVIDENCE/environment.txt" 2>&1
}

# ---------------------------------------------------------------- scratch LUNs

build_legacy_image() {
    python3 "$REPO/tests/iscsi/mkscratch.py" legacy "$W/legacy.img" --size-mib 16
}

build_uefi_image() {
    # GRUB's config prints the handoff marker; the ready marker exists only as
    # a file on the ESP, so it appears on the console only after a read from
    # the iSCSI disk. GRUB writes to the firmware console only: OVMF mirrors
    # that to serial in VMs, and on a physical client it is the screen. (Adding
    # GRUB's own serial terminal interleaves every character twice.)
    cat > "$W/grub.cfg" <<'EOF'
echo DISKORA_SAN_HANDOFF
if search --no-floppy --file --set=esp /diskora-marker.txt; then
    cat ($esp)/diskora-marker.txt
else
    echo DISKORA_SAN_READ_FAILED
fi
sleep 3600
EOF
    grub-mkstandalone -O x86_64-efi --locales= --themes= --fonts= \
        --modules="part_gpt fat search search_fs_file cat echo sleep" \
        -o "$W/BOOTX64.EFI" "boot/grub/grub.cfg=$W/grub.cfg"
    printf 'DISKORA_SAN_READY\n' > "$W/diskora-marker.txt"

    truncate -s 40M "$W/esp.img"
    mkfs.vfat -n DSKESP "$W/esp.img" >/dev/null
    mmd -i "$W/esp.img" ::/EFI ::/EFI/BOOT
    mcopy -i "$W/esp.img" "$W/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI
    mcopy -i "$W/esp.img" "$W/diskora-marker.txt" ::/diskora-marker.txt

    truncate -s 64M "$W/uefi.img"
    printf 'label: gpt\nstart=2048, size=%d, type=U, name="ESP"\n' $((40 * 2048)) \
        | sfdisk --quiet "$W/uefi.img"
    dd if="$W/esp.img" of="$W/uefi.img" bs=512 seek=2048 conv=notrunc status=none
}

# ---------------------------------------------------------------- lab

build_lab() {
    log "building isolated rehearsal network"
    ip netns del "$NS" 2>/dev/null || true
    ip netns add "$NS"
    ip -n "$NS" link set lo up
    ip -n "$NS" link add br-s type bridge stp_state 0
    ip -n "$NS" link set br-s up
    ip link del "$HOST_IF" 2>/dev/null || true
    ip link add "$HOST_IF" type veth peer name sw-san0 netns "$NS"
    ip -n "$NS" link set sw-san0 master br-s up
    sysctl -qw "net.ipv6.conf.$HOST_IF.disable_ipv6=1"
    ip addr add "$SRV/24" dev "$HOST_IF"
    ip link set "$HOST_IF" up

    mkdir -p "$W/tftp" "$W/http"
    install -m 0644 "$IPXE_DIR/ipxe.efi" "$W/tftp/"
    chmod 0755 "$W" "$W/tftp" "$W/http"

    # CHAP secrets: 12-16 characters, as the Windows initiator requires.
    local t
    for t in "${TARGETS[@]}"; do
        printf '%s\n%s\n' "lab-$t" "$(head -c 12 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 14)" \
            > "$W/$t.chap"
        chmod 0600 "$W/$t.chap"
    done
    printf '%s\n%s\n' lab-rehearse-legacy wrong-secret-00 > "$W/wrong.chap"
    chmod 0600 "$W/wrong.chap"

    python3 "$LIO" create rehearse-legacy --portal "$PORTAL" --initiator "$IQN_CLIENT-legacy" \
        --file "$W/legacy.img" --size 16M --chap-file "$W/rehearse-legacy.chap" \
        > "$EVIDENCE/rehearse-legacy.create.json" || die "cannot create legacy target"
    CREATED+=(rehearse-legacy)
    python3 "$LIO" create rehearse-uefi --portal "$PORTAL" --initiator "$IQN_CLIENT-uefi" \
        --file "$W/uefi.img" --size 64M --chap-file "$W/rehearse-uefi.chap" \
        > "$EVIDENCE/rehearse-uefi.create.json" || die "cannot create uefi target"
    CREATED+=(rehearse-uefi)
    result setup lio-targets passed

    # Per-client iPXE scripts, chosen by MAC tag once iPXE is running.
    render_script c-legacy rehearse-legacy "$IQN_CLIENT-legacy" "$W/rehearse-legacy.chap"
    render_script c-uefi rehearse-uefi "$IQN_CLIENT-uefi" "$W/rehearse-uefi.chap"
    render_script c-acl rehearse-legacy "$IQN_CLIENT-stranger" "$W/rehearse-legacy.chap"
    render_script c-chap rehearse-legacy "$IQN_CLIENT-legacy" "$W/wrong.chap"

    cat > "$W/dnsmasq.conf" <<EOF
port=0
interface=$HOST_IF
bind-interfaces
log-dhcp
dhcp-range=192.168.80.100,192.168.80.150,255.255.255.0,10m
dhcp-leasefile=$W/dnsmasq.leases
dhcp-match=set:ipxe,175
dhcp-userclass=set:ipxe,iPXE
dhcp-match=set:efi64,option:client-arch,7
dhcp-match=set:efi64,option:client-arch,9
dhcp-host=52:54:00:d5:01:01,set:c-legacy
dhcp-host=52:54:00:d5:01:02,set:c-uefi
dhcp-host=52:54:00:d5:01:03,set:c-acl
dhcp-host=52:54:00:d5:01:04,set:c-chap
dhcp-boot=tag:!ipxe,tag:efi64,ipxe.efi
dhcp-boot=tag:ipxe,tag:c-legacy,http://$SRV:$HTTP_PORT/c-legacy.ipxe
dhcp-boot=tag:ipxe,tag:c-uefi,http://$SRV:$HTTP_PORT/c-uefi.ipxe
dhcp-boot=tag:ipxe,tag:c-acl,http://$SRV:$HTTP_PORT/c-acl.ipxe
dhcp-boot=tag:ipxe,tag:c-chap,http://$SRV:$HTTP_PORT/c-chap.ipxe
enable-tftp
tftp-root=$W/tftp
EOF
    cp "$W/dnsmasq.conf" "$EVIDENCE/"
    dnsmasq --test --conf-file="$W/dnsmasq.conf" > "$EVIDENCE/dnsmasq-test.txt" 2>&1 \
        || die "dnsmasq --test rejected the rehearsal config"
    start_bg dnsmasq "$EVIDENCE/dnsmasq.log" dnsmasq --keep-in-foreground --conf-file="$W/dnsmasq.conf" \
        --pid-file="$W/dnsmasq.pid" --log-facility=- --user=nobody --group=nogroup
    wait_for 10 grep -q "TFTP root is" "$EVIDENCE/dnsmasq.log" || die "dnsmasq did not start"
    start_bg http "$EVIDENCE/http.log" python3 -m http.server "$HTTP_PORT" --bind "$SRV" --directory "$W/http"
    wait_for 10 python3 -c "import urllib.request; urllib.request.urlopen('http://$SRV:$HTTP_PORT/c-legacy.ipxe')" \
        || die "HTTP server did not start"
}

render_script() { # tag target initiator chap-file
    python3 "$LIO" ipxe "$2" --portal "$PORTAL" --initiator "$3" --chap-file "$4" --mode sanboot \
        > "$W/http/$1.ipxe"
    # Evidence copy without the secret.
    sed 's/^set password .*/set password <redacted>/' "$W/http/$1.ipxe" > "$EVIDENCE/$1.ipxe"
}

vm_start() { # name firmware mac console
    local name=$1 fw=$2 mac=$3 console=$4
    TAPS=$((TAPS + 1))
    local tap="dskstap$TAPS"
    ip -n "$NS" tuntap add dev "$tap" mode tap
    ip -n "$NS" link set "$tap" master br-s up
    local args=(-name "$name" -m 512 -smp 1 -accel "$ACCEL" -cpu "$CPU"
        -display none -monitor none -serial "file:$console"
        -netdev "tap,id=n0,ifname=$tap,script=no,downscript=no")
    case "$fw" in
        uefi)
            install -m 0644 "$OVMF_VARS" "$W/$name.vars"
            args+=(-machine q35
                -drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
                -drive "if=pflash,format=raw,unit=1,file=$W/$name.vars"
                -device "virtio-net-pci,netdev=n0,mac=$mac,romfile=,bootindex=1")
            ;;
        legacy)
            args+=(-machine pc -device "e1000,netdev=n0,mac=$mac,bootindex=1")
            ;;
    esac
    : > "$console"
    VM_STARTED_AT=$SECONDS
    VM_TAP=$tap
    start_bg "vm-$name" "$EVIDENCE/$name.qemu.log" ip netns exec "$NS" qemu-system-x86_64 "${args[@]}"
}

vm_stop() { # name
    stop_bg "vm-$1"
    ip -n "$NS" link del "$VM_TAP" 2>/dev/null || true
}

logged_in() { # target initiator
    python3 "$LIO" sessions "$1" | grep -qxF "$2"
}

# ---------------------------------------------------------------- scenarios

scenario_boot() { # firmware target mac
    local fw=$1 target=$2 mac=$3 console="$EVIDENCE/$1.console.log"
    log "=== $fw sanboot from $target (client $mac, accel $ACCEL)"
    vm_start "$fw" "$fw" "$mac" "$console"
    if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_SAN_READY "$console"; then
        vm_stop "$fw"
        grep -q DISKORA_SAN_READ_FAILED "$console" && die "$fw: post-handoff read failed"
        die "$fw: no DISKORA_SAN_READY within ${BOOT_TIMEOUT}s"
    fi
    local secs=$((SECONDS - VM_STARTED_AT))
    grep -q DISKORA_SAN_HANDOFF "$console" || die "$fw: ready marker without handoff marker"
    # Storage must still be attached while the handed-off code runs.
    sleep 5
    logged_in "$target" "$IQN_CLIENT-$fw" || die "$fw: initiator not logged in after handoff"
    python3 "$LIO" status "$target" > "$EVIDENCE/$fw.session-status.json"
    vm_stop "$fw"
    result "$fw" sanboot passed "{\"seconds_to_ready\":$secs,\"session_after_handoff\":true}"
}

scenario_deny() { # name target mac initiator script-tag
    local name=$1 target=$2 mac=$3 initiator=$4 tag=$5 console="$EVIDENCE/$1.console.log"
    log "=== $name: $initiator must not attach $target"
    vm_start "$name" legacy "$mac" "$console"
    local deadline=$((SECONDS + DENY_WINDOW)) seen=0
    while [ "$SECONDS" -lt "$deadline" ]; do
        if logged_in "$target" "$initiator"; then seen=1; fi
        grep -q DISKORA_SAN_HANDOFF "$console" && break
        sleep 2
    done
    vm_stop "$name"
    grep -q DISKORA_SAN_HANDOFF "$console" && die "$name: disk was handed off"
    # The client must have asked: its script was fetched.
    grep -q "GET /$tag.ipxe" "$EVIDENCE/http.log" \
        || die "$name: client never fetched its iPXE script"
    [ "$seen" -eq 0 ] || die "$name: $initiator logged in"
    result "$name" denied passed "{\"window_s\":$DENY_WINDOW}"
}

main() {
    if [ "${1:-}" = images ] && [ $# -eq 2 ]; then
        W=$2
        mkdir -p "$W"
        build_legacy_image
        build_uefi_image
        rm -f "$W/esp.img" "$W/grub.cfg" "$W/BOOTX64.EFI" "$W/diskora-marker.txt"
        (cd "$W" && sha256sum legacy.img uefi.img)
        W=""
        return
    fi
    [ $# -eq 0 ] || { sed -n '2,7p' "$0" >&2; exit 2; }
    mkdir -p "$EVIDENCE"
    : > "$EVIDENCE/results.jsonl"
    trap cleanup EXIT
    trap 'log "error: line $LINENO: $BASH_COMMAND"' ERR
    preflight
    W=$(mktemp -d /tmp/diskora-iscsi.XXXXXX)
    build_legacy_image
    build_uefi_image
    record_environment
    build_lab
    # Denials first: no earlier session for these initiators can linger.
    scenario_deny acl-deny rehearse-legacy 52:54:00:d5:01:03 "$IQN_CLIENT-stranger" c-acl
    scenario_deny chap-deny rehearse-legacy 52:54:00:d5:01:04 "$IQN_CLIENT-legacy" c-chap
    scenario_boot legacy rehearse-legacy 52:54:00:d5:01:01
    scenario_boot uefi rehearse-uefi 52:54:00:d5:01:02
    cp "$W/dnsmasq.leases" "$EVIDENCE/" 2>/dev/null || true
}

main "$@"
