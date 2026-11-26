#!/usr/bin/env bash
# Builds the linux-diagnostic payload: a kernel plus a busybox initramfs whose
# /init prints DISKORA_DIAG_READY.
#
# Runs on the Linux build host. Output is byte-reproducible for a fixed kernel,
# busybox binary, and SOURCE_DATE_EPOCH.
#
#   KERNEL=/boot/vmlinuz-6.8.0-31-generic BUSYBOX=/bin/busybox \
#     boot/diagnostic/build.sh out/diagnostic
#
# Requires: a statically linked busybox (Debian/Ubuntu: busybox-static),
# cpio with --reproducible (GNU cpio >= 2.12), gzip, sha256sum.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
out=${1:?usage: build.sh <output-dir>}
kernel=${KERNEL:?set KERNEL to the kernel image to ship}
busybox=${BUSYBOX:-/bin/busybox}
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-1735689600} # 2025-01-01T00:00:00Z

[ -f "$kernel" ] || { echo "kernel not found: $kernel" >&2; exit 1; }
[ -x "$busybox" ] || { echo "busybox not found: $busybox" >&2; exit 1; }
if ldd "$busybox" >/dev/null 2>&1; then
    echo "$busybox is dynamically linked; install a static busybox" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

root=$work/root
mkdir -p "$root"/{bin,dev,proc,sys,tmp,run}
install -m 0755 "$busybox" "$root/bin/busybox"
install -m 0755 "$here/init" "$root/init"
find "$root" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

mkdir -p "$out"
(
    cd "$root"
    find . -print0 | LC_ALL=C sort -z |
        cpio --null --create --format=newc --reproducible --owner=0:0 --quiet
) | gzip -n -9 > "$out/initrd"
install -m 0644 "$kernel" "$out/vmlinuz"

(
    cd "$out"
    sha256sum vmlinuz initrd > SHA256SUMS
)

{
    echo "kernel:  $kernel"
    echo "busybox: $("$busybox" 2>&1 | head -n1)"
    echo "busybox sha256: $(sha256sum "$busybox" | cut -d' ' -f1)"
    echo "SOURCE_DATE_EPOCH: $SOURCE_DATE_EPOCH"
} > "$out/BUILDINFO"

ksum=$(sha256sum "$out/vmlinuz" | cut -d' ' -f1)
isum=$(sha256sum "$out/initrd" | cut -d' ' -f1)
cat <<EOF
Built $out. Add to the server configuration:

[profiles.linux-diagnostic]
kernel = { path = "$(realpath "$out/vmlinuz")", sha256 = "$ksum" }
initrd = { path = "$(realpath "$out/initrd")", sha256 = "$isum" }
cmdline = "console=tty0 console=ttyS0,115200n8"
EOF
