#!/usr/bin/env bash
# Diskora system-disk rehearsal: diskora-server and diskora-helper against a
# real LVM thin pool and LIO, with VM clients booting through the server's
# own sanboot scripts.
#
#   sudo DISKORA_BIN_DIR=target/release tests/storage/rehearse.sh
#
# Everything is disposable: the thin pool lives on a loop device backed by a
# sparse file, the network is a namespace, and cleanup removes all of it.
#
# Topology:
#   root namespace   dsk-sys0 192.168.81.1/24   LIO portal :3260 (helper),
#                                               boot listener :8080 (server),
#                                               dnsmasq (DHCP + TFTP)
#        │ veth
#   dsk-ssw namespace  br-s ── QEMU taps
#
# Scenarios (results.jsonl):
#   helper     a peer outside allowed_uids is refused; a malformed request too
#   images     RAW import + publish; bases are read-only, tagged, and equal to
#              their sources byte for byte
#   legacy     SeaBIOS client, persistent: sanboot from its private volume,
#              DISKORA_SAN_READY, still logged in after the handoff
#   detach     reset refused while logged in (volume and export kept), then
#              accepted once the session is gone (volume and export removed)
#   uefi       OVMF client, persistent: same boot check
#   boot-timing five cold boots (server page cache dropped first) and five
#              warm boots of the UEFI client, with the seconds to ready
#   degraded   the UEFI client boots again with netem on the server's
#              interface (20 ms + 1% loss, then 50 ms + 2% loss), with times
#              recorded against the clean baseline
#   disposable two boots get two volumes; the first is removed
#   write      a host-side initiator logs in with the client's identity,
#              writes and flushes; the write is on the private volume, survives
#              the next boot, and the base is unchanged
#   snapshot   snapshot, overwrite, restore: the restored session holds the
#              snapshot's data
#   cache      a second loop device stands in for NVMe: its cache LV is
#              attached writethrough in front of the pool's data, a client
#              boots through it (counters move), the write and snapshot
#              checks run with it in place, and after detach the data is on
#              the pool with no dirty blocks
#   games      a game image's base is LUN 1 of two clients' exports: each
#              client's write stays on its own game disk; an incremental update
#              writes only the changed chunk; a client still logged in keeps
#              its version and is told to retry; the next boot gets the new
#              version; rollback and a scheduled publication move the pointer;
#              reset removes the game disks and their backstores
#   storm      three clients power on together with max_booting = 2: never
#              more than two admitted at once, all three reach ready
#   admission  a pool threshold below current usage refuses a new session
#   kill-helper / kill-server
#              SIGKILL mid-import: the published pointer is unchanged, the
#              draft is retired, and reconciliation removes its volume
#   backup     a backup set (catalog + every bootable version) is written; the
#              pool's Diskora volumes, the exports and the catalog are then
#              removed, a tampered copy of the set is refused, the set is
#              restored offline, the restore job re-imports the bases (equal
#              to their sources), and a restored client boots
#   link-loss  the host initiator's iSCSI traffic is dropped for 20 s while a
#              write is pending: the write completes after the outage, the
#              session is the same one, and both writes are on the volume
#   client-power-loss
#              the client vanishes without a logout: the target ends the
#              session, flushed data is on the volume, and the next boot
#              gets the same persistent volume with the data
#   power-loss the pool's PV switches to dm-flakey drop_writes right after a
#              flushed write (unflushed writes still in flight), the server
#              and helper are killed and LIO is torn down; after "power
#              returns", thin_check passes, the pool activates, the flushed
#              write is there, the base is unchanged, and the client boots
#              onto its data again
#   exhaustion two clients write until the thin pool's data is full: the
#              writer that runs out gets an I/O error, the other client's
#              data and the base are unchanged, new boots are refused; after
#              a reset frees space, writes and boots work again
#
# Soak mode: with SOAK_MINUTES set, only helper and images run, then boot
# cycles repeat for that long (a disposable UEFI and Legacy client in VMs,
# and a persistent host-initiator client that writes and flushes each
# cycle), sampling server and helper memory, descriptors and CPU, pool
# usage, volumes and exports into soak.jsonl; tests/soak/summarize.py
# decides the result.
#
# Inputs (environment): DISKORA_BIN_DIR (default target/release), IPXE_DIR,
# OVMF_CODE, OVMF_VARS, EVIDENCE_DIR, SOAK_MINUTES.

set -Eeuo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${DISKORA_BIN_DIR:-$REPO/target/release}
IPXE_DIR=${IPXE_DIR:-/usr/lib/ipxe}
OVMF_CODE=${OVMF_CODE:-/usr/share/OVMF/OVMF_CODE_4M.fd}
OVMF_VARS=${OVMF_VARS:-/usr/share/OVMF/OVMF_VARS_4M.fd}
EVIDENCE=${EVIDENCE_DIR:-$REPO/tests/storage/evidence/$(date -u +%Y%m%dT%H%M%SZ)}

NS=dsk-ssw
HOST_IF=dsk-sys0
SRV=192.168.81.1
PORTAL=$SRV:3260
HTTP_PORT=8080
ADMIN=127.0.0.1:7481
VG=dskrh
PV_DM=dskrh-pv
PV_SECTORS=0
PREFIX=iqn.2026-11.invalid.diskora
SVC=dsk-rehearse
IFACE=dsk-host
MAC_LEGACY=52:54:00:d5:03:01
MAC_UEFI=52:54:00:d5:03:02
MAC_HOST=52:54:00:d5:03:09

declare -A PID=()
declare -A VMTAP=()
W=""
LOOP=""
LOOP2=""
FAILED=0
TAPS=0
UEFI_BASELINE=0
SVC_UID=""
SVC_GID=""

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
    "$@" >> "$logfile" 2>&1 &
    PID[$name]=$!
}

stop_bg() { # name [signal]
    local name=$1 sig=${2:-TERM} pid=${PID[$1]:-}
    [ -n "$pid" ] || return 0
    kill "-$sig" "$pid" 2>/dev/null || true
    for _ in $(seq 100); do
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

# The operator CLI, as root (it reads the token file; the server runs as $SVC).
dsk() {
    "$BIN/diskora" --config "$W/diskora.toml" "$@"
}

# Evaluates a Python expression over JSON on stdin, bound to `d`.
jget() {
    python3 -c "import json, sys; d = json.load(sys.stdin); print($1)"
}

lio_cleanup() {
    # One failure must not stop the rest; errors go to the evidence.
    python3 - "$PREFIX" <<'EOF' 2>> "${EVIDENCE:-/tmp}/lio-cleanup.log" || true
import sys
import rtslib_fb as r
root = r.RTSRoot()
for t in list(root.targets):
    if t.wwn.startswith(sys.argv[1] + ":dsk-"):
        try:
            t.delete()
        except Exception as err:
            print(f"target {t.wwn}: {err}", file=sys.stderr)
for so in list(root.storage_objects):
    if so.name.startswith("dsk-"):
        try:
            so.delete()
        except Exception as err:
            print(f"storage object {so.name}: {err}", file=sys.stderr)
EOF
}

remove_lv() { # name: lvremove, waiting for the kernel to release it
    local tries
    for tries in $(seq 15); do
        lvm lvremove -y "$VG/$1" > "$EVIDENCE/lvremove.txt" 2>&1 && return 0
        [ "$tries" -ne 5 ] || lio_cleanup
        sleep 1
    done
    {
        echo "--- dmsetup info"
        dmsetup info -c
        echo "--- holders of $1"
        ls -l "/sys/block/$(basename "$(readlink -f "/dev/$VG/$1")")/holders" 2>&1
        echo "--- LIO backstores"
        find /sys/kernel/config/target/core -maxdepth 2 -name 'dsk-*' 2>&1
        echo "--- open by"
        fuser -vm "/dev/$VG/$1" 2>&1
    } >> "$EVIDENCE/lvremove.txt"
    return 1
}

cleanup() {
    local status=$?
    set +e
    for name in "${!PID[@]}"; do
        case "$name" in vm-*) stop_bg "$name" KILL ;; esac
    done
    iscsiadm -m node -I "$IFACE" --logout >/dev/null 2>&1
    iscsiadm -m node -I "$IFACE" -o delete >/dev/null 2>&1
    iscsiadm -m iface -I "$IFACE" -o delete >/dev/null 2>&1
    if [ -d "$EVIDENCE" ] && [ -n "$W" ]; then
        lvm lvs -a -o lv_name,lv_uuid,lv_size,lv_attr,origin,lv_tags,data_percent "$VG" \
            > "$EVIDENCE/lvs-final.txt" 2>&1
        find /sys/kernel/config/target/iscsi -maxdepth 1 -name "$PREFIX:*" > "$EVIDENCE/lio-final.txt" 2>&1
        dmesg 2>/dev/null | grep -iE 'iscsi|target|thin|dm-' | tail -n 300 > "$EVIDENCE/dmesg.txt"
        cp "$W"/*.toml "$EVIDENCE/" 2>/dev/null
    fi
    stop_bg server
    lio_cleanup
    stop_helper
    stop_bg dnsmasq
    if lvm vgs "$VG" >/dev/null 2>&1; then
        lvm lvremove -y "$VG" >/dev/null 2>&1
        lvm vgremove -y "$VG" >/dev/null 2>&1
    fi
    iptables -w -D INPUT -i lo -p tcp --dport 3260 -j DROP 2>/dev/null
    iptables -w -D OUTPUT -o lo -p tcp --sport 3260 -j DROP 2>/dev/null
    if dmsetup info "$PV_DM" >/dev/null 2>&1; then
        lvm pvremove -y "/dev/mapper/$PV_DM" >/dev/null 2>&1
        dmsetup remove "$PV_DM" >/dev/null 2>&1
    fi
    local dev
    for dev in "$LOOP" "$LOOP2"; do
        [ -n "$dev" ] || continue
        lvm pvremove -y "$dev" >/dev/null 2>&1
        losetup -d "$dev" 2>/dev/null
    done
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
    [ "$(id -u)" -eq 0 ] || die "run as root (LVM, LIO, namespaces, taps, dnsmasq)"
    local tool
    for tool in ip qemu-system-x86_64 dnsmasq python3 lvm losetup iscsiadm curl setpriv \
        grub-mkstandalone mkfs.vfat mmd mcopy sfdisk blkdiscard blockdev cmp dmsetup iptables thin_check; do
        command -v "$tool" >/dev/null || die "missing tool: $tool"
    done
    local f
    for f in "$BIN/diskora" "$BIN/diskora-server" "$BIN/diskora-helper" \
        "$IPXE_DIR/ipxe.efi" "$OVMF_CODE" "$OVMF_VARS"; do
        [ -f "$f" ] || die "missing file: $f"
    done
    local m
    # The confined helper cannot load modules (ProtectKernelModules), as in its
    # unit, where ExecStartPre loads them first.
    for m in target_core_mod target_core_iblock iscsi_target_mod dm_thin_pool dm_snapshot dm_cache dm_flakey; do
        modprobe "$m" || die "cannot load kernel module $m"
    done
    mountpoint -q /sys/kernel/config || mount -t configfs none /sys/kernel/config
    python3 -c 'import rtslib_fb' || die "python3-rtslib-fb is not installed (used for cleanup only)"
    lvm vgs "$VG" >/dev/null 2>&1 && die "volume group $VG exists; remove it first"
    systemctl start iscsid.socket iscsid >/dev/null 2>&1 || iscsid >/dev/null 2>&1 || true
    if [ -w /dev/kvm ]; then
        ACCEL=kvm CPU=host BOOT_TIMEOUT=${BOOT_TIMEOUT:-180}
    else
        ACCEL=tcg CPU=max BOOT_TIMEOUT=${BOOT_TIMEOUT:-900}
    fi
}

record_environment() {
    {
        echo "date_utc: $(date -u +%FT%TZ)"
        echo "host: $(uname -srmo)"
        grep -E '^(PRETTY_NAME|VERSION_ID)=' /etc/os-release 2>/dev/null
        echo "accel: $ACCEL"
        echo "lvm: $(lvm version | head -n 3 | tr '\n' ' ')"
        echo "qemu: $(qemu-system-x86_64 --version | head -n1)"
        echo "dnsmasq: $(dnsmasq --version | head -n1)"
        echo "open-iscsi: $(iscsiadm --version)"
        echo "--- packages"
        dpkg-query -W lvm2 thin-provisioning-tools open-iscsi qemu-system-x86 ovmf seabios ipxe \
            ipxe-qemu dnsmasq-base "linux-modules-extra-$(uname -r)" 2>/dev/null || true
        echo "--- kernel modules"
        for m in target_core_mod target_core_iblock iscsi_target_mod dm_thin_pool; do
            echo "$m $(modinfo -F version "$m" 2>/dev/null) $(modinfo -n "$m" 2>/dev/null)"
        done
        echo "--- diskora"
        "$BIN/diskora" --version
        sha256sum "$BIN/diskora" "$BIN/diskora-server" "$BIN/diskora-helper"
        echo "--- sources"
        sha256sum "$W/import/legacy.img" "$W/import/uefi.img"
    } > "$EVIDENCE/environment.txt" 2>&1
}

# ---------------------------------------------------------------- setup

build_pool() {
    log "creating a disposable thin pool on a loop device"
    truncate -s 6G "$W/pool.img"
    LOOP=$(losetup --find --show "$W/pool.img")
    # The PV is a device-mapper layer over the loop device, so the power-loss
    # scenario can switch it to drop every write. The 1 MiB offset keeps
    # LVM from also seeing the PV label on the loop device itself.
    PV_SECTORS=$(($(blockdev --getsz "$LOOP") - 2048))
    dmsetup create "$PV_DM" --table "0 $PV_SECTORS linear $LOOP 2048"
    local pv=/dev/mapper/$PV_DM
    lvm pvcreate -y "$pv" > /dev/null
    lvm vgcreate -y "$VG" "$pv" > /dev/null
    lvm lvcreate -y --type thin-pool -L 4G --poolmetadatasize 64M -n pool "$VG" "$pv" > /dev/null
    # Fail writes at once when the pool is full instead of queueing them for
    # no_space_timeout, so the exhaustion scenario is deterministic.
    lvm lvchange -y --errorwhenfull y "$VG/pool" > /dev/null
    # A second device stands in for NVMe and holds only the cache volume.
    truncate -s 1G "$W/nvme.img"
    LOOP2=$(losetup --find --show "$W/nvme.img")
    lvm pvcreate -y "$LOOP2" > /dev/null
    lvm vgextend -y "$VG" "$LOOP2" > /dev/null
    lvm lvcreate -y -L 256M -n nvme "$VG" "$LOOP2" > /dev/null
    lvm lvs -a "$VG" > "$EVIDENCE/lvs-initial.txt"
    result setup thin-pool passed "{\"loop\":\"$LOOP\",\"size\":\"4G\",\"cache_device\":\"$LOOP2\"}"
}

build_users() {
    id -u "$SVC" >/dev/null 2>&1 || useradd --system --no-create-home --shell /usr/sbin/nologin "$SVC"
    SVC_UID=$(id -u "$SVC")
    SVC_GID=$(id -g "$SVC")
}

build_network() {
    log "building isolated network"
    ip netns del "$NS" 2>/dev/null || true
    ip netns add "$NS"
    ip -n "$NS" link set lo up
    ip -n "$NS" link add br-s type bridge stp_state 0
    ip -n "$NS" link set br-s up
    ip link del "$HOST_IF" 2>/dev/null || true
    ip link add "$HOST_IF" type veth peer name sw-sys0 netns "$NS"
    ip -n "$NS" link set sw-sys0 master br-s up
    sysctl -qw "net.ipv6.conf.$HOST_IF.disable_ipv6=1"
    ip addr add "$SRV/24" dev "$HOST_IF"
    ip link set "$HOST_IF" up

    install -d -m 0755 "$W/tftp"
    install -m 0644 "$IPXE_DIR/ipxe.efi" "$W/tftp/"
    cat > "$W/dnsmasq.conf" <<EOF
port=0
interface=$HOST_IF
bind-interfaces
log-dhcp
dhcp-range=192.168.81.100,192.168.81.150,255.255.255.0,10m
dhcp-leasefile=$W/dnsmasq.leases
dhcp-match=set:ipxe,175
dhcp-userclass=set:ipxe,iPXE
dhcp-match=set:efi64,option:client-arch,7
dhcp-match=set:efi64,option:client-arch,9
dhcp-boot=tag:!ipxe,tag:efi64,ipxe.efi
dhcp-boot=tag:ipxe,http://$SRV:$HTTP_PORT/boot/v1/entry.ipxe
enable-tftp
tftp-root=$W/tftp
EOF
    dnsmasq --test --conf-file="$W/dnsmasq.conf" > "$EVIDENCE/dnsmasq-test.txt" 2>&1 \
        || die "dnsmasq --test rejected the config"
    start_bg dnsmasq "$EVIDENCE/dnsmasq.log" dnsmasq --keep-in-foreground --conf-file="$W/dnsmasq.conf" \
        --pid-file="$W/dnsmasq.pid" --log-facility=- --user=nobody --group=nogroup
    wait_for 10 grep -q "TFTP root is" "$EVIDENCE/dnsmasq.log" || die "dnsmasq did not start"
}

write_configs() { # max_data_percent [max_booting]
    cat > "$W/helper.toml" <<EOF
allowed_uids = [$SVC_UID]
socket_gid = $SVC_GID
socket = "$W/run/helper.sock"
volume_group = "$VG"
thin_pool = "pool"
portal = "$PORTAL"
iqn_prefix = "$PREFIX"
import_dirs = ["$W/import", "$W/backup"]
export_dirs = ["$W/export", "$W/backup"]
cache_volume = "nvme"
EOF
    cat > "$W/diskora.toml" <<EOF
[admin]
listen = "$ADMIN"
token_file = "$W/admin.token"

[catalog]
path = "$W/state/catalog.db"

[boot]
mode = "proxy"
interface = "$HOST_IF"
subnet = "192.168.81.0/24"
boot_address = "$SRV"
http_port = $HTTP_PORT
tftp_root = "$W/tftp"

[storage]
helper_socket = "$W/run/helper.sock"
portal = "$PORTAL"
initiator_prefix = "$PREFIX"
max_data_percent = $1
snapshot_retention = 3

[storage.bootstorm]
max_booting = ${2:-16}
boot_window_seconds = 20
retry_seconds = 5

[backup]
dir = "$W/backup"
EOF
}

build_service() {
    install -d -m 0755 "$W/run" "$W/import" "$W/export"
    install -d -m 0750 -o "$SVC" -g "$SVC" "$W/state"
    # Backups: the server writes the catalog copy and manifest, the helper
    # (root) the image files, readable by the server's group.
    install -d -m 0770 -o root -g "$SVC" "$W/backup"
    head -c 32 /dev/urandom | base64 > "$W/admin.token"
    chown "$SVC:$SVC" "$W/admin.token"
    chmod 0600 "$W/admin.token"
    write_configs 85
    "$BIN/diskora-helper" --config "$W/helper.toml" --check > "$EVIDENCE/helper-check.txt" 2>&1 \
        || die "diskora-helper --check failed: $(cat "$EVIDENCE/helper-check.txt")"
    start_helper
    start_server
}

# The hardening directives of boot/systemd/diskora-helper.service, as
# systemd-run properties. PrivateTmp and ProtectHome are left out: the lab
# keeps its files under /tmp and its binaries under the checkout.
helper_sandbox_props() {
    local unit="$REPO/boot/systemd/diskora-helper.service" in_service=false line key
    while IFS= read -r line; do
        case "$line" in
            '[Service]') in_service=true; continue ;;
            '['*) in_service=false; continue ;;
            '' | '#'*) continue ;;
        esac
        $in_service || continue
        key=${line%%=*}
        case "$key" in
            Type | User | Group | Exec* | Restart* | RuntimeDirectory* | PrivateTmp | ProtectHome) continue ;;
        esac
        printf '%s\0' "-p" "$line"
    done < "$unit"
}

start_helper() {
    # A killed helper leaves its socket behind; wait for the new one.
    rm -f "$W/run/helper.sock"
    if [ "${HELPER_SANDBOX:-1}" = 1 ] && command -v systemd-run >/dev/null; then
        local props=()
        mapfile -d '' props < <(helper_sandbox_props)
        printf '%s\n' "${props[@]}" | grep -v '^-p$' > "$EVIDENCE/helper-sandbox.txt"
        systemctl reset-failed dsk-helper.service 2>/dev/null || true
        start_bg helper "$EVIDENCE/helper.log" systemd-run --unit=dsk-helper --quiet --pipe --wait \
            --collect "${props[@]}" "$BIN/diskora-helper" --config "$W/helper.toml"
        HELPER_SANDBOXED=1
    else
        start_bg helper "$EVIDENCE/helper.log" "$BIN/diskora-helper" --config "$W/helper.toml"
        HELPER_SANDBOXED=0
    fi
    wait_for 15 test -S "$W/run/helper.sock" || die "helper socket did not appear: $(tail -n 5 "$EVIDENCE/helper.log")"
}

stop_helper() { # [signal]
    if [ "${HELPER_SANDBOXED:-0}" = 1 ]; then
        systemctl kill --signal="${1:-TERM}" dsk-helper.service 2>/dev/null || true
        wait_for 10 sh -c '! systemctl is-active --quiet dsk-helper.service' || true
        systemctl stop dsk-helper.service 2>/dev/null || true
    fi
    stop_bg helper "${1:-TERM}"
}

start_server() {
    start_bg server "$EVIDENCE/server.log" setpriv --reuid "$SVC_UID" --regid "$SVC_GID" --clear-groups \
        env DISKORA_LOG=info "$BIN/diskora-server" --config "$W/diskora.toml"
    wait_for 30 dsk status || die "diskora-server did not become ready: $(tail -n 5 "$EVIDENCE/server.log")"
}

# ---------------------------------------------------------------- VMs

vm_start() { # name firmware mac console
    local name=$1 fw=$2 mac=$3 console=$4
    TAPS=$((TAPS + 1))
    local tap="dsksys$TAPS"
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
    VMTAP[$name]=$tap
    start_bg "vm-$name" "$EVIDENCE/$name.qemu.log" ip netns exec "$NS" qemu-system-x86_64 "${args[@]}"
}

vm_stop() { # name
    stop_bg "vm-$1" KILL
    ip -n "$NS" link del "${VMTAP[$1]}" 2>/dev/null || true
    unset "VMTAP[$1]"
}

# ---------------------------------------------------------------- catalog helpers

client_id() { # mac
    dsk --json clients list | jget "next(c['id'] for c in d['clients'] if c['mac'] == '$1')"
}

discover() { # mac
    curl -fsS "http://$SRV:$HTTP_PORT/boot/v1/clients/$1.ipxe" > /dev/null
}

enroll_assign() { # mac image writeback
    discover "$1"
    local id
    id=$(client_id "$1")
    dsk clients enroll "$id" > /dev/null
    dsk clients assign "$id" system-disk --image "$2" --writeback "$3" > /dev/null
    echo "$id"
}

session_field() { # client-id python-expr over d['session']
    dsk --json clients session "$1" | jget "$2"
}

logged_in() { # client-id
    [ "$(session_field "$1" "len(d.get('logged_in') or [])")" -gt 0 ]
}

detached() { # client-id
    [ "$(session_field "$1" "len(d.get('logged_in') or [])")" -eq 0 ]
}

lv_exists() { # name
    lvm lvs "$VG/$1" >/dev/null 2>&1
}

target_exists() { # session volume name
    [ -d "/sys/kernel/config/target/iscsi/$PREFIX:$1" ]
}

version_field() { # image number expr-over-v
    dsk --json images show "$1" | jget "next($3 for v in d['versions'] if v['number'] == $2)"
}

# ---------------------------------------------------------------- scenarios

scenario_helper() {
    log "=== helper peer checks"
    local reply
    reply=$(setpriv --reuid nobody --regid "$SVC_GID" --clear-groups python3 - "$W/run/helper.sock" <<'EOF'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(b'{"op":"pool_status"}\n')
print(s.recv(4096).decode())
EOF
    ) || die "could not reach the helper socket as nobody"
    echo "$reply" > "$EVIDENCE/helper-forbidden.json"
    grep -q '"forbidden"' <<< "$reply" || die "helper served a peer outside allowed_uids: $reply"
    reply=$(setpriv --reuid "$SVC_UID" --regid "$SVC_GID" --clear-groups python3 - "$W/run/helper.sock" <<'EOF'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(b'{"op":"volume_remove","volume":{"name":"root","uuid":"x"}}\n')
print(s.recv(4096).decode())
EOF
    )
    echo "$reply" > "$EVIDENCE/helper-invalid.json"
    grep -q '"invalid_request"' <<< "$reply" || die "helper accepted a foreign volume name: $reply"
    result helper peer-checks passed
}

scenario_images() {
    log "=== images: import and publish on the real pool"
    local image
    for image in legacy uefi; do
        dsk images create "$image" > /dev/null
        dsk images import "$image" "$W/import/$image.img" > "$EVIDENCE/import-$image.txt" \
            || die "import of $image failed: $(cat "$EVIDENCE/import-$image.txt")"
        dsk images publish "$image" 1 > /dev/null || die "publish of $image failed"
        local vol attr tags
        vol=$(version_field "$image" 1 "v['volume_name']")
        attr=$(lvm lvs --noheadings -o lv_attr "$VG/$vol" | tr -d ' ')
        tags=$(lvm lvs --noheadings -o lv_tags "$VG/$vol" | tr -d ' ')
        [ "${attr:1:1}" = r ] || die "$image base $vol is not read-only ($attr)"
        [ "$tags" = diskora ] || die "$image base $vol is not tagged diskora ($tags)"
        cmp -n "$(stat -c %s "$W/import/$image.img")" "/dev/$VG/$vol" "$W/import/$image.img" \
            || die "$image base differs from its source"
        result images "$image" passed "{\"volume\":\"$vol\",\"attr\":\"$attr\"}"
    done
    dsk --json images list > "$EVIDENCE/images.json"
}

boot_check() { # scenario firmware mac client-id
    local scenario=$1 fw=$2 mac=$3 id=$4 console="$EVIDENCE/$1.console.log"
    vm_start "$scenario" "$fw" "$mac" "$console"
    if ! wait_for "$BOOT_TIMEOUT" grep -q DISKORA_SAN_READY "$console"; then
        vm_stop "$scenario"
        die "$scenario: no DISKORA_SAN_READY within ${BOOT_TIMEOUT}s"
    fi
    BOOT_SECONDS=$((SECONDS - VM_STARTED_AT))
    grep -q DISKORA_SAN_HANDOFF "$console" || die "$scenario: ready marker without handoff marker"
    sleep 5
    logged_in "$id" || die "$scenario: client not logged in after the handoff"
}

wait_detached() { # client-id
    # A killed VM's session ends when LIO's NOP-In times out.
    wait_for 150 detached "$1" || die "session of $1 did not end"
}

scenario_legacy_and_detach() {
    log "=== legacy persistent boot, then verified detach"
    local id session vol
    id=$(enroll_assign "$MAC_LEGACY" legacy persistent)
    boot_check legacy legacy "$MAC_LEGACY" "$id"
    session=$(session_field "$id" "d['session']['id']")
    vol=$(session_field "$id" "d['session']['volume_name']")
    dsk --json clients session "$id" > "$EVIDENCE/legacy.session.json"
    result legacy sanboot passed "{\"seconds_to_ready\":$BOOT_SECONDS,\"session\":\"$session\"}"

    if dsk clients reset "$id" > "$EVIDENCE/detach-refused.txt" 2>&1; then
        die "reset succeeded while the client was logged in"
    fi
    grep -q session_attached "$EVIDENCE/detach-refused.txt" || die "reset failed for another reason"
    lv_exists "$vol" || die "refused reset removed the volume"
    target_exists "$vol" || die "refused reset removed the export"
    logged_in "$id" || die "refused reset dropped the session"
    result detach refused-while-attached passed

    vm_stop legacy
    wait_detached "$id"
    dsk clients reset "$id" > "$EVIDENCE/detach-accepted.txt" || die "reset failed after detach"
    lv_exists "$vol" && die "reset left $vol"
    target_exists "$vol" && die "reset left the export of $vol"
    result detach accepted-after-detach passed
    LEGACY_ID=$id
}

scenario_uefi() {
    log "=== uefi persistent boot"
    local id
    id=$(enroll_assign "$MAC_UEFI" uefi persistent)
    boot_check uefi uefi "$MAC_UEFI" "$id"
    result uefi sanboot passed "{\"seconds_to_ready\":$BOOT_SECONDS}"
    UEFI_BASELINE=$BOOT_SECONDS
    vm_stop uefi
}

scenario_disposable() {
    log "=== disposable: a new volume per boot"
    local id=$LEGACY_ID first_vol second
    dsk clients assign "$id" system-disk --image legacy --writeback disposable > /dev/null
    boot_check disposable-1 legacy "$MAC_LEGACY" "$id"
    first_vol=$(session_field "$id" "d['session']['volume_name']")
    vm_stop disposable-1
    wait_detached "$id"
    boot_check disposable-2 legacy "$MAC_LEGACY" "$id"
    second=$(session_field "$id" "d['session']['volume_name']")
    vm_stop disposable-2
    [ "$first_vol" != "$second" ] || die "disposable client kept its volume across boots"
    lv_exists "$first_vol" && die "the first disposable volume was not removed"
    result disposable two-boots passed "{\"first\":\"$first_vol\",\"second\":\"$second\"}"
}

# Logs in from the host with a client's identity, taken from its boot script.
host_login() { # mac
    local script
    script=$(curl -fsS "http://$SRV:$HTTP_PORT/boot/v1/clients/$1.ipxe")
    H_INIT=$(sed -n 's/^set initiator-iqn //p' <<< "$script")
    H_USER=$(sed -n 's/^set username //p' <<< "$script")
    H_PASS=$(sed -n 's/^set password //p' <<< "$script")
    H_TIQN=$(sed -n 's/^sanboot --keep iscsi:[^:]*::[0-9]*::\([^ ]*\) .*/\1/p' <<< "$script")
    [ -n "$H_TIQN" ] || die "no sanboot line in the boot script of $1"
    iscsiadm -m iface -I "$IFACE" -o new > /dev/null 2>&1 || true
    iscsiadm -m iface -I "$IFACE" -o update -n iface.initiatorname -v "$H_INIT" > /dev/null
    iscsiadm -m node -o new -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" > /dev/null
    local kv k v
    for kv in "node.session.auth.authmethod=CHAP" "node.session.auth.username=$H_USER" \
        "node.session.auth.password=$H_PASS"; do
        k=${kv%%=*} v=${kv#*=}
        iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" -o update -n "$k" -v "$v" > /dev/null
    done
    iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" --login > /dev/null \
        || die "host initiator could not log in as $H_INIT"
    wait_for 30 host_device || die "no block device for $H_TIQN"
    H_DEV=$(host_device)
}

host_device() { # the logged-in LUN's by-path link
    local link
    for link in /dev/disk/by-path/*"-iscsi-$H_TIQN-lun-0"; do
        [ -b "$link" ] && { echo "$link"; return 0; }
    done
    return 1
}

host_logout() {
    sync
    iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" --logout > /dev/null || true
    iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" -o delete > /dev/null || true
}

# 4 KiB at 8 MiB (block 2048) by default: inside the 16 MiB legacy image,
# away from its boot code.
write_marker() { # device text [4k-block]
    local blk="$W/marker-${3:-2048}.blk"
    python3 -c "import sys; sys.stdout.buffer.write(sys.argv[1].encode().ljust(4096, b'\0'))" "$2" \
        > "$blk"
    dd if="$blk" of="$1" bs=4096 seek="${3:-2048}" count=1 oflag=direct conv=notrunc,fsync status=none
}

read_marker() { # device [4k-block]
    dd if="$1" bs=4096 skip="${2:-2048}" count=1 iflag=direct status=none | tr -d '\0'
}

scenario_write_and_snapshot() {
    log "=== guest write through a real initiator, persistence, snapshot and restore"
    local id session vol base_vol snap
    id=$(enroll_assign "$MAC_HOST" legacy persistent)
    host_login "$MAC_HOST"
    session=$(session_field "$id" "d['session']['id']")
    vol=$(session_field "$id" "d['session']['volume_name']")
    write_marker "$H_DEV" DISKORA_GUEST_WRITE_1
    blockdev --flushbufs "$H_DEV"
    host_logout
    [ "$(read_marker "/dev/$VG/$vol")" = DISKORA_GUEST_WRITE_1 ] || die "the write is not on $vol"
    base_vol=$(version_field legacy 1 "v['volume_name']")
    cmp -n "$(stat -c %s "$W/import/legacy.img")" "/dev/$VG/$base_vol" "$W/import/legacy.img" \
        || die "the base changed after a client write"
    result write flushed-to-private-volume passed "{\"volume\":\"$vol\"}"

    # Next boot of a persistent client: same session, same data.
    host_login "$MAC_HOST"
    [ "$(session_field "$id" "d['session']['id']")" = "$session" ] || die "persistent session replaced"
    [ "$(read_marker "$H_DEV")" = DISKORA_GUEST_WRITE_1 ] || die "the write did not survive a reboot"
    result write survives-reboot passed

    dsk --json clients snapshot "$id" --keep --label rehearsal > "$EVIDENCE/snapshot.json" \
        || die "snapshot failed"
    snap=$(jget "d['result']['snapshot_id']" < "$EVIDENCE/snapshot.json")
    write_marker "$H_DEV" DISKORA_GUEST_WRITE_2
    host_logout
    dsk clients restore "$id" "$snap" > "$EVIDENCE/restore.txt" || die "restore failed: $(cat "$EVIDENCE/restore.txt")"
    lv_exists "$vol" && die "restore left the replaced volume"
    host_login "$MAC_HOST"
    [ "$(read_marker "$H_DEV")" = DISKORA_GUEST_WRITE_1 ] || die "restore did not bring back the snapshot's data"
    host_logout
    cmp -n "$(stat -c %s "$W/import/legacy.img")" "/dev/$VG/$base_vol" "$W/import/legacy.img" \
        || die "the base changed after snapshot and restore"
    result snapshot restore passed "{\"snapshot\":\"$snap\"}"
    HOST_ID=$id
}

cache_field() { # python expr over d (the cache view)
    dsk --json storage cache status | jget "$1"
}

pool_data_segtype() {
    lvm lvs -a --noheadings -o lv_name,segtype "$VG" | awk '$1 ~ /^\[?pool(_tdata)?\]?$/ {print $2}' | sort -u | tr '\n' ' '
}

scenario_cache_attach() {
    log "=== cache: writethrough dm-cache in front of the pool's data"
    [ "$(cache_field "d['configured'] and not d['attached']")" = True ] || die "cache not configured and detached"
    dsk storage cache attach > "$EVIDENCE/cache-attach.txt" 2>&1 || die "cache attach failed: $(cat "$EVIDENCE/cache-attach.txt")"
    lvm lvs -a -o lv_name,segtype,cache_mode,devices "$VG" > "$EVIDENCE/lvs-cached.txt"
    grep -q writethrough "$EVIDENCE/lvs-cached.txt" || die "LVM does not report a writethrough cache"
    [ "$(cache_field "d['mode']")" = writethrough ] || die "the cache is not writethrough"
    result cache attached passed "{\"segtypes\":\"$(pool_data_segtype)\"}"

    local before after
    before=$(cache_field "(d['read_hits'] or 0) + (d['read_misses'] or 0)")
    boot_check cache-boot legacy "$MAC_LEGACY" "$LEGACY_ID"
    vm_stop cache-boot
    wait_detached "$LEGACY_ID"
    after=$(cache_field "(d['read_hits'] or 0) + (d['read_misses'] or 0)")
    [ "$after" -gt "$before" ] || die "no reads went through the cache ($before -> $after)"
    dsk --json storage cache status > "$EVIDENCE/cache-after-boot.json"
    result cache boot-through-cache passed "{\"reads_before\":$before,\"reads_after\":$after,\"seconds_to_ready\":$BOOT_SECONDS}"
}

scenario_cache_detach() {
    log "=== cache: detach keeps every acknowledged write on the pool"
    [ "$(cache_field "d['dirty_blocks'] or 0")" -eq 0 ] || die "a writethrough cache has dirty blocks"
    dsk storage cache detach > "$EVIDENCE/cache-detach.txt" 2>&1 || die "cache detach failed: $(cat "$EVIDENCE/cache-detach.txt")"
    [ "$(cache_field "d['attached']")" = False ] || die "the cache is still attached"
    lvm lvs "$VG/nvme" > /dev/null 2>&1 || die "detach removed the cache volume"
    local vol
    vol=$(session_field "$HOST_ID" "d['session']['volume_name']")
    [ "$(read_marker "/dev/$VG/$vol")" = DISKORA_GUEST_WRITE_1 ] || die "data written under the cache is not on the pool"
    result cache detached-data-on-pool passed "{\"segtypes\":\"$(pool_data_segtype)\"}"
}

host_lun() { # lun: the logged-in target's LUN by-path link
    local link
    for link in /dev/disk/by-path/*"-iscsi-$H_TIQN-lun-$1"; do
        [ -b "$link" ] && { echo "$link"; return 0; }
    done
    return 1
}

# 32 MiB of distinct 1 MiB chunks; chunk i of image <seed> is fixed by seed and i.
make_game() { # path seed [chunk-seed-overrides as i=seed ...]
    python3 - "$@" <<'EOF'
import hashlib, sys
path, seed, overrides = sys.argv[1], sys.argv[2], dict(a.split("=") for a in sys.argv[3:])
with open(path, "wb") as f:
    for i in range(32):
        s = overrides.get(str(i), seed)
        f.write(hashlib.sha256(f"{s}-{i}".encode()).digest() * (1 << 15))
EOF
    chmod 0644 "$1"
}

chunk_sum() { # device-or-file chunk-index (1 MiB chunks)
    dd if="$1" bs=1M skip="$2" count=1 status=none | sha256sum | cut -d' ' -f1
}

game_disk_field() { # client-id expr over d (the first live game disk)
    dsk --json games list "$1" | jget "$2"
}

published_number() { # image
    dsk --json images show "$1" | jget "d['published_version']"
}

game_published_is() { # number
    [ "$(published_number game)" = "$1" ]
}

scenario_games() {
    log "=== games: a shared game base on LUN 1, private writes, staged update, promotion, rollback"
    make_game "$W/import/game-v1.img" v1
    make_game "$W/import/game-v2.img" v1 7=v2
    dsk images create game --kind game > /dev/null || die "cannot create a game image"
    dsk images import game "$W/import/game-v1.img" > "$EVIDENCE/games-import.txt" \
        || die "game import failed: $(cat "$EVIDENCE/games-import.txt")"
    dsk images publish game 1 > /dev/null || die "game publish failed"
    local base1 a b mac_a=52:54:00:d5:06:01 mac_b=52:54:00:d5:06:02
    base1=$(version_field game 1 "v['volume_name']")
    a=$(enroll_assign "$mac_a" legacy persistent)
    b=$(enroll_assign "$mac_b" legacy persistent)
    dsk games assign "$a" game --lun 1 --writeback disposable > /dev/null || die "game assign failed"
    dsk games assign "$b" game --lun 1 --writeback disposable > /dev/null || die "game assign failed"

    # A: LUN 1 holds the game base; A's write lands on A's game disk only.
    host_login "$mac_a"
    wait_for 30 host_lun 1 || die "A sees no LUN 1"
    local g disk_a session_a
    g=$(host_lun 1)
    cmp -n 32M "$g" "$W/import/game-v1.img" || die "A's LUN 1 differs from the game base"
    write_marker "$g" DISKORA_GAME_WRITE_A
    blockdev --flushbufs "$g"
    disk_a=$(game_disk_field "$a" "d['disks'][0]['volume_name']")
    session_a=$(session_field "$a" "d['session']['volume_name']")
    ls -l "/sys/kernel/config/target/iscsi/$PREFIX:$session_a/tpgt_1/lun/" > "$EVIDENCE/games-luns.txt"
    host_logout
    [ -d "/sys/kernel/config/target/iscsi/$PREFIX:$session_a/tpgt_1/lun/lun_1" ] \
        || die "the export of A has no lun_1"
    [ "$(read_marker "/dev/$VG/$disk_a")" = DISKORA_GAME_WRITE_A ] || die "A's write is not on its game disk"
    cmp -n 32M "/dev/$VG/$base1" "$W/import/game-v1.img" || die "the game base changed after A's write"
    result games lun1-private-write passed "{\"game_disk\":\"$disk_a\"}"

    # B: the same base, none of A's write. B stays logged in.
    host_login "$mac_b"
    wait_for 30 host_lun 1 || die "B sees no LUN 1"
    g=$(host_lun 1)
    cmp -n 32M "$g" "$W/import/game-v1.img" || die "B's LUN 1 is not the clean game base"
    result games clients-isolated passed

    # GameSync: stage an incremental update while B runs.
    dsk --json images update game "$W/import/game-v2.img" --note "rehearsal patch" \
        > "$EVIDENCE/games-update.json" || die "update failed: $(cat "$EVIDENCE/games-update.json")"
    local written base2
    written=$(jget "d['result']['written_bytes']" < "$EVIDENCE/games-update.json")
    [ "$written" -eq 1048576 ] || die "the update wrote $written bytes; one 1 MiB chunk changed"
    base2=$(version_field game 2 "v['volume_name']")
    cmp -n 32M "/dev/$VG/$base2" "$W/import/game-v2.img" || die "version 2 differs from its source"
    cmp -n 32M "/dev/$VG/$base1" "$W/import/game-v1.img" || die "the update changed version 1"
    lvm lvs -o lv_name,origin,lv_attr,data_percent "$VG/$base1" "$VG/$base2" > "$EVIDENCE/games-lvs-update.txt"
    result games staged-incremental-update passed "{\"written_bytes\":$written}"

    dsk images publish game 2 > /dev/null || die "publish of game v2 failed"
    [ "$(chunk_sum "$g" 7)" = "$(chunk_sum "$W/import/game-v1.img" 7)" ] \
        || die "B's game disk changed version while B was logged in"
    local script
    script=$(curl -fsS "http://$SRV:$HTTP_PORT/boot/v1/clients/$mac_b.ipxe")
    echo "$script" > "$EVIDENCE/games-retry.ipxe"
    grep -q 'sanboot' <<< "$script" && die "B got a new game disk while still logged in"
    grep -q '^sleep' <<< "$script" || die "B was not told to retry"
    host_logout
    result games running-client-keeps-version passed

    # A's next boot: a fresh disposable game disk on version 2.
    host_login "$mac_a"
    wait_for 30 host_lun 1 || die "A sees no LUN 1 after the update"
    g=$(host_lun 1)
    cmp -n 32M "$g" "$W/import/game-v2.img" || die "A's LUN 1 is not version 2 after a reboot"
    host_logout
    lv_exists "$disk_a" && die "A's old disposable game disk was not removed"
    result games next-boot-gets-new-version passed

    # Rollback, then a scheduled promotion back to version 2.
    dsk images rollback game > "$EVIDENCE/games-rollback.txt" || die "rollback failed"
    [ "$(published_number game)" = 1 ] || die "rollback did not return to version 1"
    host_login "$mac_a"
    wait_for 30 host_lun 1 || die "A sees no LUN 1 after the rollback"
    cmp -n 32M "$(host_lun 1)" "$W/import/game-v1.img" || die "A's LUN 1 is not version 1 after rollback"
    host_logout
    result games rollback passed
    local at
    at=$(date -u -d '+6 seconds' +%Y-%m-%dT%H:%M:%SZ)
    dsk --json images publish game 2 --at "$at" > "$EVIDENCE/games-scheduled.json" \
        || die "scheduled publish was refused: $(cat "$EVIDENCE/games-scheduled.json")"
    [ "$(jget "d['state']" < "$EVIDENCE/games-scheduled.json")" = queued ] || die "the scheduled job is not queued"
    [ "$(published_number game)" = 1 ] || die "the scheduled publication ran early"
    wait_for 40 game_published_is 2 || die "the scheduled publication did not run"
    dsk --json images show game > "$EVIDENCE/games-image.json"
    result games scheduled-promotion passed "{\"at\":\"$at\"}"

    # A reset removes the game disks with the export; nothing is left in LIO.
    local disk_b
    disk_a=$(game_disk_field "$a" "d['disks'][0]['volume_name']")
    disk_b=$(game_disk_field "$b" "d['disks'][0]['volume_name']")
    local c bs
    for c in "$a" "$b"; do
        dsk clients reset "$c" > /dev/null || die "reset of $c failed"
    done
    lv_exists "$disk_a" && die "reset left A's game disk"
    lv_exists "$disk_b" && die "reset left B's game disk"
    for bs in /sys/kernel/config/target/core/iblock_7480/dsk-g-*; do
        [ -e "$bs" ] && die "game disk backstore $bs outlived its export"
    done
    result games reset-removes-game-disks passed
}

scenario_storm() {
    log "=== storm: three clients at once, max_booting = 2"
    stop_bg server
    write_configs 85 2
    start_server
    local macs=(52:54:00:d5:04:01 52:54:00:d5:04:02 52:54:00:d5:04:03) ids=() i
    for i in 0 1 2; do
        ids+=("$(enroll_assign "${macs[$i]}" legacy persistent)")
    done
    local started=$SECONDS
    for i in 0 1 2; do
        vm_start "storm-$i" legacy "${macs[$i]}" "$EVIDENCE/storm-$i.console.log"
    done
    local peak=0 booting ready deadline=$((SECONDS + BOOT_TIMEOUT * 2)) times=()
    declare -A done_at=()
    while [ "$SECONDS" -lt "$deadline" ]; do
        booting=$(dsk --json storage metrics | jget "d['bootstorm']['booting']")
        [ "$booting" -gt "$peak" ] && peak=$booting
        ready=0
        for i in 0 1 2; do
            if grep -q DISKORA_SAN_READY "$EVIDENCE/storm-$i.console.log"; then
                ready=$((ready + 1))
                [ -n "${done_at[$i]:-}" ] || done_at[$i]=$((SECONDS - started))
            fi
        done
        [ "$ready" -eq 3 ] && break
        sleep 1
    done
    dsk --json storage metrics > "$EVIDENCE/storm-metrics.json"
    for i in 0 1 2; do vm_stop "storm-$i"; done
    [ "$ready" -eq 3 ] || die "storm: only $ready of 3 clients reached ready"
    [ "$peak" -le 2 ] || die "storm: $peak clients admitted at once (limit 2)"
    local deferred
    deferred=$(jget "d['bootstorm']['deferred_total']" < "$EVIDENCE/storm-metrics.json")
    [ "$deferred" -gt 0 ] || die "storm: no client was deferred"
    for i in 0 1 2; do times+=("${done_at[$i]}"); done
    result storm bounded-and-all-ready passed \
        "{\"peak_booting\":$peak,\"deferred\":$deferred,\"seconds_to_ready\":[$(IFS=,; echo "${times[*]}")]}"
    stop_bg server
    write_configs 85
    start_server
}

scenario_admission() {
    log "=== admission: thresholds read from the real pool"
    local data
    data=$(dsk --json storage status | jget "d['pool']['data_percent']")
    stop_bg server
    write_configs "$(python3 -c "print(max(0.1, $data / 2))")"
    start_server
    dsk clients reset "$HOST_ID" > /dev/null || die "reset before the admission check failed"
    local code
    code=$(curl -s -o /dev/null -w '%{http_code}' "http://$SRV:$HTTP_PORT/boot/v1/clients/$MAC_HOST.ipxe")
    [ "$code" = 503 ] || die "a boot past the threshold got $code"
    [ "$(session_field "$HOST_ID" "d['session'] is None")" = True ] || die "a session was created past the threshold"
    stop_bg server
    write_configs 85
    start_server
    result admission refused-past-threshold passed "{\"data_percent\":$data}"
}

# Starts an import of a large source and returns once it is copying.
import_in_flight() { # image
    dsk --json images import "$1" "$W/import/big.img" --no-wait > "$W/job.json"
    JOB=$(jget "d['id']" < "$W/job.json")
    local deadline=$((SECONDS + 60))
    while [ "$SECONDS" -lt "$deadline" ]; do
        local state
        state=$(dsk --json jobs show "$JOB" | jget "d['state'] + ' ' + str(d['progress_done'])")
        case "$state" in
            "running 0") ;;
            running*) return 0 ;;
            succeeded*|failed*|cancelled*) die "import finished before the fault could be injected: $state" ;;
        esac
        sleep 0.2
    done
    die "import never started copying"
}

check_fault_outcome() { # scenario image
    local number vol
    number=$(dsk --json images show "$2" | jget "max(v['number'] for v in d['versions'])")
    [ "$(version_field "$2" "$number" "v['state']")" = retired ] || die "$1: the draft was not retired"
    vol=$(version_field "$2" "$number" "v['volume_name']")
    [ "$(dsk --json images show "$2" | jget "d['published_version']")" = 1 ] || die "$1: published pointer moved"
    # The helper may still be finishing the cancelled copy; reconcile until the volume is gone.
    wait_for 60 sh -c "'$BIN/diskora' --config '$W/diskora.toml' storage reconcile >/dev/null; ! lvm lvs '$VG/$vol'" \
        || die "$1: reconciliation did not remove $vol"
    [ "$(dsk --json storage orphans | jget "len(d['volumes'])")" -eq 0 ] || die "$1: orphan volumes left"
    result "$1" pointer-kept-and-cleaned passed "{\"version\":$number,\"job\":\"$JOB\"}"
}

scenario_faults() {
    log "=== faults: SIGKILL mid-import"
    head -c 1024M /dev/urandom > "$W/import/big.img"
    chmod 0644 "$W/import/big.img"

    import_in_flight legacy
    stop_helper KILL
    dsk jobs wait "$JOB" > "$EVIDENCE/kill-helper-job.txt" 2>&1 && die "import succeeded without its helper"
    start_helper
    check_fault_outcome kill-helper legacy

    import_in_flight legacy
    stop_bg server KILL
    start_server
    [ "$(dsk --json jobs show "$JOB" | jget "d['error_code']")" = interrupted ] || die "kill-server: job not marked interrupted"
    check_fault_outcome kill-server legacy
}

# The host initiator reaches the portal over lo; these rules cut only its
# iSCSI traffic, not the VMs' (which arrive on $HOST_IF).
cut_host_link() {
    iptables -w -I INPUT -i lo -p tcp --dport 3260 -j DROP
    iptables -w -I OUTPUT -o lo -p tcp --sport 3260 -j DROP
}

restore_host_link() {
    iptables -w -D INPUT -i lo -p tcp --dport 3260 -j DROP
    iptables -w -D OUTPUT -o lo -p tcp --sport 3260 -j DROP
}

initiator_cache_type() { # the write cache mode the initiator sees on $H_DEV
    local disk
    disk=$(basename "$(readlink -f "$H_DEV")")
    cat /sys/block/"$disk"/device/scsi_disk/*/cache_type 2>/dev/null || echo unknown
}

scenario_link_loss() {
    log "=== link loss: the client's iSCSI traffic is dropped for 20 s during a write"
    local mac=52:54:00:d5:07:01 id session vol writer secs
    id=$(enroll_assign "$mac" legacy persistent)
    host_login "$mac"
    session=$(session_field "$id" "d['session']['id']")
    vol=$(session_field "$id" "d['session']['volume_name']")
    write_marker "$H_DEV" DISKORA_BEFORE_LINK_LOSS
    cut_host_link
    local t0=$SECONDS
    # Issued while the link is down: it waits in the initiator, and must
    # complete (and be flushed) once the link is back.
    write_marker "$H_DEV" DISKORA_DURING_LINK_LOSS 2050 &
    writer=$!
    sleep 20
    restore_host_link
    if ! wait_for 150 sh -c "! kill -0 $writer"; then
        kill "$writer" 2>/dev/null || true
        die "link-loss: the write issued during the outage never completed"
    fi
    wait "$writer" || die "link-loss: the write issued during the outage failed"
    secs=$((SECONDS - t0))
    [ "$(session_field "$id" "d['session']['id']")" = "$session" ] \
        || die "link-loss: the outage replaced the client's session"
    logged_in "$id" || die "link-loss: the client is not logged in after the outage"
    iscsiadm -m session -P 1 > "$EVIDENCE/link-loss-session.txt" 2>&1 || true
    host_logout
    [ "$(read_marker "/dev/$VG/$vol")" = DISKORA_BEFORE_LINK_LOSS ] || die "link-loss: data from before the outage is gone"
    [ "$(read_marker "/dev/$VG/$vol" 2050)" = DISKORA_DURING_LINK_LOSS ] || die "link-loss: the delayed write is not on the volume"
    result link-loss session-recovers passed "{\"outage_seconds\":20,\"write_completed_after_seconds\":$secs}"
    wait_detached "$id"
}

scenario_client_power_loss() {
    log "=== client power loss: the client vanishes mid-session, without a logout"
    local mac=52:54:00:d5:07:02 id vol secs
    id=$(enroll_assign "$mac" legacy persistent)
    host_login "$mac"
    vol=$(session_field "$id" "d['session']['volume_name']")
    write_marker "$H_DEV" DISKORA_BEFORE_CLIENT_POWER_LOSS
    cut_host_link
    local t0=$SECONDS
    wait_detached "$id"
    secs=$((SECONDS - t0))
    # The client "reboots": its old session is gone with it.
    timeout 90 iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" --logout > /dev/null 2>&1 || true
    iscsiadm -m node -T "$H_TIQN" -p "$PORTAL" -I "$IFACE" -o delete > /dev/null 2>&1 || true
    restore_host_link
    [ "$(read_marker "/dev/$VG/$vol")" = DISKORA_BEFORE_CLIENT_POWER_LOSS ] \
        || die "client-power-loss: flushed data is not on the volume"
    host_login "$mac"
    [ "$(session_field "$id" "d['session']['volume_name']")" = "$vol" ] \
        || die "client-power-loss: a persistent client got a new volume"
    [ "$(read_marker "$H_DEV")" = DISKORA_BEFORE_CLIENT_POWER_LOSS ] \
        || die "client-power-loss: the next boot does not see the flushed data"
    host_logout
    result client-power-loss detach-and-reboot passed "{\"seconds_to_detach\":$secs}"
    wait_detached "$id"
}

dm_switch() { # table: swap the PV's device-mapper table in place
    dmsetup load "$PV_DM" --table "$1"
    dmsetup suspend --noflush "$PV_DM"
    dmsetup resume "$PV_DM"
}

scenario_power_loss() {
    log "=== server power loss: every write after a flush point is lost"
    modprobe dm_flakey || die "dm_flakey is not available"
    local mac=52:54:00:d5:07:03 id vol base_vol cache writer
    id=$(enroll_assign "$mac" legacy persistent)
    host_login "$mac"
    vol=$(session_field "$id" "d['session']['volume_name']")
    base_vol=$(version_field legacy 1 "v['volume_name']")
    cache=$(initiator_cache_type)
    write_marker "$H_DEV" DISKORA_FLUSHED_BEFORE_POWER_LOSS
    # Unflushed writes are in flight when the power goes (10 to 14 MiB).
    dd if=/dev/urandom of="$H_DEV" bs=64k seek=160 count=64 oflag=direct status=none 2>/dev/null &
    writer=$!
    sleep 0.2
    # The cut: from here on, the server's disk acknowledges writes and keeps
    # none of them, as if the machine lost power at this instant.
    dm_switch "0 $PV_SECTORS flakey $LOOP 2048 0 1 1 drop_writes"
    stop_bg server KILL
    stop_helper KILL
    wait "$writer" 2>/dev/null || true
    host_logout
    # Kernel target state does not survive a reboot; nor do active LVs.
    lio_cleanup
    lvm vgchange -an "$VG" > "$EVIDENCE/powerloss-deactivate.txt" 2>&1 || {
        dmsetup info -c >> "$EVIDENCE/powerloss-deactivate.txt" 2>&1
        die "cannot deactivate $VG after the cut: $(tail -n 3 "$EVIDENCE/powerloss-deactivate.txt")"
    }

    # Power comes back.
    dm_switch "0 $PV_SECTORS linear $LOOP 2048"
    echo 3 > /proc/sys/vm/drop_caches
    # The table reload is a udev change event, and LVM autoactivates the VG
    # on it. Undo that, so the metadata can be checked offline first.
    udevadm settle
    lvm vgchange -an "$VG" >> "$EVIDENCE/powerloss-deactivate.txt" 2>&1 || true
    udevadm settle
    if lvm lvchange -ay -y "$VG/pool_tmeta" > "$EVIDENCE/powerloss-tmeta.txt" 2>&1; then
        thin_check "/dev/$VG/pool_tmeta" > "$EVIDENCE/powerloss-thin-check.txt" 2>&1 \
            || die "thin_check found damage after the power loss: $(tail -n 5 "$EVIDENCE/powerloss-thin-check.txt")"
        lvm lvchange -an "$VG/pool_tmeta" >> "$EVIDENCE/powerloss-tmeta.txt" 2>&1
        result power-loss thin-metadata-consistent passed
    else
        result power-loss thin-metadata-consistent skipped '{"reason":"component activation of pool_tmeta failed"}'
    fi
    # Boot-time activation; LVM runs thin_check on the pool itself here.
    lvm vgchange -aay "$VG" > "$EVIDENCE/powerloss-activate.txt" 2>&1 \
        || die "the pool does not activate after the power loss: $(tail -n 5 "$EVIDENCE/powerloss-activate.txt")"
    lvm lvs -a -o lv_name,lv_attr,data_percent,metadata_percent,lv_health_status "$VG" \
        > "$EVIDENCE/powerloss-lvs.txt"
    [ "$(read_marker "/dev/$VG/$vol")" = DISKORA_FLUSHED_BEFORE_POWER_LOSS ] \
        || die "power-loss: flushed data was lost (initiator cache: $cache)"
    cmp -n "$(stat -c %s "$W/import/legacy.img")" "/dev/$VG/$base_vol" "$W/import/legacy.img" \
        || die "power-loss: the base changed"
    result power-loss flushed-data-survives passed "{\"initiator_cache\":\"$cache\"}"

    # The services start as after a reboot and settle the dead session.
    start_helper
    start_server
    wait_for 60 detached "$id" || die "power-loss: the dead session was not settled after the restart"
    host_login "$mac"
    [ "$(read_marker "$H_DEV")" = DISKORA_FLUSHED_BEFORE_POWER_LOSS ] \
        || die "power-loss: the client does not see its flushed data after the restart"
    host_logout
    dsk --json storage orphans > "$EVIDENCE/powerloss-orphans.json" 2>&1 || true
    result power-loss service-recovers passed
    wait_detached "$id"
}

pool_data_percent() {
    lvm lvs --noheadings -o data_percent "$VG/pool" | tr -d ' '
}

scenario_exhaustion() {
    log "=== exhaustion: fill the thin pool's data under active clients"
    # A sparse 3 GiB source: its base takes almost no pool space, but each
    # client's private volume can grow to 3 GiB, and two of them do not fit.
    truncate -s 3G "$W/import/fill.img"
    chmod 0644 "$W/import/fill.img"
    dsk images create fill > /dev/null
    dsk images import fill "$W/import/fill.img" > "$EVIDENCE/import-fill.txt" \
        || die "import of the sparse source failed: $(cat "$EVIDENCE/import-fill.txt")"
    dsk images publish fill 1 > /dev/null
    local base_vol a b vol_a sum_a
    base_vol=$(version_field fill 1 "v['volume_name']")
    a=$(enroll_assign 52:54:00:d5:05:01 fill persistent)
    b=$(enroll_assign 52:54:00:d5:05:02 fill persistent)

    host_login 52:54:00:d5:05:01
    vol_a=$(session_field "$a" "d['session']['volume_name']")
    dd if=/dev/urandom of="$H_DEV" bs=4M count=512 oflag=direct conv=fsync status=none \
        || die "client A could not write 2 GiB into a pool with room for it"
    host_logout
    sum_a=$(head -c 2G "/dev/$VG/$vol_a" | sha256sum | cut -d' ' -f1)

    host_login 52:54:00:d5:05:02
    local wrote=0
    if dd if=/dev/urandom of="$H_DEV" bs=4M count=768 oflag=direct conv=fsync status=none \
        2> "$EVIDENCE/exhaustion-dd.txt"; then
        wrote=1
    fi
    host_logout
    [ "$wrote" -eq 0 ] || die "client B wrote 3 GiB into a pool that cannot hold it"
    local full
    full=$(pool_data_percent)
    lvm lvs -a -o lv_name,data_percent,metadata_percent,lv_health_status "$VG" > "$EVIDENCE/lvs-full.txt"
    result exhaustion writer-gets-io-error passed "{\"pool_data_percent\":\"$full\"}"

    [ "$(head -c 2G "/dev/$VG/$vol_a" | sha256sum | cut -d' ' -f1)" = "$sum_a" ] \
        || die "client A's data changed when the pool filled"
    cmp -n 64M "/dev/$VG/$base_vol" /dev/zero || die "the base changed when the pool filled"
    [ "$(dsk --json storage status | jget "d['admitting']")" = False ] || die "a full pool still admits"
    # A client that would need a new volume is refused; nothing is created.
    local c code
    c=$(enroll_assign 52:54:00:d5:05:03 fill persistent)
    code=$(curl -s -o /dev/null -w '%{http_code}' "http://$SRV:$HTTP_PORT/boot/v1/clients/52:54:00:d5:05:03.ipxe")
    [ "$code" = 503 ] || die "a new session on a full pool got $code"
    [ "$(session_field "$c" "d['session'] is None")" = True ] || die "a session was created on a full pool"
    result exhaustion others-isolated passed

    # Recovery: discard B's writes; the freed space returns the pool to
    # write mode.
    dsk clients reset "$b" > "$EVIDENCE/exhaustion-reset.txt" || die "reset of B failed on a full pool"
    wait_for 30 sh -c "[ \"\$(lvm lvs --noheadings -o lv_health_status '$VG/pool' | tr -d ' ')\" = '' ]" \
        || die "the pool stayed in out-of-space mode: $(lvm lvs --noheadings -o lv_health_status "$VG/pool")"
    host_login 52:54:00:d5:05:01
    write_marker "$H_DEV" DISKORA_AFTER_EXHAUSTION
    host_logout
    [ "$(read_marker "/dev/$VG/$vol_a")" = DISKORA_AFTER_EXHAUSTION ] || die "client A cannot write after recovery"
    [ "$(dsk --json storage status | jget "d['admitting']")" = True ] || die "the pool does not admit after recovery"
    result exhaustion recovered-after-reset passed "{\"pool_data_percent\":\"$(pool_data_percent)\"}"
}

scenario_boot_timing() {
    log "=== boot timing: five cold and five warm UEFI boots"
    local id runs=${TIMING_RUNS:-5} mode i
    id=$(client_id "$MAC_UEFI")
    wait_detached "$id"
    for mode in cold warm; do
        local times=()
        for ((i = 1; i <= runs; i++)); do
            if [ "$mode" = cold ]; then
                # Nothing of the pool, the base or the boot files in the
                # server's page cache.
                sync
                echo 3 > /proc/sys/vm/drop_caches
            fi
            boot_check "timing-$mode-$i" uefi "$MAC_UEFI" "$id"
            times+=("$BOOT_SECONDS")
            vm_stop "timing-$mode-$i"
            wait_detached "$id"
            result boot-timing "$mode-$i" passed "{\"mode\":\"$mode\",\"seconds_to_ready\":$BOOT_SECONDS}"
        done
        local summary
        summary=$(printf '%s\n' "${times[@]}" | python3 -c '
import json, statistics, sys
v = [int(x) for x in sys.stdin.read().split()]
print(json.dumps({"runs": len(v), "median": statistics.median(v), "min": min(v), "max": max(v), "seconds": v}))')
        result boot-timing "$mode-summary" passed "$summary"
    done
}

scenario_degraded() {
    log "=== degraded link: delay and loss on the server's boot/storage interface"
    local id baseline=$UEFI_BASELINE
    id=$(client_id "$MAC_UEFI")
    wait_detached "$id"
    local profile
    for profile in "20ms 1%" "50ms 2%"; do
        local delay=${profile% *} loss=${profile#* }
        if ! tc qdisc add dev "$HOST_IF" root netem delay "$delay" loss "$loss" 2> "$EVIDENCE/netem.err"; then
            result degraded "uefi-$delay-$loss" skipped "{\"reason\":\"netem unavailable\"}"
            return
        fi
        boot_check "degraded-$delay" uefi "$MAC_UEFI" "$id"
        local secs=$BOOT_SECONDS
        tc qdisc del dev "$HOST_IF" root
        vm_stop "degraded-$delay"
        wait_detached "$id"
        result degraded "uefi-$delay-$loss" passed \
            "{\"delay\":\"$delay\",\"loss\":\"$loss\",\"seconds_to_ready\":$secs,\"baseline_seconds\":$baseline}"
    done
}

scenario_backup_restore() {
    log "=== backup, then restore onto an emptied pool and catalog"
    dsk --json backups create > "$EVIDENCE/backup-job.json" 2> "$EVIDENCE/backup-job.log" \
        || die "backup failed: $(tail -n 5 "$EVIDENCE/backup-job.log" "$EVIDENCE/backup-job.json")"
    local manifest versions
    manifest=$(jget "d['result']['manifest']" < "$EVIDENCE/backup-job.json")
    [ -f "$manifest" ] || die "backup manifest $manifest is missing"
    cp "$manifest" "$EVIDENCE/backup-manifest.json"
    versions=$(jget "len(d['versions'])" < "$manifest")
    [ "$versions" -ge 2 ] || die "the backup holds only $versions versions"
    ls -ls "$W/backup" > "$EVIDENCE/backup-files.txt"
    # Exports are sparse: zero chunks are holes.
    local apparent allocated
    apparent=$(du -sb --apparent-size "$W/backup" | cut -f1)
    allocated=$(du -sB1 "$W/backup" | cut -f1)
    result backup create passed "{\"versions\":$versions,\"apparent_bytes\":$apparent,\"allocated_bytes\":$allocated}"

    # The replacement server: services stopped, every Diskora volume and
    # export gone, and no catalog.
    stop_bg server
    stop_helper
    lio_cleanup
    local lv
    for lv in $(lvm lvs --noheadings -o lv_name -S 'lv_tags=diskora' "$VG"); do
        remove_lv "$lv" || die "cannot remove $lv: $(head -n 3 "$EVIDENCE/lvremove.txt")"
    done
    [ -z "$(lvm lvs --noheadings -o lv_name -S 'lv_tags=diskora' "$VG")" ] || die "Diskora volumes are left"
    install -d -m 0750 -o "$SVC" -g "$SVC" "$W/state-old"
    mv "$W/state"/catalog.db* "$W/state-old/"

    # A tampered copy of the set is refused, and writes no catalog.
    install -d -m 0750 -o "$SVC" -g "$SVC" "$W/tampered"
    # Hard links, so the set is not stored twice; only the file that is
    # altered is a real copy (the smallest version, to save space).
    cp -pl "$W/backup"/* "$W/tampered/"
    local first
    first=$(jget "min(d['versions'], key=lambda v: v['size'])['file']" < "$manifest")
    rm "$W/tampered/$first"
    cp -p "$W/backup/$first" "$W/tampered/$first"
    printf 'X' | dd of="$W/tampered/$first" bs=1 seek=4096 conv=notrunc status=none
    if setpriv --reuid "$SVC_UID" --regid "$SVC_GID" --clear-groups "$BIN/diskora-server" \
        --config "$W/diskora.toml" restore --from "$W/tampered/$(basename "$manifest")" \
        > /dev/null 2> "$EVIDENCE/restore-tampered.log"; then
        die "a tampered backup was restored"
    fi
    grep -q BLAKE3 "$EVIDENCE/restore-tampered.log" || die "tampering refused for another reason"
    [ -e "$W/state/catalog.db" ] && die "a refused restore wrote a catalog"
    result restore tampered-refused passed

    setpriv --reuid "$SVC_UID" --regid "$SVC_GID" --clear-groups "$BIN/diskora-server" \
        --config "$W/diskora.toml" restore --from "$manifest" \
        > "$EVIDENCE/restore.json" 2> "$EVIDENCE/restore.log" \
        || die "restore failed: $(tail -n 5 "$EVIDENCE/restore.log")"
    local job
    job=$(jget "d['restore_job']" < "$EVIDENCE/restore.json")
    start_helper
    start_server
    dsk --json jobs wait "$job" > "$EVIDENCE/restore-job.json" 2> "$EVIDENCE/restore-job.log" || true
    [ "$(jget "d['state']" < "$EVIDENCE/restore-job.json")" = succeeded ] \
        || die "restore job did not succeed: $(cat "$EVIDENCE/restore-job.json")"

    # The published bases equal their original sources again.
    local image vol
    for image in legacy uefi; do
        vol=$(version_field "$image" 1 "v['volume_name']")
        cmp -n "$(stat -c %s "$W/import/$image.img")" "/dev/$VG/$vol" "$W/import/$image.img" \
            || die "restored $image base differs from its source"
    done
    result restore bases-identical passed "{\"job\":\"$job\"}"

    # A restored client boots: still enrolled and assigned, onto a fresh
    # private volume over the restored base.
    local id
    id=$(client_id "$MAC_UEFI")
    boot_check restored uefi "$MAC_UEFI" "$id"
    result restore client-boot passed "{\"seconds_to_ready\":$BOOT_SECONDS}"
    vm_stop restored
    wait_detached "$id"
}

# ---------------------------------------------------------------- soak

proc_sample() { # pid: {"rss_kb":…,"fds":…,"cpu_ticks":…} or null
    local pid=$1
    if [ -z "$pid" ] || [ ! -d "/proc/$pid" ]; then
        echo null
        return
    fi
    local rss fds ticks
    rss=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status" 2>/dev/null)
    fds=$(find "/proc/$pid/fd" -mindepth 1 -maxdepth 1 2>/dev/null | wc -l)
    # utime + stime: fields 14 and 15, after the parenthesized command name.
    ticks=$(sed 's/^.*) //' "/proc/$pid/stat" 2>/dev/null | awk '{print $12 + $13}')
    printf '{"rss_kb":%s,"fds":%s,"cpu_ticks":%s}' "${rss:-null}" "${fds:-null}" "${ticks:-null}"
}

helper_pid() {
    if [ "${HELPER_SANDBOXED:-0}" = 1 ]; then
        systemctl show -p MainPID --value dsk-helper.service 2>/dev/null
    else
        echo "${PID[helper]:-}"
    fi
}

# The server's own PID: setpriv execs into env, which execs the server.
server_pid() {
    echo "${PID[server]:-}"
}

scenario_soak() {
    local minutes=$SOAK_MINUTES
    log "=== soak: boot cycles for $minutes minutes"
    local u l p
    u=$(enroll_assign "$MAC_UEFI" uefi disposable)
    l=$(enroll_assign "$MAC_LEGACY" legacy disposable)
    p=$(enroll_assign "$MAC_HOST" legacy persistent)
    local start=$SECONDS end=$((SECONDS + minutes * 60)) cycle=0 failed=0
    : > "$EVIDENCE/soak.jsonl"
    while [ "$SECONDS" -lt "$end" ]; do
        cycle=$((cycle + 1))
        local failures=() t0=$SECONDS bu=null bl=null
        vm_start soak-uefi uefi "$MAC_UEFI" "$EVIDENCE/soak-uefi.console.log"
        vm_start soak-legacy legacy "$MAC_LEGACY" "$EVIDENCE/soak-legacy.console.log"
        local deadline=$((SECONDS + BOOT_TIMEOUT))
        while [ "$SECONDS" -lt "$deadline" ] && { [ "$bu" = null ] || [ "$bl" = null ]; }; do
            [ "$bu" != null ] || ! grep -q DISKORA_SAN_READY "$EVIDENCE/soak-uefi.console.log" || bu=$((SECONDS - t0))
            [ "$bl" != null ] || ! grep -q DISKORA_SAN_READY "$EVIDENCE/soak-legacy.console.log" || bl=$((SECONDS - t0))
            sleep 1
        done
        [ "$bu" != null ] || failures+=("uefi: no DISKORA_SAN_READY")
        [ "$bl" != null ] || failures+=("legacy: no DISKORA_SAN_READY")
        # A persistent client writes and flushes a new marker every cycle.
        host_login "$MAC_HOST"
        write_marker "$H_DEV" "DISKORA_SOAK_$cycle"
        host_logout
        local vol
        vol=$(session_field "$p" "d['session']['volume_name']")
        [ "$(read_marker "/dev/$VG/$vol")" = "DISKORA_SOAK_$cycle" ] || failures+=("persistent: marker $cycle missing")
        vm_stop soak-uefi
        vm_stop soak-legacy
        wait_for 150 detached "$u" || failures+=("uefi: session did not end")
        wait_for 150 detached "$l" || failures+=("legacy: session did not end")
        wait_for 150 detached "$p" || failures+=("persistent: session did not end")

        local ok=true fjson
        [ "${#failures[@]}" -eq 0 ] || { ok=false; failed=$((failed + 1)); }
        fjson=$(printf '%s\n' "${failures[@]}" | python3 -c 'import json,sys; print(json.dumps([l for l in sys.stdin.read().splitlines() if l]))')
        local data meta lvs targets catalog
        read -r data meta < <(lvm lvs --noheadings -o data_percent,metadata_percent "$VG/pool")
        lvs=$(lvm lvs --noheadings -o lv_name -S 'lv_tags=diskora' "$VG" | wc -l)
        targets=$(find /sys/kernel/config/target/iscsi -maxdepth 1 -name "$PREFIX:dsk-*" | wc -l)
        catalog=$(du -cb "$W/state"/catalog.db* | tail -n 1 | cut -f1)
        printf '{"cycle":%d,"t":%d,"ok":%s,"failures":%s,"boot_seconds":{"uefi":%s,"legacy":%s},"server":%s,"helper":%s,"pool":{"data_percent":%s,"metadata_percent":%s},"catalog_bytes":%s,"diskora_lvs":%s,"lio_targets":%s}\n' \
            "$cycle" "$((SECONDS - start))" "$ok" "$fjson" "$bu" "$bl" \
            "$(proc_sample "$(server_pid)")" "$(proc_sample "$(helper_pid)")" \
            "$data" "$meta" "$catalog" "$lvs" "$targets" >> "$EVIDENCE/soak.jsonl"
        log "soak cycle $cycle: ok=$ok uefi=${bu}s legacy=${bl}s"
    done
    python3 "$REPO/tests/soak/summarize.py" "$EVIDENCE/soak.jsonl" > "$EVIDENCE/soak-summary.json" \
        || die "soak checks failed: $(cat "$EVIDENCE/soak-summary.json")"
    result soak "${minutes}-minutes" passed "$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(json.dumps({k: d[k] for k in ("cycles","hours","boot_seconds","cpu")}))' "$EVIDENCE/soak-summary.json")"
}

main() {
    [ $# -eq 0 ] || { sed -n '2,6p' "$0" >&2; exit 2; }
    mkdir -p "$EVIDENCE"
    : > "$EVIDENCE/results.jsonl"
    trap cleanup EXIT
    trap 'log "error: line $LINENO: $BASH_COMMAND"' ERR
    preflight
    W=$(mktemp -d /tmp/diskora-storage.XXXXXX)
    chmod 0755 "$W"
    # The server runs as $SVC, which cannot reach a build tree under a home
    # directory; run every binary from a copy.
    install -d -m 0755 "$W/bin"
    install -m 0755 "$BIN/diskora" "$BIN/diskora-server" "$BIN/diskora-helper" "$W/bin/"
    BIN=$W/bin
    "$REPO/tests/iscsi/rehearse.sh" images "$W/import" > /dev/null
    chmod 0644 "$W/import"/*.img
    record_environment
    build_users
    build_pool
    build_network
    build_service
    scenario_helper
    scenario_images
    if [ -n "${SOAK_MINUTES:-}" ]; then
        scenario_soak
        return
    fi
    scenario_legacy_and_detach
    scenario_uefi
    scenario_boot_timing
    scenario_degraded
    scenario_disposable
    scenario_cache_attach
    scenario_write_and_snapshot
    scenario_cache_detach
    scenario_games
    scenario_storm
    scenario_admission
    scenario_faults
    scenario_link_loss
    scenario_client_power_loss
    scenario_power_loss
    scenario_exhaustion
    scenario_backup_restore
    dsk audit --limit 200 > "$EVIDENCE/audit.txt" 2>&1 || true
    dsk --json jobs list --limit 100 > "$EVIDENCE/jobs.json" 2>&1 || true
}

main "$@"
